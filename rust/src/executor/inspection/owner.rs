//! A private request-boundary connection to one captured root. Neither a roster
//! lookup nor an HTTP request can create a seat or select the policy it consumes.
use super::*;
use crate::inspection::{DatabaseId, owner::{Error as OwnerError, LiveContext, LiveScope, OwnerKey, OwnerOrigin, Policy, ROOT_SAMPLE_FRAME, SampledLive, runtime_document_for_proof, sample_scope}};
use crate::inspection::{INPUT_EDIT_FRAME, INPUT_SAMPLE_FRAME, OperatorProjection, owner::{RequestEdit, RequestObservation, present}};
use std::collections::VecDeque;
use reconnect::{Endpoint, LaunchKey, Lease};

const VERSION: &str = "trackr.owner/1";
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ORIGINS: usize = 32;
const MAX_PROJECTION: usize = 128 * 1024;
const PRESET_BYTES: usize = 64 * 1024 * 1024;
const PRESET_FRAME: usize = PRESET_BYTES + 4096;
const CONFLICT: &str = "conflict";
const REFUSED: &str = "invalid";
const OFFLINE: &str = "unavailable";
const NONPORTABLE: &str = "nonportable";

type LiveSeats = HashMap<Uuid, Arc<Live>>;
static LIVE: LazyLock<StdMutex<LiveSeats>> = LazyLock::new(|| StdMutex::new(HashMap::new()));

struct Live {
    executor: VerifiedOmpExecutor,
    db: DatabaseId,
    agent: SpaceAgent,
    project: Uuid,
    runtime: Uuid,
    owner: OwnerKey,
    occupancy: Uuid,
    request_inputs: bool,
    journal_tip: bool,
    credential: Option<Lease>,
    restored: bool,
    stop: watch::Sender<bool>,
    state: StdMutex<State>,
}

#[derive(Default)]
struct State {
    instance: Option<Uuid>,
    epoch: Uuid,
    // Only a previously validated native revision, never its bytes.
    last_stamp: Option<String>,
    generation: u64,
    connected: bool,
    rekeyed: bool, // scoped to this question generation; bind() clears it
    offered: Option<u64>,
    applied: Option<u64>,
    // This is a disclosure ceiling, NOT an identity map. Only the pinned host
    // establishes an origin by object identity and active journal ancestry.
    approved_text: VecDeque<[u8; 32]>,
}

impl State {
    fn bind(&mut self, instance: Uuid) {
        if self.instance != Some(instance) {
            *self = State { instance: Some(instance), epoch: Uuid::new_v4(), ..Default::default() };
        }
    }

    fn approve(&mut self, text: &str, marker: Option<(&str,Uuid)>) {
        if text.is_empty() || text.len() > crate::inspection::MAX_PUBLISHED_TEXT { return; }
        let mut hash = Sha256::new();
        if let Some((run,task)) = marker {
            let mut buf = Uuid::encode_buffer();
            hash.update(b"[Trackr managed run "); hash.update(run); hash.update(b" task ");
            hash.update(task.as_hyphenated().encode_lower(&mut buf)); hash.update(b"]\n\n");
        }
        let hash = hash.chain_update(text).finalize().into();
        if !self.approved_text.contains(&hash) {
            if self.approved_text.len() >= 2 * MAX_ORIGINS { self.approved_text.pop_front(); }
            self.approved_text.push_back(hash);
        }
    }
}

// Never reinterpret another named slot, a dialog or malformed ownership data
// as a pane owner. Anonymous runtime slots are exactly Task::slot_key(None,..).
enum Slot { Managed(Uuid), Native }
fn parse_slot(slot: &str) -> Option<Slot> {
    if let Some(named) = slot.strip_prefix("agent:") {
        let (agent, task) = named.split_once(":task:").map_or((named, None), |(a,t)| (a, Some(t)));
        let agent_id: Uuid = agent.parse().ok()?;
        let local = task.map(Uuid::parse_str).transpose().ok()?;
        if agent_id.is_nil() || local.is_some_and(|id| id.is_nil()) || Task::slot_key(Some(agent_id), None, local) != slot { return None; }
        return Some(Slot::Managed(agent_id));
    }
    let (model, local): (Option<&str>, Option<Uuid>) = serde_json::from_str(slot).ok()?;
    (Task::slot_key(None, model, local) == slot).then_some(Slot::Native)
}
pub(in crate::executor) fn reconnect_slot(slot: &str) -> bool { parse_slot(slot).is_some() }
fn owner_for_slot(slot: &str, pane: &str, occupancy: Uuid) -> Option<OwnerKey> {
    match parse_slot(slot)? {
        Slot::Managed(agent_id) => Some(OwnerKey::Managed { agent_id }),
        Slot::Native if !pane.is_empty() && !occupancy.is_nil() => Some(OwnerKey::Native { agent_id:pane.into(), occupancy_id:occupancy }),
        Slot::Native => None,
    }
}

fn socket(directory: &Path, endpoint: Endpoint, credential: Option<&Lease>) -> Sample<(UnixListener, SocketFile)> {
    let m = fs::symlink_metadata(directory).map_err(|_| UNAVAILABLE)?;
    if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 { return Err(UNAVAILABLE); }
    // Publish only after chmod. A root's directory watcher should never see
    // a half-initialized endpoint, and an existing socket is not ours to remove.
    let path = directory.join(endpoint.name());
    let staging = directory.join(endpoint.staging());
    let listener = UnixListener::bind(&staging).map_err(|_| UNAVAILABLE)?;
    let mut file = SocketFile::protect(&staging, 0o600).map_err(|_| UNAVAILABLE)?;
    if let Some(credential) = credential {
        if !fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) { return Err(STALE); }
        credential.record(endpoint, file.inode())?;
    }
    let from = std::ffi::CString::new(staging.as_os_str().as_encoded_bytes()).map_err(|_| UNAVAILABLE)?;
    let to = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| UNAVAILABLE)?;
    // SAFETY: both C path strings live for the call; neither descriptor is owned here.
    if unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) } != 0 { return Err(UNAVAILABLE); }
    file.path = path;
    Ok((listener, file))
}

pub(super) enum Attach<'a> { Launch(Option<&'a LaunchKey>), Restore }

pub(in crate::executor) fn needs_owner_restore(executor: &VerifiedOmpExecutor, agent: &SpaceAgent) -> bool {
    agent.runtime.as_ref().is_some_and(|id| reconnect_slot(&id.slot)
        && LIVE.lock().is_ok_and(|seats| !seats.contains_key(&id.id)) && reconnect::present(&executor.database, id.id))
}

pub(in crate::executor) async fn restore_owner_context(executor: &VerifiedOmpExecutor, agent: &SpaceAgent, ready: &Value, occupancy: Uuid) -> Result<(), RestoreFailure> {
    let id = agent.runtime.as_ref().ok_or(STALE)?;
    if !reconnect_slot(&id.slot) || agent.phase != RuntimePhase::Running || occupancy.is_nil() || id.occupancy_id != Some(occupancy)
        || ready_instance(agent, ready).is_none() || ready["contextReconnectCapability"] != reconnect::VERSION
        || agent.root.as_ref().is_none_or(|r| !agent.owned.snapshot().contains(r)) { return Err(STALE.into()); }
    verify_root(executor, agent, id.project, occupancy).await?;
    supervise(executor, agent, ready, Some(occupancy), Attach::Restore).map_err(|_| RestoreFailure::Refused(STALE))
}

pub(super) fn supervise(executor: &VerifiedOmpExecutor, agent: &SpaceAgent, ready: &Value, occupancy: Option<Uuid>, attach: Attach<'_>) -> Result<()> {
    if ready["ownerContextCapability"] != VERSION { return Ok(()); }
    let (Some(id), Some(pane), Some(occupancy)) = (&agent.runtime, agent.pane.as_deref(), occupancy.filter(|o| !o.is_nil())) else { return Ok(()) };
    // The private role has its own native occupancy, never the original
    // task owner's policy. Only the provider boundary may select this seat.
    let owner = if id.slot == recovery_owner::SLOT {
        OwnerKey::Native { agent_id: pane.into(), occupancy_id: occupancy }
    } else if let Some(owner) = owner_for_slot(&id.slot, pane, occupancy) { owner } else { return Ok(()) };
    let Some(instance) = ready_instance(agent, ready) else { return Ok(()) };
    if agent.phase != RuntimePhase::Running || id.workspace_durable_id.is_none() { return Ok(()); }
    let restored = matches!(attach, Attach::Restore);
    let inputs = ready["requestInputsCapability"] == "trackr.request-input/1";
    let db = database_id(&executor.database).map_err(|_| UNAVAILABLE)?;
    let mut seats = LIVE.lock().map_err(|_| UNAVAILABLE)?;
    if let Some(existing) = seats.get(&id.id) {
        if !restored && !existing.restored && existing.db == db && existing.project == id.project && existing.occupancy == occupancy && existing.owner == owner
            && existing.agent.root == agent.root && existing.agent.session == agent.session && existing.agent.directory == agent.directory { return Ok(()); }
        return Err(STALE.into());
    }
    if restored && seats.values().any(|s| s.db == db && s.project == id.project && (s.owner == owner || s.occupancy == occupancy)) { return Err(STALE.into()); }
    let (credential, rekey, (listener, file)) = match attach {
        Attach::Restore => {
            let anchor = enrollment_anchor(ready).ok_or(STALE)?;
            let lease = Lease::open(&executor.database, agent, anchor, inputs, None)?;
            lease.reclaim(&agent.directory)?;
            let rekey = socket(&agent.directory, Endpoint::Rekey, Some(&lease))?;
            let owner = socket(&agent.directory, Endpoint::Owner, Some(&lease))?;
            (Some(lease), Some(rekey), owner)
        }
        Attach::Launch(Some(key)) if ready["contextReconnectCapability"] == reconnect::VERSION => {
            if id.occupancy_id != Some(occupancy) || enrollment_anchor(ready) != Some(instance) { return Err(STALE.into()); }
            // Only durably enroll after this backend has actually bound the
            // owner endpoint. A failed launch never leaves an adoptable key.
            let owner = socket(&agent.directory, Endpoint::Owner, None)?;
            let lease = Lease::open(&executor.database, agent, instance, inputs, Some((key, owner.1.inode())))?;
            (Some(lease), None, owner)
        }
        Attach::Launch(_) => (None, None, socket(&agent.directory, Endpoint::Owner, None)?),
    };
    let (stop, mut stopped) = watch::channel(false);
    let mut shutdown = executor.provisioning_stop.subscribe();
    let seat = Arc::new(Live { executor: executor.clone(), db, agent: agent.clone(), project: id.project, runtime: id.id,
        request_inputs: inputs, journal_tip: ready["tipEditCapability"] == "trackr.journal-tip/1", credential, restored,
        owner, occupancy, stop, state: StdMutex::new(State::default()) });
    seats.insert(id.id, seat.clone());
    tokio::spawn(async move {
        let _file = file;
        let boundary = async {
            while let Ok((stream, _)) = listener.accept().await {
                let _ = tokio::time::timeout(TIMEOUT, exchange(&seat, stream, Access::Boundary, &mut false)).await;
            }
        };
        // The root may authenticate the backend after it connects to the
        // boundary socket. Serve this separate descriptor concurrently, with
        // at most one bounded request per channel and no peer task pool.
        let challenges = async {
            let Some((listener, _file)) = rekey else { return std::future::pending::<()>().await };
            while let Ok((stream, _)) = listener.accept().await {
                let _ = tokio::time::timeout(TIMEOUT, challenge(&seat, stream)).await;
            }
        };
        let liveness = async {
            let mut interval = tokio::time::interval(Duration::from_secs(3));
            loop {
                interval.tick().await;
                if seat.agent.root.as_ref().is_none_or(ProcessIdentity::confirmed_gone) {
                    if let Some(key) = &seat.credential { key.retire(); }
                    break;
                }
                if database_id(&seat.executor.database).ok() != Some(seat.db) { break; }
            }
        };
        tokio::select! { biased;
            _ = stopped.changed() => (), _ = shutdown.changed() => (), _ = liveness => (),
            _ = challenges => (), _ = boundary => (),
        }
        if let Ok(mut seats) = LIVE.lock() && seats.get(&seat.runtime).is_some_and(|s| Arc::ptr_eq(s,&seat)) { seats.remove(&seat.runtime); }
    });
    Ok(())
}

pub(super) fn release(db: DatabaseId, runtime: Uuid) {
    if let Ok(mut seats) = LIVE.lock() && seats.get(&runtime).is_some_and(|s| s.db == db)
        && let Some(seat) = seats.remove(&runtime) {
            if let Some(key) = &seat.credential { key.retire(); }
            seat.stop.send_replace(true);
        }
}

// The receipt identifies this bridge incarnation, which can change on reload.
// Sign only the current live question generation of the same kernel-authenticated
// root, session, native occupation and journal.
fn enrollment_anchor(ready: &Value) -> Option<Uuid> {
    Uuid::parse_str(ready["contextEnrollmentId"].as_str()?).ok().filter(|id| !id.is_nil())
}

fn ready_instance(agent: &SpaceAgent, ready: &Value) -> Option<Uuid> {
    if ready["ownerContextCapability"] != VERSION || ready["pid"].as_u64() != Some(u64::from(agent.root.as_ref()?.pid))
        || ready["sessionId"].as_str()? != agent.session.as_deref()? || ready["sessionFile"].as_str()? != agent.session_file.as_ref()?.to_str()? { return None; }
    Uuid::parse_str(ready["questionInstanceId"].as_str()?).ok().filter(|id| !id.is_nil())
}

pub(in crate::executor) fn approve(agent: &SpaceAgent, text: &str, marker: Option<(&str,Uuid)>) {
    let Some(seat) = agent.runtime.as_ref().and_then(|r| LIVE.lock().ok()?.get(&r.id).cloned()) else { return };
    if seat.restored || seat.agent.root != agent.root || seat.agent.session != agent.session { return; }
    let Some(instance) = seat.instance() else { return };
    if let Ok(mut state) = seat.state.lock() { state.bind(instance); state.approve(text,marker); }
}

pub(crate) struct OwnerProof {
    pub owner: OwnerKey, pub project: Uuid,
    pub runtime: Uuid, pub slot: String, pub endpoint: String, pub incarnation: String,
    pub durable: Uuid, pub workspace: String, pub pane: String, pub tab: String, pub session: String,
    pub file: String, pub instance: Uuid,
    seat: Arc<Live>, epoch: Uuid, generation: Option<u64>, deadline: Instant,
}

impl OwnerProof {
    /// May be called inside the owner's CAS transaction. A proof from a retired
    /// listener, a rotated instance or a superseded sample authorizes nothing.
    pub(crate) fn current(&self) -> bool {
        self.deadline > Instant::now() && self.seat.current(self.instance) && self.seat.state.lock().is_ok_and(|s|
            s.instance == Some(self.instance) && s.epoch == self.epoch && self.generation.is_none_or(|g| s.generation == g))
    }
    fn scope(&self) -> LiveScope { LiveScope { session_id: self.session.clone(), epoch: self.epoch } }
    pub(crate) fn uniquely_current(&self) -> bool { unique(self) }
}

impl Live {
    fn instance(&self) -> Option<Uuid> {
        let ready = read_receipt(&self.agent.directory.join("ready.json")).ok()??;
        let instance = ready_instance(&self.agent, &ready)?;
        (!self.restored || (ready["contextReconnectCapability"] == reconnect::VERSION
            && (ready["requestInputsCapability"] == "trackr.request-input/1") == self.request_inputs
            && self.credential.as_ref().is_some_and(|key| enrollment_anchor(&ready) == Some(key.receipt_enrollment) && key.current()))).then_some(instance)
    }
    fn current(&self, instance: Uuid) -> bool {
        !*self.executor.provisioning_stop.borrow()
            && LIVE.lock().is_ok_and(|seats| seats.get(&self.runtime).is_some_and(|seat| std::ptr::eq(&**seat, self)))
            && database_id(&self.executor.database).ok() == Some(self.db) && self.agent.root.as_ref().is_some_and(ProcessIdentity::alive)
            && self.instance() == Some(instance)
    }
    fn proof(self: &Arc<Self>, instance: Uuid) -> Option<OwnerProof> {
        let a = &self.agent;
        let id = a.runtime.as_ref()?;
        let state = self.state.lock().ok()?;
        if state.instance != Some(instance) { return None; }
        Some(OwnerProof { owner: self.owner.clone(), project: self.project, runtime: self.runtime,
            slot: id.slot.clone(), endpoint: id.endpoint.clone(), incarnation: id.incarnation.clone(),
            durable: id.workspace_durable_id?, workspace: a.workspace.clone(), pane: a.pane.clone()?, tab: a.tab.clone()?,
            session: a.session.clone()?, file: a.session_file.as_ref()?.to_str()?.to_owned(), instance,
            seat: self.clone(), epoch: state.epoch, generation: None, deadline: Instant::now() + TIMEOUT })
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum RootRequest {
    Policy { v: String, session_id: String, instance_id: Uuid, #[serde(default)] origins: Vec<Origin> },
    Sample { v: String, session_id: String, instance_id: Uuid, origins: Vec<Origin>, #[serde(default)] request_observation: bool },
    Applied { v: String, session_id: String, instance_id: Uuid, revision: u64 },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Origin { origin_id: String, text: String }

fn project(origins: Vec<Origin>, state: &State, session: &str) -> Sample<Vec<OwnerOrigin>> {
    if origins.len() > MAX_ORIGINS { return Err(INVALID); }
    let mut seen = HashSet::with_capacity(origins.len());
    let mut bytes = 0;
    for o in &origins {
        bytes += o.text.len();
        if o.origin_id.is_empty() || o.origin_id.len() > 256 || o.origin_id.chars().any(char::is_control)
            || o.text.is_empty() || o.text.len() > crate::inspection::MAX_PUBLISHED_TEXT || bytes > MAX_PROJECTION || !seen.insert(&o.origin_id) { return Err(INVALID); }
    }
    Ok(origins.into_iter().filter(|o| !o.text.trim().is_empty() && !o.text.chars().any(|c| c.is_control() && !matches!(c, '\r'|'\n'|'\t'))
        && state.approved_text.contains(&Sha256::digest(o.text.as_bytes()).into()))
        .map(|o| OwnerOrigin { session_id: session.to_owned(), origin_id: o.origin_id, text: o.text }).collect())
}

type Projection = (OwnerProof, Vec<OwnerOrigin>, SampledLive);

#[derive(Clone, Copy)]
enum Access<'a> {
    Boundary,
    Inspect { live: bool, projection: OperatorProjection },
    Follow { session: &'a str, stamp: &'a str, epoch: Uuid, projection: OperatorProjection },
    Save { session: &'a str, stamp: &'a str, id: Option<&'a str>, text: Option<&'a str>, inputs: bool },
    Input { scope: &'a LiveScope, stamp: &'a str, change: &'a RequestEdit },
    Preset { session: &'a str, stamp: &'a str, operation: Preset<'a> },
}

#[derive(Clone, Copy)]
enum Preset<'a> {
    Export(&'a StdMutex<Option<Value>>),
    Import(&'a Value, u64),
}

impl RootRequest {
    fn supports(&self, access: Access<'_>) -> bool {
        matches!((self, access),
            (Self::Policy { .. } | Self::Applied { .. }, Access::Boundary)
            | (Self::Policy { .. } | Self::Sample { .. }, Access::Inspect { .. })
            | (Self::Sample { .. }, Access::Save { .. } | Access::Input { .. } | Access::Follow { .. } | Access::Preset { .. }))
    }
}

// A seat registration is an authority lifetime. Reusing even the exact same
// runtime/session/instance after supervision ended must not revive an edit.
fn bound_stamp(binding: Uuid, instance: Uuid, stamp: &str) -> String {
    format!("{:x}", Sha256::new().chain_update(binding.as_bytes()).chain_update(instance.as_bytes()).chain_update(stamp).finalize())
}

fn only_root(seats: &LiveSeats, seat: &Live) -> bool {
    let mut roots = seats.values().filter(|s| s.db == seat.db && s.project == seat.project && s.owner == seat.owner);
    roots.next().is_some_and(|s| std::ptr::eq(&**s, seat)) && roots.next().is_none()
}

fn unique(proof: &OwnerProof) -> bool {
    proof.current() && LIVE.lock().is_ok_and(|seats| only_root(&seats, &proof.seat))
}

fn validate_live(context: &LiveContext, session: &str) -> bool { context.session_id == session && context.valid() }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SampleReply {
    v: String,
    // Distinguish an explicit unavailable live body from an empty reply.
    #[serde(default, deserialize_with="present")] live: Option<Option<LiveContext>>,
    unchanged: Option<String>,
    #[serde(default, deserialize_with="present")] observation: Option<RequestObservation>,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum SaveReply {
    Saved { v: String, live: LiveContext, origins: Vec<Origin> },
    Failed { v: String, error: String },
}

fn project_origins(proof: &OwnerProof, origins: Vec<Origin>) -> Sample<Vec<OwnerOrigin>> {
    let state = proof.seat.state.lock().map_err(|_| STALE)?;
    project(origins, &state, &proof.session)
}

// Stage the entire command on this descriptor before authorizing its final
// newline. A partial/expired frame never invokes the host; after that byte
// an absent acknowledgement is ambiguous and must never trigger a retry.
async fn private_preset(stream: &mut UnixStream, proof: &OwnerProof, session: &str, stamp: &str, operation: Preset<'_>, sent: &mut bool) -> Sample<()> {
    let seat = &proof.seat;
    let native = seat.state.lock().map_err(|_| STALE)?.last_stamp.clone().ok_or(CONFLICT)?;
    if proof.session != session || bound_stamp(proof.epoch, proof.instance, &native) != stamp { return Err(CONFLICT); }
    if !unique(proof) { return Err(STALE); }
    #[derive(Serialize)]
    struct Command<'a> {
        v: &'static str, op: &'static str, session: &'a str, stamp: &'a str,
        #[serde(skip_serializing_if="Option::is_none")] preset: Option<&'a Value>,
        #[serde(skip_serializing_if="Option::is_none")] policy: Option<Policy<'a>>,
    }
    let (op, preset) = match operation { Preset::Export(_) => ("export_preset", None), Preset::Import(p, _) => ("import_preset", Some(p)) };
    let document = if matches!(operation, Preset::Export(_)) {
        let mut document = runtime_document_for_proof(&seat.executor.database, seat.project, &seat.owner, proof).map_err(|_| STALE)?;
        document.exclusions.retain(|e| e.session_id == session);
        Some(document)
    } else { None };
    let command = serde_json::to_vec(&Command { v: VERSION, op, session, stamp: &native, preset, policy: document.as_ref().map(|d| d.policy()) }).map_err(|_| REFUSED)?;
    if command.len() + 1 >= PRESET_FRAME { return Err(REFUSED); }
    stream.write_all(b"{\"v\":\"trackr.owner/1\",\"op\":\"preset\"}\n").await.map_err(|_| STALE)?;
    // Handshake separates the short negotiation from the large command; the
    // strict frame reader deliberately refuses pipelining.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Ready { v: String, ready: bool }
    let ready: Ready = serde_json::from_slice(&frame(stream, LIMIT).await?).map_err(|_| INVALID)?;
    if ready.v != VERSION || !ready.ready { return Err(OFFLINE); }
    if !unique(proof) || !sample_scope(&seat.executor.database, proof, true).map_err(|_| STALE)? { return Err(STALE); }
    stream.write_all(&command).await.map_err(|_| STALE)?;
    attest_root(&seat.executor, &seat.agent, seat.project, seat.occupancy).await?;
    stream.writable().await.map_err(|_| STALE)?;
    if !sample_scope(&seat.executor.database, proof, true).map_err(|_| STALE)? || !proof.current() { return Err(STALE); }
    if let Preset::Import(_, expected) = operation
        && runtime_document_for_proof(&seat.executor.database, seat.project, &seat.owner, proof).map_err(|_| STALE)?.revision != expected {
        return Err(CONFLICT);
    }
    {
        let seats = LIVE.lock().map_err(|_| STALE)?;
        if !only_root(&seats, seat) || stream.try_write(b"\n").ok() != Some(1) { return Err(UNAVAILABLE); }
        *sent = matches!(operation, Preset::Import(..));
    }
    #[derive(Deserialize)]
    #[serde(tag="status", rename_all="snake_case", deny_unknown_fields)]
    enum Reply { Exported { v: String, preset: Value }, Imported { v: String }, Failed { v: String, error: String } }
    let limit = if preset.is_some() { LIMIT } else { PRESET_FRAME };
    let reply: Reply = serde_json::from_slice(&frame(stream, limit).await?).map_err(|_| INVALID)?;
    if !unique(proof) || !sample_scope(&seat.executor.database, proof, true).map_err(|_| STALE)? { return Err(STALE); }
    match (operation, reply) {
        (Preset::Export(out), Reply::Exported { v, preset }) if v == VERSION && preset.is_object() => {
            *out.lock().map_err(|_| STALE)? = Some(preset);
            Ok(())
        }
        (Preset::Import(..), Reply::Imported { v }) if v == VERSION => Ok(()),
        (_, Reply::Failed { v, error }) if v == VERSION => Err(match error.as_str() {
            "conflict" => CONFLICT, "invalid" => REFUSED, "unavailable" => OFFLINE, "nonportable" => NONPORTABLE, _ => STALE,
        }),
        _ => Err(INVALID),
    }
}

async fn private_sample(stream: &mut UnixStream, proof: OwnerProof, origins: Vec<Origin>, access: Access<'_>, request_observation: bool, sent: &mut bool) -> Sample<Option<Projection>> {
    let mut origins = project_origins(&proof, origins)?;
    if let Access::Preset { session, stamp, operation } = access {
        private_preset(stream, &proof, session, stamp, operation, sent).await?;
        return Ok(Some((proof, origins, SampledLive::default())));
    }
    let edit = matches!(access, Access::Save { .. } | Access::Input { .. });
    let rich = proof.seat.request_inputs && match access {
        Access::Input { scope, .. } if scope == &proof.scope() => true,
        Access::Inspect { projection, .. } | Access::Follow { projection, .. } => projection.inputs(),
        Access::Save { inputs, .. } => inputs,
        _ => false,
    };
    if !rich && matches!(access, Access::Input { .. }) { return Err(CONFLICT); }
    let observe = request_observation && rich && matches!(access,
        Access::Inspect { projection: OperatorProjection::RequestObservation, .. }
        | Access::Follow { projection: OperatorProjection::RequestObservation, .. });
    let frame_limit = if rich { INPUT_SAMPLE_FRAME } else { ROOT_SAMPLE_FRAME };
    if let Access::Follow { session, epoch, .. } = access
        && (session != proof.session || epoch != proof.epoch || !unique(&proof)) { return Err(STALE); }
    if matches!(access, Access::Inspect { live: false, .. }) || !unique(&proof) {
        if edit { return Err(UNAVAILABLE); }
        stream.write_all(format!("{{\"v\":\"{VERSION}\",\"op\":\"close\"}}\n").as_bytes()).await.map_err(|_| STALE)?;
        return Ok(Some((proof, origins, SampledLive::default())));
    }
    let seat = &proof.seat;
    let previous = match access {
        Access::Follow { stamp, .. } => seat.state.lock().map_err(|_| STALE)?.last_stamp.as_ref()
            .filter(|s| bound_stamp(proof.epoch, proof.instance, s) == stamp).cloned(),
        _ => None,
    };
    // Legacy roots can still answer a read. Edits never negotiate down.
    let op = if observe { "read_request_observation/1" } else if rich { "read_live_inputs/1" } else if edit { "read_live_bound/1" } else { "read_live" };
    let mut request = json!({"v":VERSION, "op":op, "edit":edit});
    let policy_revision = if observe {
        let revision = runtime_document_for_proof(&seat.executor.database, seat.project, &seat.owner, &proof).map_err(|_| STALE)?.policy_revision;
        request["policy_revision"] = json!(revision);
        Some(revision)
    } else { None };
    if let Some(stamp) = &previous { request["if_stamp"] = json!(stamp); }
    let mut bytes = serde_json::to_vec(&request).map_err(|_| INVALID)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).await.map_err(|_| STALE)?;
    let bytes = frame(stream, frame_limit).await?;
    let sample: SampleReply = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    let size = bytes.len();
    drop(bytes);
    if sample.v != VERSION || !unique(&proof) { return Err(STALE); }
    if let Some(observation) = &sample.observation {
        // The serializer's inventory is capped at 8 MiB; only the short session,
        // revision and outer envelope are outside that inventory.
        if !observe || size > 8 * 1024 * 1024 + 4096 || sample.live.as_ref().is_some_and(Option::is_some)
            || sample.unchanged.is_some() || !observation.valid_for(&proof.session) { return Err(INVALID); }
        attest_root(&seat.executor, &seat.agent, seat.project, seat.occupancy).await?;
        if !unique(&proof) { return Err(STALE); }
    } else if sample.live.is_none() { return Err(INVALID); }
    let Some(mut live) = sample.live.flatten() else {
        if edit { return Err(UNAVAILABLE); }
        if sample.unchanged.is_some() && sample.unchanged != previous { return Err(INVALID); }
        if !sample_scope(&seat.executor.database, &proof, true).map_err(|_| STALE)? { return Err(STALE); }
        let current = SampledLive { scope: Some(proof.scope()), unchanged: sample.unchanged.is_some(), context: None,
            observation: policy_revision.zip(sample.observation) };
        return Ok(Some((proof, origins, current)));
    };
    if sample.unchanged.is_some() || !validate_live(&live, &proof.session) || !rich && live.request_inputs.is_some() { return Err(INVALID); }
    if edit {
        let (session, stamp) = match access {
            Access::Save { session, stamp, .. } => (session, stamp),
            Access::Input { scope, stamp, .. } => (scope.session_id.as_str(), stamp),
            _ => unreachable!(),
        };
        if session != proof.session || bound_stamp(proof.epoch, proof.instance, &live.stamp) != stamp { return Err(CONFLICT); }
        #[derive(Serialize)]
        struct Save<'a> {
            v: &'static str, op: &'static str, session_id: &'a str, stamp: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")] id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")] text: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")] request_edit: Option<&'a RequestEdit>,
        }
        let mut save = Save { v: VERSION, op: "save_live", session_id: session, stamp: &live.stamp, id: None, text: None, request_edit: None };
        let limit = match access {
            Access::Save { id, text, .. } => {
                if id == Some("message_tip") && !seat.journal_tip { return Err(OFFLINE); }
                if !live.edit_guards.iter().any(|g| g.id == id.unwrap_or("add")) || id == Some("add") { return Err(REFUSED); }
                save.id = id; save.text = text;
                LIMIT
            }
            Access::Input { change, .. } => {
                let before = live.request_inputs.as_ref().ok_or(OFFLINE)?;
                if before.revision != change.revision { return Err(CONFLICT); }
                if !change.allowed(before) { return Err(REFUSED); }
                save.op = "edit_request_input"; save.request_edit = Some(change);
                INPUT_EDIT_FRAME
            }
            _ => unreachable!(),
        };
        let command = serde_json::to_vec(&save).map_err(|_| REFUSED)?;
        if command.len() + 1 >= limit { return Err(REFUSED); }
        // A large image may exceed SO_SNDBUF. Its staged frame is inert until
        // the final newline, which is authorized separately under the seat lock.
        attest_root(&seat.executor, &seat.agent, seat.project, seat.occupancy).await?;
        if !sample_scope(&seat.executor.database, &proof, true).map_err(|_| STALE)? || !unique(&proof) { return Err(STALE); }
        stream.write_all(&command).await.map_err(|_| STALE)?;
        attest_root(&seat.executor, &seat.agent, seat.project, seat.occupancy).await?;
        stream.writable().await.map_err(|_| STALE)?;
        if !sample_scope(&seat.executor.database, &proof, true).map_err(|_| STALE)? { return Err(UNAVAILABLE); }
        if !proof.current() { return Err(STALE); }
        {
            // Only authorize the final byte while this is still the sole selected root.
            let seats = LIVE.lock().map_err(|_| STALE)?;
            if !only_root(&seats, seat) || stream.try_write(b"\n").ok() != Some(1) { return Err(UNAVAILABLE); }
            *sent = true;
        }
        let reply: SaveReply = serde_json::from_slice(&frame(stream, frame_limit).await?).map_err(|_| INVALID)?;
        match reply {
            SaveReply::Saved { v, live: after, origins: current } if v == VERSION && after.bound_protocol() && validate_live(&after, session) && after.stamp != live.stamp => {
                if let Access::Input { change, .. } = access {
                    if !live.request_inputs.as_ref().zip(after.request_inputs.as_ref()).is_some_and(|(a,b)| change.confirmed(a,b)) {
                        return Err(INVALID); // sent; inconsistent readback is an unknown effect
                    }
                } else if !rich && after.request_inputs.is_some() { return Err(INVALID); }
                live = after;
                origins = project_origins(&proof, current)?;
            }
            SaveReply::Failed { v, error } if v == VERSION => return Err(match error.as_str() {
                "conflict" => CONFLICT, "invalid" => REFUSED, "unavailable" => OFFLINE, _ => STALE,
            }),
            _ => return Err(INVALID),
        }
    }
    if !unique(&proof) || !sample_scope(&seat.executor.database, &proof, true).map_err(|_| STALE)? { return Err(STALE); }
    let bound = bound_stamp(proof.epoch, proof.instance, &live.stamp);
    {
        let mut state = seat.state.lock().map_err(|_| STALE)?;
        if state.epoch != proof.epoch || Some(state.generation) != proof.generation { return Err(STALE); }
        if live.bound_protocol() {
            state.last_stamp = Some(std::mem::replace(&mut live.stamp, bound));
        } else {
            // Don't let an old native projection arm the private preset route either.
            state.last_stamp = None;
            live.stamp = crate::inspection::owner::readonly_stamp(&bound);
        }
    }
    // Retained roots with an append-only model observer cannot follow a sibling
    // journal edit. Preserve the snapshot and independent request-input grants.
    if !seat.journal_tip && live.bound_protocol() {
        live.entries.retain(|e| e.id != "message_tip");
        live.edit_guards.retain(|g| g.id != "message_tip");
        live.leaf_bindings.retain(|b| b.target_id != "message_tip");
    }
    let current = SampledLive { scope: Some(proof.scope()), context: Some(live), ..Default::default() };
    Ok(Some((proof, origins, current)))
}

async fn challenge(seat: &Arc<Live>, mut stream: UnixStream) -> Sample<()> {
    let root = seat.agent.root.as_ref().ok_or(STALE)?;
    authenticate_peer(&stream, unsafe { libc::geteuid() }, root)?;
    let nonce = reconnect::Challenge::parse(&frame(&mut stream, 256).await?)?;
    let key = seat.credential.as_ref().filter(|_| seat.restored).ok_or(UNAVAILABLE)?;
    let instance = seat.instance().filter(|i| seat.current(*i)).ok_or(STALE)?;
    attest_root(&seat.executor, &seat.agent, seat.project, seat.occupancy).await?;
    seat.state.lock().map_err(|_| STALE)?.bind(instance);
    let proof = seat.proof(instance).ok_or(STALE)?;
    // Recheck the DB and selected principal even after the native round-trip:
    // a new/conflicting runtime or stale question session cannot get a proof.
    if !sample_scope(&seat.executor.database, &proof, true).map_err(|_| STALE)? || !unique(&proof) { return Err(STALE); }
    let candidates = seat.executor.context_restore_candidates(&proof.endpoint, &proof.incarnation, Some(seat.runtime)).map_err(|_| STALE)?;
    if candidates.len() != 1 || !key.enrolled(&candidates[0], seat.request_inputs) { return Err(STALE); }
    let reply = key.reply(&nonce, instance)?;
    if !proof.current() { return Err(STALE); }
    stream.write_all(&reply).await.map_err(|_| STALE)?;
    let mut state = seat.state.lock().map_err(|_| STALE)?;
    if state.instance != Some(instance) || state.epoch != proof.epoch { return Err(STALE); }
    state.rekeyed = true;
    Ok(())
}

async fn exchange(seat: &Arc<Live>, mut stream: UnixStream, access: Access<'_>, sent: &mut bool) -> Sample<Option<Projection>> {
    let root = seat.agent.root.as_ref().ok_or(STALE)?;
    authenticate_peer(&stream, unsafe { libc::geteuid() }, root)?;
    let sample = !matches!(access, Access::Boundary);
    let limit = if sample { 1024 * 1024 } else { LIMIT }; // initial origins only
    let request: RootRequest = serde_json::from_slice(&frame(&mut stream, limit).await?).map_err(|_| INVALID)?;
    if !request.supports(access) { return Err(UNAVAILABLE); }
    let (version, session, instance) = match &request {
        RootRequest::Policy {v, session_id, instance_id, ..} | RootRequest::Sample {v, session_id, instance_id, ..}
            | RootRequest::Applied {v, session_id, instance_id, ..} => (v,session_id,*instance_id),
    };
    if version != VERSION || seat.agent.session.as_ref() != Some(session) || !seat.current(instance) { return Err(STALE); }
    attest_root(&seat.executor, &seat.agent, seat.project, seat.occupancy).await?;
    {
        let mut state = seat.state.lock().map_err(|_| STALE)?;
        if seat.restored && (!state.rekeyed || state.instance != Some(instance)) { return Err(UNAVAILABLE); }
        if sample && (!state.connected || state.instance != Some(instance)) { return Err(STALE); }
        state.bind(instance);
    }
    let mut proof = seat.proof(instance).ok_or(STALE)?;
    // Join the current project/ledger/session and (for native) exact durable
    // occupancy in the same SQL snapshot as the policy. No public read path.
    match request {
        RootRequest::Sample { origins, request_observation, .. } => {
            // Only the one-shot operator listener can request a live body.
            // Ordinary provider-boundary policy never even calls liveSample.
            let eligible = sample_scope(&seat.executor.database, &proof, !matches!(access, Access::Inspect { live: false, .. })).map_err(|_| STALE)?;
            let access = match access {
                Access::Save { .. } | Access::Input { .. } | Access::Follow { .. } | Access::Preset { .. } if !eligible => return Err(UNAVAILABLE),
                Access::Inspect { projection, .. } => Access::Inspect { live: eligible, projection },
                other => other,
            };
            {
                let mut state = seat.state.lock().map_err(|_| STALE)?;
                if state.instance != Some(instance) || !state.connected { return Err(STALE); }
                state.generation = state.generation.checked_add(1).ok_or(STALE)?;
                proof.generation = Some(state.generation);
            }
            private_sample(&mut stream, proof, origins, access, request_observation, sent).await
        }
        RootRequest::Policy { origins, .. } => {
            let mut document = runtime_document_for_proof(&seat.executor.database, seat.project, &seat.owner, &proof).map_err(|_| STALE)?;
            let revision = document.policy_revision;
            let projection = project_origins(&proof, origins)?;
            #[derive(Serialize)]
            struct Reply<'a> { v: &'static str, document: Policy<'a> }
            document.exclusions.retain(|e| e.session_id == proof.session);
            let mut bytes = serde_json::to_vec(&Reply { v: VERSION, document: document.policy() }).map_err(|_| INVALID)?;
            bytes.push(b'\n');
            if bytes.len() >= LIMIT || !proof.current() { return Err(STALE); }
            stream.write_all(&bytes).await.map_err(|_| STALE)?;
            if !proof.current() { return Err(STALE); }
            let mut state = seat.state.lock().map_err(|_| STALE)?;
            if state.instance != Some(instance) { return Err(STALE); }
            state.generation = state.generation.checked_add(1).ok_or(STALE)?;
            state.connected = true;
            if !sample { state.offered = Some(revision); }
            proof.generation = Some(state.generation);
            Ok(Some((proof, projection, SampledLive::default())))
        }
        RootRequest::Applied { revision, .. } => {
            sample_scope(&seat.executor.database, &proof, false).map_err(|_| STALE)?;
            if !proof.current() { return Err(STALE); }
            {
                let mut state = seat.state.lock().map_err(|_| STALE)?;
                if state.instance != Some(instance) || !state.connected || state.offered != Some(revision) { return Err(STALE); }
                state.applied = Some(revision);
            }
            stream.write_all(format!("{{\"v\":\"{VERSION}\",\"revision\":{revision}}}\n").as_bytes()).await.map_err(|_| STALE)?;
            Ok(None)
        }
    }
}

/// A roster hint, not an OwnerProof. Join registrations to one native snapshot
/// and its current ready project bindings without opening receipts or dialing roots.
pub(crate) fn annotate_native_context(
    database: &Path,
    connection: &rusqlite::Connection,
    scope: Option<Uuid>,
    hierarchy: &mut crate::types::HerdrHierarchy,
) -> rusqlite::Result<()> {
    use rusqlite::OptionalExtension;

    let mut has_candidates = false;
    for agent in &mut hierarchy.agents {
        agent.context_eligible = false;
        has_candidates |= agent.managed_agent_id.is_none() && agent.occupancy_id.is_some();
    }
    if !has_candidates {
        return Ok(());
    }
    let Ok(db) = database_id(database) else { return Ok(()) };
    let mut registered = HashMap::new();
    {
        let Ok(seats) = LIVE.lock() else { return Ok(()) };
        for seat in seats.values() {
            if seat.db == db && scope.is_none_or(|p| p == seat.project)
                && matches!(seat.owner, OwnerKey::Native { .. })
                && seat.agent.runtime.as_ref().is_some_and(|r| r.slot != recovery_owner::SLOT)
                && (!seat.restored || seat.state.lock().is_ok_and(|s| s.rekeyed))
                && !*seat.executor.provisioning_stop.borrow()
            {
                registered.entry((seat.project, seat.occupancy))
                    .and_modify(|value| *value = None).or_insert_with(|| Some(Arc::clone(seat)));
            }
        }
    }
    if registered.is_empty() { return Ok(()); }

    // The unscoped primary inventory can span projects: resolve each workspace
    // independently. Never assign another project's seat to a reused public ID.
    let mut binding = connection.prepare(
        "SELECT project_id FROM project_workspace_bindings WHERE endpoint=?1 AND incarnation=?2
         AND workspace_id=?3 AND json_extract(binding,'$.durable_id')=?4 AND json_extract(binding,'$.status')='ready'"
    )?;
    let mut workspaces = HashMap::new();
    for space in &hierarchy.workspaces {
        let Some(durable) = space.native_durable_id else { continue };
        let mut buffer = Uuid::encode_buffer();
        let durable: &str = durable.as_hyphenated().encode_lower(&mut buffer);
        let project: Option<String> = binding.query_row(rusqlite::params![
            space.endpoint, space.server_incarnation, space.id, durable
        ], |r| r.get(0)).optional()?;
        if let Some(project) = project.and_then(|id| id.parse::<Uuid>().ok()) {
            workspaces.insert(space.id.as_str(), (project, space));
        }
    }
    for agent in &mut hierarchy.agents {
        let Some((project, space)) = workspaces.get(agent.workspace_id.as_str()) else { continue };
        let Some(seat) = agent.occupancy_id.and_then(|o| registered.get(&(*project, o))).and_then(Option::as_ref)
            else { continue };
        let a = &seat.agent;
        let Some(runtime) = &a.runtime else { continue };
        agent.context_eligible = agent.managed_agent_id.is_none()
            && runtime.endpoint == space.endpoint && runtime.incarnation == space.server_incarnation
            && runtime.workspace_durable_id == space.native_durable_id && a.workspace == space.id
            && a.pane.as_deref() == Some(agent.pane_id.as_str()) && agent.id == agent.pane_id
            && a.tab.as_deref() == Some(agent.tab_id.as_str()) && agent.native_session_file.is_some()
            && a.session_file.as_deref().and_then(Path::to_str) == agent.native_session_file.as_deref();
    }
    Ok(())
}

fn selected(database: &Path, project: Uuid, owner: &OwnerKey) -> Option<Vec<Arc<Live>>> {
    let db = database_id(database).ok()?;
    Some(LIVE.lock().ok()?.values().filter(|s| s.db == db && s.project == project && s.owner == *owner &&
        s.agent.runtime.as_ref().is_some_and(|r| r.slot != recovery_owner::SLOT)).cloned().collect())
}

/// Fresh task grants require this registration, its live private root and
/// the same task dispatch, not a still-ready DB row or a shared pane handle.
pub(crate) async fn attest_grant(selection: &Selection, dispatch: Uuid) -> Option<()> {
    let seat = selected_seat(selection, dispatch)?;
    let id = seat.agent.runtime.as_ref()?.id;
    let live = LIVE.lock().ok()?.get(&id)?.clone();
    if live.restored || live.db != selection.db || live.project != selection.project || !live.executor.herdr.is_private_editor()
        || live.occupancy != seat.occupancy || !live.current(seat.instance) { return None; }
    if !live.state.lock().ok().is_some_and(|s| s.connected && s.instance == Some(seat.instance)) { return None; }
    seat.attest(&live.executor, selection).await.ok()?;
    live.current(seat.instance).then_some(())
}

fn live_failure(reason: &str, sent: bool) -> OwnerError {
    match reason {
        CONFLICT => OwnerError::Conflict, REFUSED => OwnerError::Invalid, OFFLINE => OwnerError::Unavailable,
        NONPORTABLE => OwnerError::Nonportable,
        _ if sent => OwnerError::Unknown, _ => OwnerError::Unavailable,
    }
}

async fn sample(seat: &Arc<Live>, access: Access<'_>) -> std::result::Result<Projection, OwnerError> {
    // Sampling only wakes the host's socket watcher. It never creates a pane,
    // opens a journal, dispatches a prompt, or marks a revision applied.
    // An inspector cannot enroll the root or establish a new generation.
    let instance = seat.instance().ok_or(OwnerError::Unavailable)?;
    if !seat.state.lock().ok().is_some_and(|s| s.connected && s.instance == Some(instance)) { return Err(OwnerError::Unavailable); }
    let (listener, _file) = socket(&seat.agent.directory, Endpoint::Sample, seat.credential.as_ref()).map_err(|_| OwnerError::Unavailable)?;
    let mut sent = false;
    let result = tokio::time::timeout(TIMEOUT, async {
        let (stream, _) = listener.accept().await.map_err(|_| UNAVAILABLE)?;
        exchange(seat, stream, access, &mut sent).await?.ok_or(UNAVAILABLE)
    }).await.unwrap_or(Err(UNAVAILABLE));
    result.map_err(|reason| live_failure(reason, sent))
}

pub(crate) async fn save_live(database: &Path, project: Uuid, owner: &OwnerKey, session: &str, stamp: &str, id: Option<&str>, text: Option<&str>, inputs: bool)
    -> std::result::Result<(OwnerProof, Vec<OwnerOrigin>, Option<u64>, SampledLive), OwnerError> {
    let seats = selected(database, project, owner).ok_or(OwnerError::Unavailable)?;
    let [seat] = seats.as_slice() else { return Err(OwnerError::Unavailable) };
    if seat.agent.session.as_deref() != Some(session) { return Err(OwnerError::Conflict); }
    let (proof, origins, live) = sample(seat, Access::Save { session, stamp, id, text, inputs }).await?;
    if !unique(&proof) { return Err(OwnerError::Unknown); }
    let applied = seat.state.lock().map_err(|_| OwnerError::Unknown)?.applied;
    if live.context.is_none() { return Err(OwnerError::Unknown); }
    Ok((proof, origins, applied, live))
}

pub(crate) async fn edit_request_input(database: &Path, project: Uuid, owner: &OwnerKey, scope: &LiveScope, stamp: &str, change: &RequestEdit)
    -> std::result::Result<(OwnerProof, Vec<OwnerOrigin>, Option<u64>, SampledLive), OwnerError> {
    let seats = selected(database, project, owner).ok_or(OwnerError::Unavailable)?;
    let [seat] = seats.as_slice() else { return Err(OwnerError::Unavailable) };
    let initial = seat.instance().and_then(|i| seat.proof(i)).ok_or(OwnerError::Unavailable)?;
    if initial.scope() != *scope || !unique(&initial) { return Err(OwnerError::Conflict); }
    if !seat.request_inputs { return Err(OwnerError::Unavailable); }
    let (proof, origins, live) = sample(seat, Access::Input { scope, stamp, change }).await?;
    if !unique(&proof) || proof.scope() != *scope || live.context.is_none() { return Err(OwnerError::Unknown); }
    let applied = seat.state.lock().map_err(|_| OwnerError::Unknown)?.applied;
    Ok((proof, origins, applied, live))
}

async fn run_preset(database: &Path, project: Uuid, owner: &OwnerKey, session: &str, stamp: &str, operation: Preset<'_>) -> std::result::Result<OwnerProof, OwnerError> {
    let seats = selected(database, project, owner).ok_or(OwnerError::Unavailable)?;
    let [seat] = seats.as_slice() else { return Err(OwnerError::Unavailable) };
    if seat.agent.session.as_deref() != Some(session) { return Err(OwnerError::Conflict); }
    {
        // A stale selection is never permission to dial a replacement root.
        let state = seat.state.lock().map_err(|_| OwnerError::Unavailable)?;
        let matches = state.instance.zip(state.last_stamp.as_deref()).is_some_and(|(instance, native)|
            bound_stamp(state.epoch, instance, native) == stamp);
        if !matches { return Err(OwnerError::Conflict); }
    }
    let (proof, _, _) = sample(seat, Access::Preset { session, stamp, operation }).await?;
    Ok(proof)
}

pub(crate) async fn export_preset(database: &Path, project: Uuid, owner: &OwnerKey, session: &str, stamp: &str) -> std::result::Result<(OwnerProof, Value), OwnerError> {
    let out = StdMutex::new(None);
    let proof = run_preset(database, project, owner, session, stamp, Preset::Export(&out)).await?;
    Ok((proof, out.into_inner().ok().flatten().ok_or(OwnerError::Unavailable)?))
}

pub(crate) async fn import_preset(database: &Path, project: Uuid, owner: &OwnerKey, session: &str, stamp: &str, preset: &Value, expected_revision: u64) -> std::result::Result<OwnerProof, OwnerError> {
    run_preset(database, project, owner, session, stamp, Preset::Import(preset, expected_revision)).await
}

pub(crate) async fn verify_owner(database: &Path, project: Uuid, owner: &OwnerKey, origin: Option<(&str,&str)>, projection: OperatorProjection) -> Option<(OwnerProof,Vec<OwnerOrigin>,Option<u64>,SampledLive)> {
    let matches = selected(database, project, owner)?;
    let mut selected = matches.iter().filter(|s| origin.is_none_or(|(session,_)| s.agent.session.as_deref() == Some(session)));
    let seat = selected.next()?;
    if selected.next().is_some() { return None; }
    let (proof, origins, live) = sample(seat, Access::Inspect { live: matches.len() == 1, projection }).await.ok()?;
    if origin.is_some_and(|(session,id)| !origins.iter().any(|o| o.session_id == session && o.origin_id == id)) { return None; }
    let applied = if matches.len() == 1 { seat.state.lock().ok()?.applied } else { None };
    let live = if unique(&proof) { live } else { SampledLive::default() };
    proof.current().then_some((proof,origins,applied,live))
}

/// A conditional read is not permission to inspect a replacement, even if the
/// roster reuses its owner or its session ID. Reject before dialing that root.
pub(crate) async fn follow(database: &Path, project: Uuid, owner: &OwnerKey, session: &str, stamp: &str, epoch: Uuid, projection: OperatorProjection)
    -> std::result::Result<(OwnerProof,Vec<OwnerOrigin>,Option<u64>,SampledLive), OwnerError> {
    let seats = selected(database, project, owner).ok_or(OwnerError::Denied)?;
    let [seat] = seats.as_slice() else { return Err(OwnerError::Denied) };
    let identity = seat.instance().and_then(|instance| seat.proof(instance)).ok_or(OwnerError::Denied)?;
    let permitted = || identity.session == session && identity.epoch == epoch && unique(&identity)
        && sample_scope(database, &identity, true).unwrap_or(false);
    if !permitted() { return Err(OwnerError::Denied); }
    let result = tokio::time::timeout(Duration::from_secs(3),sample(seat,Access::Follow {session,stamp,epoch,projection})).await;
    let (proof, origins, live) = match result {
        Ok(Ok(result)) => result,
        _ => {
            // Preserve last-verified bytes only for a still-attested occupancy.
            // A failed external witness may actually be a replacement: fail closed.
            if !permitted() || attest_root(&seat.executor,&seat.agent,project,seat.occupancy).await.is_err() || !permitted() {
                return Err(OwnerError::Denied);
            }
            return Err(OwnerError::Unavailable);
        }
    };
    if !permitted() || !unique(&proof) || live.scope.as_ref().is_none_or(|s| s.epoch != epoch || s.session_id != session) {
        return Err(OwnerError::Denied);
    }
    let applied = seat.state.lock().map_err(|_| OwnerError::Unavailable)?.applied;
    Ok((proof,origins,applied,live))
}

pub(crate) async fn operator_view(database: &Path, project: Uuid, owner: &OwnerKey, projection: OperatorProjection) -> (bool, Vec<OwnerOrigin>, Option<u64>, SampledLive, Option<OwnerProof>) {
    let Some(mut seats) = selected(database,project,owner) else { return (false,Vec::new(),None,SampledLive::default(),None) };
    let single = seats.len() == 1;
    // Session-specific edits require an unambiguous execution. Sample separate
    // roots concurrently so an unresponsive root cannot starve its siblings.
    let mut counts = HashMap::new();
    for seat in &seats { *counts.entry(seat.agent.session.clone()).or_insert(0) += 1; }
    seats.sort_by(|a,b| a.agent.session.cmp(&b.agent.session));
    let mut pending = tokio::task::JoinSet::new();
    for seat in seats.into_iter().filter(|s| counts[&s.agent.session] == 1).take(MAX_ORIGINS) {
        pending.spawn(async move { sample(&seat, Access::Inspect { live: single, projection }).await });
    }
    let mut snapshots = Vec::new();
    while let Some(sample) = pending.join_next().await {
        if let Ok(Ok(projection)) = sample { snapshots.push(projection); }
    }
    snapshots.sort_by(|(a,_,_),(b,_,_)| a.session.cmp(&b.session));
    let mut connected = false;
    let mut applied = None;
    let mut result = Vec::new();
    let mut live = SampledLive::default();
    let mut witness = None;
    let mut bytes = 0;
    for (proof, origins, current) in snapshots {
        if !proof.current() { continue; }
        connected = true;
        if single && unique(&proof) {
            applied = proof.seat.state.lock().ok().and_then(|s| s.applied);
            live = current;
            witness = Some(proof);
        }
        for origin in origins {
            if result.len() == MAX_ORIGINS || bytes + origin.text.len() > MAX_PROJECTION { break; }
            bytes += origin.text.len(); result.push(origin);
        }
    }
    (connected,result,applied,live,witness)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_slots_choose_one_principal() {
        let a = Uuid::new_v4(); let t = Uuid::new_v4(); let o = Uuid::new_v4();
        for task in [None, Some(t)] {
            assert!(matches!(owner_for_slot(&Task::slot_key(Some(a),None,task),"p",o),Some(OwnerKey::Managed {agent_id}) if agent_id == a));
        }
        assert!(matches!(owner_for_slot(&Task::slot_key(None,Some("provider/model"),None),"p",o),Some(OwnerKey::Native {agent_id,occupancy_id}) if agent_id=="p" && occupancy_id==o));
        for slot in [format!("agent:{a}:unknown:{t}"),format!("dialog:{a}"),format!("agent:{a}:task:garbage"),"model".into()] {
            assert!(owner_for_slot(&slot,"p",o).is_none());
        }
    }
    #[test]
    fn projection_withholds_unapproved_text_and_never_infers_origin_by_content() {
        let mut state = State::default();
        state.bind(Uuid::new_v4()); state.approve("shared",None);
        let entry = |id:&str,text:&str| Origin { origin_id:id.into(), text:text.into() };
        let origins = project(vec![entry("a","shared"),entry("b","shared"),entry("c","private")],&state,"s").unwrap();
        assert_eq!(origins.iter().map(|o|o.origin_id.as_str()).collect::<Vec<_>>(),["a","b"]);
        assert!(project(vec![entry("a","shared"),entry("a","shared")],&state,"s").is_err());
        state.connected=true; state.offered=Some(3); state.applied=Some(3);
        state.bind(Uuid::new_v4());
        assert!(!state.connected && state.offered.is_none() && state.applied.is_none());
        assert!(project(vec![entry("a","shared")],&state,"s").unwrap().is_empty());
    }
    #[test]
    fn approval_hashes_the_whole_accepted_command_not_the_disclosed_substring() {
        let mut state = State::default();
        let task = Uuid::new_v4();
        state.approve("public",Some(("abc",task)));
        let whole = format!("[Trackr managed run abc task {task}]\n\npublic");
        let origins = project(vec![
            Origin {origin_id:"good".into(),text:whole},
            Origin {origin_id:"partial".into(),text:"public".into()},
        ], &state,"s").unwrap();
        assert_eq!(origins.len(),1);
        assert_eq!(origins[0].origin_id,"good");
    }
    fn roster_root(location: &Path, project: Uuid, runtime: Uuid, slot: String) -> SpaceAgent {
        SpaceAgent {
            workspace:"ws".into(), pane:Some("pane".into()), tab:Some("tab".into()), cwd:location.into(),
            terminal:None, model:"model".into(), name:"synthetic".into(), directory:location.into(),
            extension:location.join("bridge.ts"), shell:None, root:ProcessIdentity::read(std::process::id()),
            session:Some("synthetic".into()), session_file:Some(location.join("synthetic-session")),
            owned:OwnedProcesses::default(), phase:RuntimePhase::Running,
            runtime:Some(RuntimeIdentity {project, slot, id:runtime, endpoint:"test".into(), incarnation:"test".into(),
                boot:boot_identity().unwrap(), workspace_durable_id:Some(Uuid::new_v4()), occupancy_id:None}),
        }
    }

    #[test]
    fn reconnect_key_is_private_per_launch_scoped_and_retired() {
        use ring::signature::{ED25519, UnparsedPublicKey};
        fn decode(s: &str) -> Vec<u8> {
            (0..s.len()).step_by(2).map(|n| u8::from_str_radix(&s[n..n+2],16).unwrap()).collect()
        }
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("runtime");
        DirBuilder::new().mode(0o700).create(&root_dir).unwrap();
        let db = dir.path().join("backend.sqlite");
        fs::File::create(&db).unwrap();
        let runtime = Uuid::new_v4();
        let instance = Uuid::new_v4();
        let mut agent = roster_root(&root_dir, Uuid::new_v4(), runtime, Task::slot_key(None,None,None));
        agent.runtime.as_mut().unwrap().occupancy_id = Some(Uuid::new_v4());
        let key = LaunchKey::generate().unwrap();
        let other = LaunchKey::generate().unwrap();
        let wrap = |k| super::super::wrapper(&root_dir,"http://127.0.0.1:1",false,k,None).unwrap();
        assert!(wrap(Some(&key)).contains(&format!("\"contextVerifyKey\":\"{}\"", key.verify_key())));
        assert!(!wrap(None).contains("contextVerifyKey"));
        assert_ne!(bridge_pin(&wrap(Some(&key))), bridge_pin(&wrap(Some(&other))));
        assert!(Lease::open(&db,&agent,instance,true,None).is_err(), "legacy launch is not upgraded by a lookup");
        let lease = Lease::open(&db,&agent,instance,true,Some((&key,(1,1)))).unwrap();
        assert!(fs::read_dir(&root_dir).unwrap().next().is_none());
        assert!(Lease::open(&db,&agent,instance,true,None).is_err(), "even the same uid cannot steal a held lease");
        drop(lease);
        assert!(Lease::open(&db,&agent,Uuid::new_v4(),true,None).is_err());
        assert!(Lease::open(&db,&agent,instance,false,None).is_err());
        for change in [
            (|a: &mut SpaceAgent| a.session = Some("other".into())) as fn(&mut SpaceAgent),
            |a| a.runtime.as_mut().unwrap().occupancy_id = Some(Uuid::new_v4()),
            |a| a.runtime.as_mut().unwrap().project = Uuid::new_v4(),
            |a| a.runtime.as_mut().unwrap().incarnation.push('x'),
            |a| a.tab = Some("reused".into()),
            |a| a.root = ProcessIdentity::read(unsafe { libc::getppid() } as u32),
        ] {
            let mut changed = agent.clone(); change(&mut changed);
            assert!(Lease::open(&db,&changed,instance,true,None).is_err());
        }
        agent.name.push('x'); agent.model.push('x');
        let loaded = Lease::open(&db,&agent,instance,true,None).unwrap();
        let nonce = "ab".repeat(32);
        let challenge = |value: Value| reconnect::Challenge::parse(&serde_json::to_vec(&value).unwrap());
        let request = json!({"v":reconnect::VERSION,"nonce":nonce});
        for field in ["contents", "session_id", "instance_id","signature","peer_pid"] {
            let mut extra = request.clone(); extra[field] = json!("not a signing oracle"); assert!(challenge(extra).is_err());
        }
        assert!(challenge(json!({"v":reconnect::VERSION,"nonce":nonce.to_uppercase()})).is_err());
        assert!(challenge(json!({"v":reconnect::VERSION,"nonce":"01"})).is_err());
        let renewed = Uuid::new_v4();
        let reply: Value = serde_json::from_slice(&loaded.reply(&challenge(request).unwrap(),renewed).unwrap()).unwrap();
        assert_eq!(reply.as_object().unwrap().len(),2);
        assert_eq!(reply["v"],reconnect::VERSION);
        let signature = decode(reply["signature"].as_str().unwrap());
        let root = agent.root.as_ref().unwrap();
        let ticks = root.start_ticks().unwrap().to_string();
        let mut transcript = json!([reconnect::VERSION,nonce,agent.session,instance,root.pid,ticks,root.pid,ticks]);
        let verifier = UnparsedPublicKey::new(&ED25519,decode(&key.verify_key()));
        assert!(verifier.verify(&serde_json::to_vec(&transcript).unwrap(),&signature).is_err(), "retired registration must not verify");
        transcript[3] = json!(renewed);
        let signed = serde_json::to_vec(&transcript).unwrap();
        assert!(verifier.verify(&signed,&signature).is_ok());
        assert!(UnparsedPublicKey::new(&ED25519,decode(&other.verify_key())).verify(&signed,&signature).is_err());
        transcript[7] = json!(root.start_ticks().unwrap()); // number instead of string
        assert!(verifier.verify(&serde_json::to_vec(&transcript).unwrap(),&signature).is_err());
        reconnect::retire_unheld(&db,runtime);
        assert!(loaded.current());
        loaded.retire();
        assert!(!loaded.current() && !reconnect::present(&db,runtime));
    }

    #[test]
    fn reconnect_after_bridge_reload_requires_the_sealed_root_and_journal() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("runtime");
        DirBuilder::new().mode(0o700).create(&directory).unwrap();
        let db = temp.path().join("board.sqlite");
        let conn = Connection::open(&db).unwrap();
        crate::questions::initialize(&conn).unwrap();
        let mut agent = roster_root(&directory, Uuid::new_v4(), Uuid::new_v4(), Task::slot_key(None,None,None));
        agent.runtime.as_mut().unwrap().occupancy_id = Some(Uuid::new_v4());
        let original = Uuid::new_v4();
        let reloaded = Uuid::new_v4();
        let launch = LaunchKey::generate().unwrap();
        drop(Lease::open(&db, &agent, original, true, Some((&launch, (1, 1)))).unwrap());

        let register = |instance: Uuid, journal: &Path, active: bool| {
            conn.execute("INSERT INTO question_sessions (instance_id, session_id, snapshot, active, heartbeat_ms)
                 VALUES (?1, ?2, ?3, ?4, 0)",
                params![instance.to_string(), agent.session, json!({"session_file": journal}).to_string(), active]).unwrap();
        };
        let journal = agent.session_file.as_deref().unwrap();
        let foreign = Uuid::new_v4();
        register(original, journal, true);
        register(foreign, &directory.join("other-session"), false);
        assert!(Lease::open(&db, &agent, reloaded, true, None).is_err());
        register(reloaded, journal, false);
        assert!(Lease::open(&db, &agent, reloaded, true, None).is_err());

        conn.execute("UPDATE question_sessions SET active=0 WHERE instance_id=?1", [original.to_string()]).unwrap();
        assert!(Lease::open(&db, &agent, foreign, true, None).is_err());
        assert!(Lease::open(&db, &agent, reloaded, false, None).is_err());
        let restored = Lease::open(&db, &agent, reloaded, true, None).unwrap();
        assert!(restored.enrolled(&agent, true));
        assert_eq!(restored.receipt_enrollment, reloaded);
        drop(restored);

        let mut different_occupation = agent.clone();
        different_occupation.runtime.as_mut().unwrap().occupancy_id = Some(Uuid::new_v4());
        assert!(Lease::open(&db, &different_occupation, reloaded, true, None).is_err());
    }

    #[test]
    fn reconnect_refuses_key_transplants_aliases_and_insecure_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("runtime");
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        let db = dir.path().join("backend");
        let foreign = dir.path().join("import");
        let vault = |p: &Path| { let m = fs::metadata(p).unwrap(); p.with_file_name(format!(".trackr-context-{:x}-{:x}",m.dev(),m.ino())) };
        fs::File::create(&db).unwrap();
        fs::File::create(&foreign).unwrap();
        let runtime = Uuid::new_v4();
        let mut agent = roster_root(&root,Uuid::new_v4(),runtime,Task::slot_key(None,None,None));
        agent.runtime.as_mut().unwrap().occupancy_id = Some(Uuid::new_v4());
        let instance = Uuid::new_v4(); let key = LaunchKey::generate().unwrap();
        drop(Lease::open(&db,&agent,instance,false,Some((&key,(1,1)))).unwrap());
        let path = vault(&db).join(runtime.simple().to_string());
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777,0o600);
        assert_eq!(fs::metadata(vault(&db)).unwrap().mode() & 0o7777,0o700);
        DirBuilder::new().mode(0o700).create(vault(&foreign)).unwrap();
        fs::copy(&path,vault(&foreign).join(runtime.simple().to_string())).unwrap();
        assert!(Lease::open(&foreign,&agent,instance,false,None).is_err());
        let alias = dir.path().join("alias");
        fs::hard_link(&path,&alias).unwrap();
        assert!(Lease::open(&db,&agent,instance,false,None).is_err());
        fs::remove_file(&alias).unwrap();
        fs::set_permissions(&path,fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Lease::open(&db,&agent,instance,false,None).is_err());
        fs::set_permissions(&path,fs::Permissions::from_mode(0o600)).unwrap();
        let lease = Lease::open(&db,&agent,instance,false,None).unwrap();
        OpenOptions::new().write(true).open(&path).unwrap().set_len(0).unwrap();
        assert!(!lease.current());
        drop(lease);
        assert!(Lease::open(&db,&agent,instance,false,None).is_err());
        fs::rename(&path,&alias).unwrap();
        std::os::unix::fs::symlink(&alias,&path).unwrap();
        reconnect::retire_unheld(&db,runtime);
        assert!(fs::symlink_metadata(&path).unwrap().is_symlink() && alias.exists());
    }

    #[test]
    fn reconnect_reclaims_only_its_recorded_dead_socket() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("runtime");
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        let db = dir.path().join("backend.sqlite");
        fs::File::create(&db).unwrap();
        let mut agent = roster_root(&root,Uuid::new_v4(),Uuid::new_v4(),Task::slot_key(None,None,None));
        agent.runtime.as_mut().unwrap().occupancy_id = Some(Uuid::new_v4());
        let key = LaunchKey::generate().unwrap();
        let lease = Lease::open(&db,&agent,Uuid::new_v4(),false,Some((&key,(1,1)))).unwrap();
        let path = root.join(Endpoint::Owner.name());
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path,fs::Permissions::from_mode(0o600)).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        lease.record(Endpoint::Owner,(metadata.dev(),metadata.ino())).unwrap();
        assert!(lease.reclaim(&root).is_err());
        assert_eq!(fs::metadata(&path).unwrap().ino(),metadata.ino());
        drop(listener);
        lease.reclaim(&root).unwrap();
        assert!(!path.exists());
        std::os::unix::fs::symlink(&db,&path).unwrap();
        assert!(lease.reclaim(&root).is_err());
        assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
    }

    #[tokio::test]
    async fn native_context_roster_requires_registration_and_exact_current_scope() {
        use crate::types::HerdrHierarchy;
        let dir = tempfile::tempdir().unwrap();
        let location = dir.path();
        fs::set_permissions(location, fs::Permissions::from_mode(0o700)).unwrap();
        let database = location.join("owner.sqlite");
        let foreign = location.join("other.sqlite");
        let project = Uuid::new_v4();
        let runtime = Uuid::new_v4();
        let occupancy = Uuid::new_v4();
        let mut root = roster_root(location, project, runtime, Task::slot_key(None, Some("model"), None));
        let durable = root.runtime.as_ref().unwrap().workspace_durable_id;
        for path in [&database, &foreign] {
            crate::store::test_initialize(path).unwrap();
            let db = rusqlite::Connection::open(path).unwrap();
            db.execute("INSERT INTO projects(id,name) VALUES(?1,'fixture')", [project.to_string()]).unwrap();
            db.execute("INSERT INTO project_workspace_bindings VALUES(?1,'test','test','ws',?2,'[]')",
                rusqlite::params![project.to_string(), json!({"status":"ready","durable_id":durable}).to_string()]).unwrap();
        }
        let mut h: HerdrHierarchy = serde_json::from_value(json!({
            "workspaces":[{"id":"ws","name":"Workspace","endpoint":"test","server_incarnation":"test"}],
            "tabs":[],"panes":[],"agents":[{"id":"pane","pane_id":"pane","tab_id":"tab","workspace_id":"ws",
                "name":"Externally renamed","native_mutable":false,"occupancy_id":occupancy}]
        })).unwrap();
        assert!(!h.agents[0].context_eligible, "older hierarchy payloads default to false");
        h.workspaces[0].native_durable_id = durable;
        h.agents[0].native_session_file = root.session_file.as_deref().and_then(Path::to_str).map(str::to_owned);
        let annotate = |path: &Path, scope, row: &mut HerdrHierarchy| {
            crate::store::annotate_hierarchy(path, scope, row).unwrap();
            row.agents[0].context_eligible
        };
        assert!(!annotate(&database, Some(project), &mut h));
        let executor = VerifiedOmpExecutor::new(database.clone(), location.into(), UsageGuard::disabled(), "http://127.0.0.1:1".into());
        let ready = json!({"ownerContextCapability":VERSION,"pid":std::process::id(),"sessionId":"synthetic",
            "sessionFile":root.session_file,"questionInstanceId":Uuid::new_v4()});
        supervise(&executor, &root, &ready, Some(occupancy), Attach::Launch(None)).unwrap();
        assert!(annotate(&database, Some(project), &mut h));
        assert!(annotate(&database, None, &mut h));
        assert!(!annotate(&foreign, Some(project), &mut h));
        assert!(!annotate(&database, Some(Uuid::new_v4()), &mut h));
        let mismatches: &[fn(&mut HerdrHierarchy)] = &[
            |h| h.workspaces[0].endpoint.push('x'),
            |h| h.workspaces[0].server_incarnation.push('x'),
            |h| h.workspaces[0].native_durable_id = Some(Uuid::new_v4()),
            |h| h.agents[0].workspace_id.push('x'),
            |h| { h.agents[0].pane_id.push('x'); h.agents[0].id.push('x'); },
            |h| h.agents[0].tab_id.push('x'),
            |h| h.agents[0].occupancy_id = Some(Uuid::new_v4()),
            |h| h.agents[0].native_session_file = Some("another journal".into()),
        ];
        for mismatch in mismatches {
            let mut stale = h.clone();
            mismatch(&mut stale);
            assert!(!annotate(&database, Some(project), &mut stale));
        }
        let db = database_id(&database).unwrap();
        release(db, runtime);
        assert!(!annotate(&database, Some(project), &mut h));
        // The private recovery role also supervises a native OwnerKey but is not
        // an operator-selectable agent, even in the same physical occupation.
        root.directory = location.join("recovery");
        fs::create_dir(&root.directory).unwrap();
        fs::set_permissions(&root.directory, fs::Permissions::from_mode(0o700)).unwrap();
        root.runtime.as_mut().unwrap().slot = recovery_owner::SLOT.into();
        supervise(&executor, &root, &ready, Some(occupancy), Attach::Launch(None)).unwrap();
        assert!(!annotate(&database, Some(project), &mut h));
        release(db, runtime);
    }

    #[tokio::test]
    async fn duplicate_ready_never_pairs_an_idle_root_or_replaces_a_listener() {
        let dir = tempfile::tempdir().unwrap();
        let location = dir.path();
        fs::set_permissions(location,fs::Permissions::from_mode(0o700)).unwrap();
        let database = location.join("owner.sqlite");
        crate::store::test_initialize(&database).unwrap();
        let executor = VerifiedOmpExecutor::new(database.clone(),location.into(),UsageGuard::disabled(),"http://127.0.0.1:1".into());
        let owner = Uuid::new_v4();
        let project = Uuid::new_v4();
        let runtime = Uuid::new_v4();
        let occupancy = Uuid::new_v4();
        let instance = Uuid::new_v4();
        let agent = roster_root(location, project, runtime, Task::slot_key(Some(owner),None,None));
        let ready = json!({"ownerContextCapability":VERSION,"pid":std::process::id(),"sessionId":"synthetic",
            "sessionFile":agent.session_file,"questionInstanceId":instance,"requestInputsCapability":"trackr.request-input/1"});
        private_write(&location.join("ready.json"),&serde_json::to_vec(&ready).unwrap()).unwrap();
        supervise(&executor,&agent,&ready,Some(occupancy),Attach::Launch(None)).unwrap();
        let path = location.join("owner-context.sock");
        let inode = fs::metadata(&path).unwrap().ino();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        supervise(&executor,&agent,&ready,Some(occupancy),Attach::Launch(None)).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().ino(),inode);
        assert!(supervise(&executor,&agent,&ready,Some(Uuid::new_v4()),Attach::Launch(None)).is_err());
        let managed = OwnerKey::Managed { agent_id:owner };
        assert!(verify_owner(&database,project,&managed,None,OperatorProjection::Paper).await.is_none());
        assert!(!location.join("owner-sample.sock").exists());
        // Even the genuine PID on the right private socket cannot read using
        // the previous session/instance. No live Herdr or actual user is needed.
        let mut stream = UnixStream::connect(&path).await.unwrap();
        stream.write_all(format!("{{\"v\":\"{VERSION}\",\"op\":\"policy\",\"session_id\":\"old\",\"instance_id\":\"{instance}\"}}\n").as_bytes()).await.unwrap();
        let mut buf = [0;1]; assert_eq!(stream.read(&mut buf).await.unwrap(),0);
        let seat = selected(&database,project,&managed).unwrap().pop().unwrap();
        seat.state.lock().unwrap().bind(instance);
        let old = seat.proof(instance).unwrap();
        let db = rusqlite::Connection::open(&database).unwrap();
        let p = project.to_string();
        db.execute("INSERT INTO projects(id,name) VALUES(?1,'private selection')",[&p]).unwrap();
        db.execute("INSERT INTO managed_agents(id,project_id,name,model,color) VALUES(?1,?2,'fixture','model','#ffffff')",
            rusqlite::params![owner.to_string(),p]).unwrap();
        db.execute("INSERT INTO project_workspace_bindings VALUES(?1,?2,?3,?4,?5,'[]')",
            rusqlite::params![p,old.endpoint,old.incarnation,old.workspace,json!({"status":"ready","durable_id":old.durable}).to_string()]).unwrap();
        db.execute("INSERT INTO project_managed_runtimes VALUES(?1,?2,?3,?4,'[]')",
            rusqlite::params![p,old.slot,runtime.to_string(),json!({"phase":"running","identity":{"project":project,"slot":old.slot,"id":runtime,
                "workspace_durable_id":old.durable,"endpoint":old.endpoint,"incarnation":old.incarnation},
                "workspace":old.workspace,"pane":old.pane,"tab":old.tab,"session":old.session,"session_file":old.file}).to_string()]).unwrap();
        db.execute("INSERT INTO question_sessions VALUES(?1,?2,'{}',?3,1)",rusqlite::params![instance.to_string(),old.session,
            crate::execution_support::now_ms()]).unwrap();
        drop(db);
        assert!(old.current());
        assert!(unique(&old));
        // A previously opened editor is not allowed to write into a changed
        // native branch. No command (not even an empty edit) reaches the host.
        let (mut backend, mut host) = UnixStream::pair().unwrap();
        let mut sent = false;
        let stale = bound_stamp(old.epoch, instance, "before-native-change");
        let (result, ()) = tokio::join!(async {
            let result = private_sample(&mut backend, seat.proof(instance).unwrap(), Vec::new(),
                Access::Save { session:"synthetic", stamp:&stale, id:None, text:Some("stale text"), inputs:false }, false, &mut sent).await;
            drop(backend);
            result
        }, async {
            let ask: Value = serde_json::from_slice(&frame(&mut host, LIMIT).await.unwrap()).unwrap();
            assert_eq!(ask, json!({"v":VERSION,"op":"read_live_bound/1","edit":true}));
            host.write_all(format!("{}\n",json!({"v":VERSION,"live":{"session_id":"synthetic","stamp":"after-native-change","entries":[],"edit_guards":[],
                "snapshot":{"window":null,"categories":[],"entries":[]}}})).as_bytes()).await.unwrap();
            assert_eq!(host.read(&mut [0;1]).await.unwrap(), 0);
        });
        assert!(matches!(result, Err(CONFLICT)));
        assert!(!sent);
        async fn read_frame(seat: &Arc<Live>, instance: Uuid, access: Access<'_>, capability: bool, expected: Value, response: Value) -> Sample<SampledLive> {
            let mut proof = seat.proof(instance).unwrap();
            proof.generation = Some(seat.state.lock().unwrap().generation);
            let (mut backend, mut host) = UnixStream::pair().unwrap();
            let (result, ()) = tokio::join!(async {
                private_sample(&mut backend, proof, Vec::new(), access, capability, &mut false).await
            }, async {
                let request: Value = serde_json::from_slice(&frame(&mut host, LIMIT).await.unwrap()).unwrap();
                assert_eq!(request, expected);
                host.write_all(format!("{response}\n").as_bytes()).await.unwrap();
            });
            result.map(|reply| reply.unwrap().2)
        }
        let live = json!({"session_id":"synthetic","stamp":"revision-A","entries":[],"edit_guards":[],"leaf_bindings":[],"snapshot":{"window":null,
            "categories":[{"id":"instructions","estimate":null}],"entries":[{"category":"instructions","label":"Loaded file",
            "raw":"exact private bytes","timestamp_ms":null,"estimate":null,"tool":null,"truncated":false}]}});
        // Even a genuine private peer cannot add its paper-only input bytes
        // to an older client's narrower projection.
        let mut unsolicited = live.clone();
        unsolicited["request_inputs"] = json!({"revision":"one","rows":[{
            "id":"opaque","category":"user","label":"Local input","kind":"text","effect":"original","text":"private body"
        }]});
        assert!(read_frame(&seat,instance,Access::Inspect { live:true, projection:OperatorProjection::Paper },true,json!({"v":VERSION,"op":"read_live","edit":false}),
            json!({"v":VERSION,"live":unsolicited})).await.is_err());
        // Both ends must select the separate, non-authoring read. Reject even
        // a plausible observation on legacy reads; a matched reply cannot pair
        // the receipt with live targets or an unchanged confirmation.
        let rich = json!({"v":VERSION,"op":"read_live_inputs/1","edit":false});
        let observe = json!({"v":VERSION,"op":"read_request_observation/1","edit":false,"policy_revision":0});
        let claimed = json!({"session_id":"synthetic","request_inputs":{"revision":"one","rows":[
            {"id":"row","category":"input","label":"text","kind":"text","effect":"original","text":"private body"}
        ],"receipt":{"id":"send","sha256":"ab".repeat(32),"bindings":[{"path":"/input/0","row":"row"}]}}});
        for (projection, capability, command, response) in [
            (OperatorProjection::RequestInputs, true, rich.clone(), json!({"v":VERSION,"live":null,"observation":claimed})),
            (OperatorProjection::RequestObservation, false, rich, json!({"v":VERSION,"live":null,"observation":claimed})),
            (OperatorProjection::RequestObservation, true, observe.clone(), json!({"v":VERSION,"live":live,"observation":claimed})),
            (OperatorProjection::RequestObservation, true, observe, json!({"v":VERSION,"live":null,"unchanged":"rev","observation":claimed})),
        ] {
            assert!(matches!(read_frame(&seat,instance,Access::Inspect {live:true,projection},capability,command,response).await,Err(INVALID)));
        }
        let full = read_frame(&seat,instance,Access::Inspect { live:true, projection:OperatorProjection::Paper },true,json!({"v":VERSION,"op":"read_live","edit":false}),
            json!({"v":VERSION,"live":live})).await.unwrap();
        let full = full.context.unwrap();
        assert_eq!(full.snapshot.entries[0].raw.as_deref(), Some("exact private bytes"));
        assert!(full.entries.is_empty()); // a readable document need not have a writable target
        let cursor = Access::Follow {session:"synthetic",stamp:&full.stamp,epoch:old.epoch,projection:OperatorProjection::Paper};
        let request = json!({"v":VERSION,"op":"read_live","edit":false,"if_stamp":"revision-A"});
        let same = read_frame(&seat,instance,cursor,true,request.clone(),json!({"v":VERSION,"live":null,"unchanged":"revision-A"})).await.unwrap();
        assert!(same.unchanged && same.context.is_none() && same.scope.unwrap().epoch == old.epoch);
        assert!(read_frame(&seat,instance,cursor,true,request.clone(),json!({"v":VERSION,"live":null,"unchanged":"other"})).await.is_err());
        let mut updated = live;
        updated["stamp"] = json!("revision-B");
        updated["snapshot"]["entries"][0]["raw"] = json!("after branch switch");
        let changed = read_frame(&seat,instance,cursor,true,request,json!({"v":VERSION,"live":updated})).await.unwrap();
        assert!(!changed.unchanged && changed.context.unwrap().stamp != full.stamp);
        let wrong = OwnerKey::Managed { agent_id: Uuid::new_v4() };
        assert!(matches!(follow(&database,project,&wrong,"synthetic",&full.stamp,old.epoch,OperatorProjection::Paper).await,Err(OwnerError::Denied)));
        assert!(!location.join("owner-sample.sock").exists());
        let mut sibling = agent.clone();
        sibling.directory = location.join("sibling");
        fs::create_dir(&sibling.directory).unwrap();
        fs::set_permissions(&sibling.directory,fs::Permissions::from_mode(0o700)).unwrap();
        let other_runtime = Uuid::new_v4();
        sibling.runtime.as_mut().unwrap().id = other_runtime;
        sibling.runtime.as_mut().unwrap().slot = Task::slot_key(Some(owner),None,Some(Uuid::new_v4()));
        supervise(&executor,&sibling,&ready,Some(Uuid::new_v4()),Attach::Launch(None)).unwrap();
        assert!(!unique(&old));
        assert!(matches!(follow(&database,project,&managed,"synthetic",&full.stamp,old.epoch,OperatorProjection::Paper).await,Err(OwnerError::Denied)));
        assert!(matches!(save_live(&database,project,&managed,"synthetic",&stale,None,Some("not selected"),false).await,Err(OwnerError::Unavailable)));
        assert!(!location.join("owner-sample.sock").exists());
        release(database_id(&database).unwrap(),other_runtime);
        assert!(unique(&old));
        let mut renewed = ready;
        let next = Uuid::new_v4();
        renewed["questionInstanceId"] = json!(next);
        private_write(&location.join("ready.json"),&serde_json::to_vec(&renewed).unwrap()).unwrap();
        assert!(!old.current());
        seat.state.lock().unwrap().bind(next);
        let current = seat.proof(next).unwrap();
        assert_ne!(current.epoch, old.epoch);
        assert!(matches!(follow(&database,project,&managed,"synthetic",&full.stamp,old.epoch,OperatorProjection::Paper).await,Err(OwnerError::Denied)));
        assert!(!location.join("owner-sample.sock").exists());
        assert!(current.current());
        release(database_id(&database).unwrap(),runtime);
        assert!(!current.current());
        assert!(selected(&database,project,&managed).unwrap().is_empty());
        assert!(!location.join("command.json").exists());
    }
    #[test]
    fn private_view_requires_known_disjoint_complete_entries_in_the_sampled_session() {
        let row = |id:&str| json!({"id":id,"label":"visible text","text":"exact body"});
        let view = |rows: Vec<Value>| {
            let mut guards: Vec<_> = rows.iter().map(|row| json!({"id":row["id"],"category_stamp":"ab".repeat(32),"fence":"cd".repeat(32)})).collect();
            guards.push(json!({"id":"add","category_stamp":"ef".repeat(32),"fence":"01".repeat(32)}));
            serde_json::from_value::<LiveContext>(json!({"session_id":"s","stamp":"branch","entries":rows,"edit_guards":guards,"leaf_bindings":[],
                "snapshot":{"window":null,"categories":[{"id":"user","estimate":null}],
                "entries":[{"category":"user","label":"User","raw":"exact body","timestamp_ms":null,"estimate":null,"tool":null,"truncated":false}]}})).unwrap()
        };
        let mut rooted = view(vec![row("message_tip"),row("context_notes")]);
        rooted.snapshot.entries.push(rooted.snapshot.entries[0].clone());
        use crate::inspection::owner::LeafBinding;
        rooted.leaf_bindings.push(LeafBinding {entry_index:1, target_id:"message_tip".into()});
        assert!(validate_live(&rooted, "s")); // same label/body on row 0 grants it nothing
        let mut legacy = serde_json::to_value(&rooted).unwrap();
        legacy.as_object_mut().unwrap().remove("leaf_bindings");
        let readonly: LiveContext = serde_json::from_value(legacy.clone()).unwrap();
        assert!(validate_live(&readonly, "s") && readonly.edit_guards.is_empty() && readonly.leaf_bindings.is_empty());
        assert_eq!(serde_json::to_value(&readonly.entries).unwrap(), legacy["entries"]);
        assert_eq!(serde_json::to_value(&readonly).unwrap()["edit_guards"], json!([]));
        assert_eq!(readonly.snapshot.entries.len(), 2);
        legacy["leaf_bindings"] = Value::Null;
        assert!(serde_json::from_value::<LiveContext>(legacy).is_err());
        for (index, target) in [(2,"message_tip"),(0,"context_notes"),(1,"add"),(0,"tool_results")] {
            let mut bad = rooted.clone();
            bad.leaf_bindings[0] = LeafBinding {entry_index:index,target_id:target.into()};
            assert!(!validate_live(&bad, "s"));
        }
        let mut ambiguous = rooted.clone();
        ambiguous.leaf_bindings.push(LeafBinding {entry_index:0,target_id:"message_tip".into()});
        assert!(!validate_live(&ambiguous, "s"));
        for raw in [None, Some("different bytes".into())] {
            rooted.snapshot.entries[1].raw = raw;
            assert!(!validate_live(&rooted, "s"));
        }
        assert!(validate_live(&view(vec![row("message_tip"),row("context_notes")]),"s"));
        assert!(!validate_live(&view(vec![row("context_notes")]),"other"));
        assert!(!validate_live(&view(vec![row("message_tip"),row("message_tip")]),"s"));
        assert!(!validate_live(&view(vec![row("tool_result")]),"s"));
        assert!(!validate_live(&view(vec![row("system")]),"s"));
        for bad in ["add", "tool_result", "system", ""] {
            let mut malformed = view(vec![row("context_notes")]);
            malformed.edit_guards[0].id = bad.into();
            assert!(!validate_live(&malformed,"s"));
        }
        let mut missing = view(vec![row("context_notes")]);
        missing.edit_guards.remove(0);
        assert!(!validate_live(&missing,"s"));
        let mut extra = view(vec![row("context_notes")]);
        extra.entries.clear();
        assert!(!validate_live(&extra,"s"));
        for bad in ["", "opaque but not a digest", &"A".repeat(64), &"0".repeat(63)] {
            let mut malformed = view(vec![]);
            malformed.edit_guards[0].category_stamp = bad.into();
            assert!(!validate_live(&malformed,"s"));
            malformed.edit_guards[0].category_stamp = "ab".repeat(32);
            malformed.edit_guards[0].fence = bad.into();
            assert!(!validate_live(&malformed,"s"));
        }
        let mut partial = view(vec![row("message_tip")]);
        partial.snapshot = Default::default();
        assert!(!validate_live(&partial,"s"));
    }
    #[test]
    fn send_failures_distinguish_refusal_from_unknown_commit() {
        assert_eq!(live_failure(UNAVAILABLE,false),OwnerError::Unavailable);
        for reason in [UNAVAILABLE, STALE, INVALID] { assert_eq!(live_failure(reason,true),OwnerError::Unknown); }
        assert_eq!(live_failure(CONFLICT,true),OwnerError::Conflict);
        assert_eq!(live_failure(REFUSED,true),OwnerError::Invalid);
        assert_eq!(live_failure(OFFLINE,true),OwnerError::Unavailable);
        let instance = Uuid::new_v4();
        let binding = Uuid::new_v4();
        assert_ne!(bound_stamp(binding, instance, "same"),bound_stamp(Uuid::new_v4(),instance,"same"));
        assert_ne!(bound_stamp(binding, instance, "same"),bound_stamp(binding,Uuid::new_v4(),"same"));
    }
    #[test]
    fn no_root_wire_can_request_another_owner_or_edit_policy() {
        let request = |op:&str| serde_json::from_value::<RootRequest>(json!({"v":VERSION,"op":op,
            "session_id":"s","instance_id":Uuid::new_v4(),"origins":[]})).unwrap();
        let save = Access::Save { session:"s", stamp:"stamp", id:None, text:Some("not a policy"), inputs:false };
        assert!(!request("sample").supports(Access::Boundary));
        assert!(!request("policy").supports(save));
        assert!(request("sample").supports(save));
        let out = StdMutex::new(None);
        let payload = json!({"history":[]});
        for operation in [Preset::Export(&out), Preset::Import(&payload, 7)] {
            let access = Access::Preset { session:"s", stamp:"stamp", operation };
            assert!(!request("policy").supports(access));
            assert!(request("sample").supports(access));
        }
        assert!(request("policy").supports(Access::Boundary));
        for request in [json!({"v":VERSION,"op":"policy","session_id":"s","instance_id":Uuid::new_v4(),"owner":"elsewhere"}),
            json!({"v":VERSION,"op":"add","session_id":"s","instance_id":Uuid::new_v4(),"text":"unexpected"})] {
            assert!(serde_json::from_value::<RootRequest>(request).is_err());
        }
    }
}
