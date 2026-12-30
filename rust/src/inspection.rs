//! Separate task-scoped grant and owner channels. No transcript reader or HTTP mint.
use std::{collections::HashMap, fs, io::Read, os::unix::fs::MetadataExt, path::{Path, PathBuf}, sync::{Arc, LazyLock, Mutex}, time::{Duration, Instant}};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, net::UnixListener};
use uuid::Uuid;

use crate::executor::{VerifiedOmpExecutor, inspection as runtime};

pub mod draft;
pub mod owner;
mod presets;
pub fn valid_preset_name(name: &str) -> bool { presets::valid_name(name) }

/// Create the separate private, workdir-local preset libraries on backend startup.
pub fn prepare_context_presets(workdir: &Path) -> anyhow::Result<()> {
    for collection in [presets::Collection::Session, presets::Collection::Category] {
        presets::ensure(workdir, collection).map_err(|_| anyhow::anyhow!("Cannot prepare private {} directory under {}", collection.dirname(), workdir.display()))?;
    }
    Ok(())
}

const GRANT_TTL: Duration = Duration::from_secs(60);
const ARCHIVE_TTL: Duration = Duration::from_secs(300);
const MAX_GRANTS: usize = 1024;
const MAX_ARCHIVES: usize = 64;
pub(crate) const MAX_TEXT: usize = 4096;
// Published task requests fit below this limit; the executor also bounds published results to 64 KiB.
pub(crate) const MAX_PUBLISHED_TEXT: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub enum ContextOwner {
    Managed { agent_id: Uuid },
    Native { agent_id: String, occupancy_id: Uuid, prompt_id: String },
}

// Deliberately no Debug: request bodies contain a reader capability.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature="openapi", derive(schemars::JsonSchema))]
pub struct ContextReadRequest {
    pub owner: ContextOwner,
    /// Short-lived scoped bearer; never include in URLs, logs, or model inputs.
    #[cfg_attr(feature="openapi", schemars(extend("writeOnly"=true,"format"="password","minLength"=64,"maxLength"=64,"pattern"="^[0-9a-f]{64}$")))]
    pub grant: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all="snake_case")]
#[derive(schemars::JsonSchema)]
pub enum ContextBasis { ActiveRuntime, TaskSnapshot, Unavailable }

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature="openapi", derive(schemars::JsonSchema))]
pub struct ContextWindow {
    #[serde(deserialize_with="Option::deserialize")] pub capacity: Option<u64>,
    #[serde(deserialize_with="Option::deserialize")] pub used: Option<u64>,
    #[serde(deserialize_with="Option::deserialize")] pub threshold: Option<u64>,
    #[serde(deserialize_with="Option::deserialize")] pub headroom: Option<u64>,
    #[serde(deserialize_with="Option::deserialize")] pub reserve: Option<u64>,
    #[serde(deserialize_with="Option::deserialize")] pub free: Option<u64>,
}
/// Entry groups describe disclosed task entries. With entry permission, positive
/// `system`, `system_context`, `instructions`, `skills`, and `tool_definitions`
/// estimates describe non-message content in the selected session. An estimate
/// does not disclose a body or identify a file or tool.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature="openapi", derive(schemars::JsonSchema))]
pub struct ContextCategory { pub id: String, #[serde(deserialize_with="Option::deserialize")] pub estimate: Option<u64> }
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature="openapi", derive(schemars::JsonSchema))]
pub struct ContextEntry {
    pub category: String, pub label: String,
    #[serde(deserialize_with="Option::deserialize")] pub raw: Option<String>,
    #[serde(deserialize_with="Option::deserialize")] pub timestamp_ms: Option<u64>,
    #[serde(deserialize_with="Option::deserialize")] pub estimate: Option<u64>,
    #[serde(deserialize_with="Option::deserialize")] pub tool: Option<String>,
    pub truncated: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature="openapi", derive(schemars::JsonSchema))]
pub struct ContextReport {
    pub basis: ContextBasis, pub reason: Option<String>, pub project_id: Uuid, pub task_id: Uuid,
    pub owner: ContextOwner, pub session_id: Option<String>, pub attempt: Option<Uuid>,
    pub sampled_at_ms: Option<u64>, pub window: Option<ContextWindow>, pub categories: Vec<ContextCategory>, pub entries: Vec<ContextEntry>,
}

#[derive(Debug, thiserror::Error)]
pub enum InspectionError {
    #[error("You don’t have permission to read this context.")] Denied,
    #[error("Selected task not found.")] NotFound,
    #[error("Context broker unavailable.")] Internal,
}
impl From<rusqlite::Error> for InspectionError { fn from(_: rusqlite::Error) -> Self { Self::Internal } }
type Result<T, E = InspectionError> = std::result::Result<T, E>;

/// Use the database identity, not an ambient project or a potentially recycled pathname.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct DatabaseId(u64,u64);
pub(crate) fn database_id(path: &Path) -> Result<DatabaseId> {
    let m = fs::metadata(path).map_err(|_| InspectionError::Internal)?;
    Ok(DatabaseId(m.dev(),m.ino()))
}
#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) struct Selection { pub db: DatabaseId, pub project: Uuid, pub task: Uuid, pub owner: ContextOwner, pub attempt: Option<Uuid> }
#[derive(Clone, Eq, Hash, PartialEq)]
struct CaptureKey {
    selection: Selection,
    binding: Option<(String,String,String,u64,String)>,
    native: Option<NativeProof>,
}
#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) struct NativeProof {
    pub session: String, pub endpoint: String, pub durable: Uuid, pub tab: String, pub file: String,
}
#[derive(Clone, Eq, PartialEq)]
enum Mode {
    Live { dispatch: Uuid, instance: Uuid, session: String },
    Inactive,
    Completed(Option<ArchiveStamp>),
    NativeSnapshot,
}
#[derive(Clone, Eq, PartialEq)]
struct ArchiveStamp { dispatch: Uuid, instance: Uuid, snapshot: String, generation: u64 }
#[derive(Clone, Eq, PartialEq)]
struct Target { key: CaptureKey, mode: Mode }
struct Grant {
    target: Target,
    expires: Instant,
    entries: bool,
    draft_uid: Option<u32>,
}
struct Frozen { report: ContextReport, stamp: ArchiveStamp, expires: Instant, entries: bool }
#[derive(Default)]
struct Registry { grants: HashMap<[u8;32], Grant>, frozen: HashMap<CaptureKey, Frozen> }
static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::default()));
impl Registry {
    fn purge(&mut self) {
        let now = Instant::now();
        self.grants.retain(|_,g| now < g.expires);
        self.frozen.retain(|_,s| now < s.expires);
    }
    fn freeze(&mut self, target: &Target, report: &ContextReport, stamp: ArchiveStamp, entries: bool) {
        // A metrics-only poll must not erase the same dispatch's confirmed entries.
        // Metrics readers still receive only the redacted projection on completion.
        if self.frozen.get(&target.key).map_or(self.frozen.len() < MAX_ARCHIVES, |saved| {
            entries || !saved.entries || saved.stamp.dispatch != stamp.dispatch || saved.stamp.instance != stamp.instance
        }) {
            self.frozen.insert(target.key.clone(), Frozen { report: report.clone(), stamp, expires: Instant::now() + ARCHIVE_TTL, entries });
        }
    }
}
pub(crate) fn nonce() -> Result<String> {
    use std::fmt::Write;
    let mut bytes = [0u8;32];
    fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).map_err(|_| InspectionError::Internal)?;
    let mut s = String::with_capacity(64);
    for b in bytes { write!(s,"{b:02x}").expect("writing String"); }
    Ok(s)
}
fn digest(grant: &str) -> Result<[u8;32]> {
    if grant.len()!=64 || !grant.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) { return Err(InspectionError::Denied); }
    Ok(Sha256::digest(grant.as_bytes()).into())
}
fn id(s: &str) -> Result<Uuid> { Uuid::parse_str(s).ok().filter(|u| !u.is_nil()).ok_or(InspectionError::Denied) }

// Narrow read-only SQL: don't hydrate task images, subtasks, history or project archives.
fn resolve(path: &Path, project: Uuid, task: Uuid, owner: &ContextOwner) -> Result<Target> {
    let db_id = database_id(path)?;
    let mut conn = Connection::open_with_flags(path,OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let db = conn.transaction()?;
    resolve_db(&db, db_id, project, task, owner)
}

fn requires_private_owner() -> bool {
    !matches!(crate::native_sources::Authority::installation(), crate::native_sources::Authority::Single)
}

fn require_editor_source(endpoint: &str, incarnation: &str) -> Result<()> {
    use crate::native_sources::{Authority, Role};
    match Authority::installation() {
        Authority::Single => Ok(()),
        Authority::Normal(_) => crate::native_sources::verify_ready_endpoint(endpoint, incarnation).map_err(|_| InspectionError::Denied),
        Authority::Pair(registry) if registry.role(endpoint) == Some(Role::PrivateEditor) =>
            crate::native_sources::verify_ready_endpoint(endpoint, incarnation).map_err(|_| InspectionError::Denied),
        _ => Err(InspectionError::Denied),
    }
}

fn resolve_db(db: &Connection, db_id: DatabaseId, project: Uuid, task: Uuid, owner: &ContextOwner) -> Result<Target> {
    let p = project.to_string(); let t = task.to_string();
    let (managed,native,status,state,attempt) = db.query_row(
        "SELECT t.agent_id,t.native_source_json IS NOT NULL,t.status,t.execution_state,a.attempt_id FROM tasks t LEFT JOIN connection_task_attempts a ON a.task_id=t.id WHERE t.project_id=?1 AND t.id=?2",
        params![p,t],|r| Ok((r.get::<_,Option<String>>(0)?,r.get::<_,bool>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,Option<String>>(4)?))).optional()?.ok_or(InspectionError::NotFound)?;
    let binding = db.query_row("SELECT endpoint,incarnation,workspace_id,json_extract(binding,'$.revision'),json_extract(binding,'$.durable_id') FROM project_workspace_bindings WHERE project_id=?1 AND endpoint IS NOT NULL AND incarnation IS NOT NULL AND workspace_id IS NOT NULL AND json_extract(binding,'$.durable_id') IS NOT NULL AND json_extract(binding,'$.status')='ready'", [&p], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,u64>(3)?,r.get::<_,String>(4)?))).optional()?;
    if requires_private_owner() {
        let (endpoint, incarnation, ..) = binding.as_ref().ok_or(InspectionError::Denied)?;
        require_editor_source(endpoint, incarnation)?;
    }
    let selection = Selection { db:db_id, project, task, owner:owner.clone(), attempt:attempt.as_deref().map(id).transpose()? };
    let mut key = CaptureKey { selection, binding, native: None };
    let selection = &key.selection;
    let mode = match owner {
        ContextOwner::Managed { agent_id } if !native && managed.as_deref().and_then(|s|id(s).ok())==Some(*agent_id) => {
            if state=="running" && status=="doing" && selection.attempt.is_some() {
                let proof = db.query_row("SELECT p.session_id,p.instance_id,r.runtime_id FROM project_session_provenance p JOIN project_managed_runtimes r USING(project_id,slot_key) JOIN project_workspace_bindings b USING(project_id) WHERE p.project_id=?1 AND p.task_id=?2 AND p.active=1 AND p.session_id IS NOT NULL AND p.instance_id IS NOT NULL AND p.binding_revision=json_extract(b.binding,'$.revision') AND p.endpoint=b.endpoint AND p.incarnation=b.incarnation AND p.workspace_id=b.workspace_id AND (p.slot_key=?3 OR p.slot_key=?4) AND json_extract(r.evidence,'$.phase')='running' AND json_extract(r.evidence,'$.session')=p.session_id AND json_extract(r.evidence,'$.identity.workspace_durable_id')=json_extract(b.binding,'$.durable_id') AND json_extract(r.evidence,'$.identity.incarnation')=p.incarnation AND json_extract(r.evidence,'$.identity.endpoint')=p.endpoint AND NOT EXISTS (SELECT 1 FROM managed_model_changes WHERE runtime_id=r.runtime_id AND receipt IS NULL)",
                    params![p,t,format!("agent:{agent_id}"),format!("agent:{agent_id}:task:{task}")], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).optional()?;
                match proof {
                    Some((session,instance,runtime)) if key.binding.is_some() => {
                        let instance=id(&instance)?;
                        runtime::dispatch(selection, &session, instance, id(&runtime)?)
                            .map_or(Mode::Inactive,|dispatch| Mode::Live{dispatch,instance,session})
                    }
                    _ => Mode::Inactive,
                }
            } else if selection.attempt.is_some() && (state=="failed" || (status=="done" && state=="succeeded")) {
                let reg = REGISTRY.lock().map_err(|_| InspectionError::Internal)?;
                Mode::Completed(reg.frozen.get(&key).filter(|f| f.expires > Instant::now()).map(|f| f.stamp.clone()))
            } else { Mode::Inactive }
        }
        ContextOwner::Native{agent_id,occupancy_id,prompt_id} if native && !agent_id.is_empty() && !occupancy_id.is_nil() && !prompt_id.is_empty() => {
            let proof = db.query_row("SELECT n.session_id,n.endpoint,n.workspace_durable_id,json_extract(t.native_source_json,'$.tab_id'),json_extract(t.native_source_json,'$.session_file') FROM tasks t JOIN native_task_prompts n ON n.project_id=t.project_id AND n.task_id=t.id AND n.session_id=json_extract(t.native_source_json,'$.session_id') AND n.prompt_id=json_extract(t.native_source_json,'$.prompt_id') AND n.endpoint=json_extract(t.native_source_json,'$.endpoint') AND n.workspace_durable_id=json_extract(t.native_source_json,'$.workspace_durable_id') WHERE t.project_id=?1 AND t.id=?2 AND n.prompt_id=?3 AND json_extract(t.native_source_json,'$.agent_id')=?4 AND json_extract(t.native_source_json,'$.occupancy_id')=?5",params![p,t,prompt_id,agent_id,occupancy_id.to_string()],|r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?))).optional()?.ok_or(InspectionError::Denied)?;
            if proof.0.is_empty() || proof.1.is_empty() || proof.3.is_empty() || proof.4.is_empty() { return Err(InspectionError::Denied); }
            let source=NativeProof {session:proof.0,endpoint:proof.1,durable:id(&proof.2)?,tab:proof.3,file:proof.4};
            let live = if status=="doing" && (state=="running" || state=="idle") && key.binding.is_some() {
                // Exactly one independently captured private root on this current
                // binding. Ordinary uninstrumented OMPs never become consumers.
                let runtime: Option<String> = db.query_row(
                    "SELECT CASE WHEN count(*)=1 THEN min(r.runtime_id) END
                     FROM project_managed_runtimes r JOIN project_workspace_bindings b USING(project_id)
                     JOIN tasks t ON t.project_id=r.project_id
                     WHERE t.project_id=?1 AND t.id=?2 AND b.endpoint=?3
                       AND json_extract(b.binding,'$.durable_id')=?4
                       AND json_extract(t.native_source_json,'$.activity') IN ('working','blocked','idle')
                       AND COALESCE(json_extract(t.native_source_json,'$.agent_deleted'),0)=0
                       AND NOT EXISTS(SELECT 1 FROM native_runtime_task_deletions WHERE task_id=t.id)
                       AND json_extract(r.evidence,'$.phase')='running'
                       AND json_extract(r.evidence,'$.identity.endpoint')=b.endpoint
                       AND json_extract(r.evidence,'$.identity.incarnation')=b.incarnation
                       AND json_extract(r.evidence,'$.identity.workspace_durable_id')=?4
                       AND json_extract(r.evidence,'$.workspace')=b.workspace_id
                       AND json_extract(r.evidence,'$.pane')=?5 AND json_extract(r.evidence,'$.tab')=?6
                       AND json_extract(r.evidence,'$.session')=?7 AND json_extract(r.evidence,'$.session_file')=?8",
                    params![p,t,source.endpoint,source.durable.to_string(),agent_id,source.tab,source.session,source.file],|r|r.get(0))?;
                runtime.and_then(|r| id(&r).ok()).and_then(|runtime| {
                    runtime::native_instance(selection,runtime,&source).map(|instance| Mode::Live {
                        dispatch:runtime,instance,session:source.session.clone()
                    })
                })
            } else {None};
            key.native=Some(source);
            if let Some(live)=live { live }
            else if status=="done" && matches!(state.as_str(),"failed"|"succeeded") {
                let reg=REGISTRY.lock().map_err(|_|InspectionError::Internal)?;
                Mode::Completed(reg.frozen.get(&key).filter(|f|f.expires>Instant::now()).map(|f|f.stamp.clone()))
            } else {Mode::NativeSnapshot}
        }
        _ => return Err(InspectionError::Denied),
    };
    Ok(Target { key, mode })
}

/// Private, in-process operator API. This variant delegates metrics only. Never
/// call it from an HTTP/model handler; disclosed entries require explicit consent.
pub async fn issue_grant(database:&Path,project:Uuid,task:Uuid,owner:ContextOwner) -> Result<String> {
    issue(database, project, task, &owner, false).await
}
async fn issue(database:&Path,project:Uuid,task:Uuid,owner:&ContextOwner,entries:bool) -> Result<String> {
    issue_with_draft(database, project, task, owner, entries, None).await
}

async fn issue_with_draft(database:&Path,project:Uuid,task:Uuid,owner:&ContextOwner,entries:bool,draft_uid:Option<u32>) -> Result<String> {
    if draft_uid.is_some() && !entries { return Err(InspectionError::Denied); }
    let target = resolve(database,project,task,owner)?;
    if requires_private_owner() {
        let Mode::Live { dispatch, .. } = &target.mode else { return Err(InspectionError::Denied) };
        runtime::attest_grant(&target.key.selection, *dispatch).await.ok_or(InspectionError::Denied)?;
        if resolve(database, project, task, owner)? != target { return Err(InspectionError::Denied); }
    }
    let secret = nonce()?;
    let mut reg=REGISTRY.lock().map_err(|_| InspectionError::Internal)?;
    reg.purge();
    if reg.grants.len()>=MAX_GRANTS { return Err(InspectionError::Denied); }
    reg.grants.insert(digest(&secret)?,Grant {target,expires:Instant::now()+GRANT_TTL,entries,draft_uid});
    Ok(secret)
}
/// Policy withdrawal also purges the captured projection for this scope.
pub fn revoke_grant(secret:&str) -> Result<()> {
    let mut reg=REGISTRY.lock().map_err(|_| InspectionError::Internal)?;
    if let Some(grant)=reg.grants.remove(&digest(secret)?) { reg.frozen.remove(&grant.target.key); }
    Ok(())
}
fn authorized(key:&[u8;32],project:Uuid,task:Uuid,owner:&ContextOwner) -> Result<(Target,bool,Instant)> {
    let reg=REGISTRY.lock().map_err(|_| InspectionError::Internal)?;
    let g=reg.grants.get(key).filter(|g|g.expires>Instant::now() && g.target.key.selection.project==project && g.target.key.selection.task==task && &g.target.key.selection.owner==owner).ok_or(InspectionError::Denied)?;
    Ok((g.target.clone(),g.entries,g.expires))
}
fn empty(target:&Target, reason:&str) -> ContextReport {
    let s=&target.key.selection;
    ContextReport { basis:ContextBasis::Unavailable,reason:Some(reason.into()),project_id:s.project,task_id:s.task,owner:s.owner.clone(),
        session_id:match &target.mode { Mode::Live{session,..}=>Some(session.clone()),_=>target.key.native.as_ref().map(|n|n.session.clone()) },
        attempt:s.attempt,sampled_at_ms:None,window:None,categories:Vec::new(),entries:Vec::new() }
}
fn public_fields(database:&Path,target:&Target, report:&mut ContextReport) -> Result<()> {
    // Only task fields already published to this selected task. No transcript,
    // paths, private errors, tool bodies, attachments, estimates or fake timestamps.
    let s=&target.key.selection;
    let mut db = Connection::open_with_flags(database,OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let conn = db.transaction()?;
    // Resolve and select under one SQLite snapshot: a temporary A→B→A
    // reassignment must not contribute B's public text to A's read.
    if resolve_db(&conn, database_id(database)?, s.project, s.task, &s.owner)? != *target {
        return Err(InspectionError::Denied);
    }
    let native=target.key.native.is_some();
    let (request,result)=conn.query_row("SELECT substr(CAST(CASE WHEN ?3 THEN description ELSE COALESCE(description,title) END AS BLOB),1,?4),substr(CAST(CASE WHEN ?3 THEN NULL ELSE execution_output END AS BLOB),1,?4) FROM tasks WHERE project_id=?1 AND id=?2",params![s.project.to_string(),s.task.to_string(),native,MAX_PUBLISHED_TEXT+1],|r|Ok((r.get::<_,Option<Vec<u8>>>(0)?,r.get::<_,Option<Vec<u8>>>(1)?))).optional()?.ok_or(InspectionError::Denied)?;
    for (bytes,category,label) in [(request,"user",if native {"User prompt"} else {"Task request"}),(result,"assistant","Published result")] {
        let Some(mut bytes)=bytes.filter(|b|!b.is_empty()) else {continue};
        let truncated=bytes.len()>MAX_PUBLISHED_TEXT;
        if truncated { bytes.truncate(MAX_PUBLISHED_TEXT); if let Err(e)=std::str::from_utf8(&bytes) {bytes.truncate(e.valid_up_to());} }
        let text=String::from_utf8(bytes).map_err(|_|InspectionError::Internal)?;
        report.entries.push(ContextEntry {category:category.into(),label:label.into(),raw:Some(text),timestamp_ms:None,estimate:None,tool:None,truncated});
    }
    if !report.entries.is_empty() { report.basis=ContextBasis::TaskSnapshot; report.reason=Some("Only public task details are available. Live usage couldn’t be verified.".into()); }
    Ok(())
}

pub async fn read(database:&Path, executor:&VerifiedOmpExecutor, project:Uuid, task:Uuid, request:ContextReadRequest) -> Result<ContextReport> {
    read_authorized(database, executor, project, task, &request.owner, digest(&request.grant)?).await
}

// This boundary may collect only under a still-valid grant for this dispatch.
// Do not retain a seat, synthesize a grant, or start an archive-wide sampler.
pub(crate) async fn capture_completion(database: &Path, executor: &VerifiedOmpExecutor, s: &Selection, dispatch: Uuid) {
    let found = REGISTRY.lock().ok().and_then(|reg| {
        reg.grants.iter().filter(|(_,g)| g.expires > Instant::now()
            && g.target.key.selection == *s && matches!(g.target.mode, Mode::Live { dispatch: d, .. } if d == dispatch))
            .max_by_key(|(_,g)| (g.entries, g.expires)).map(|(key,_)| *key)
    });
    if let Some(key) = found {
        let _ = read_authorized(database, executor, s.project, s.task, &s.owner, key).await;
    }
}

async fn read_authorized(database: &Path, executor: &VerifiedOmpExecutor, project: Uuid, task: Uuid,
    owner: &ContextOwner, key: [u8;32]) -> Result<ContextReport> {
    let (target,entries,expires)=authorized(&key,project,task,owner)?;
    let deadline = expires.min(Instant::now() + Duration::from_secs(5));
    let recheck=|| -> Result<()> {
        if resolve(database,project,task,owner).map_err(|_|InspectionError::Denied)? != target
            || authorized(&key,project,task,owner)?.0 != target {
            return Err(InspectionError::Denied);
        }
        Ok(())
    };
    recheck()?;
    let mut report=empty(&target,"Trackr couldn’t verify a context snapshot for this task.");
    match &target.mode {
        Mode::Live { dispatch, instance, .. } => {
            let limit=deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(limit,runtime::sample(executor,&target.key.selection,*dispatch,entries,limit,|| {
                Instant::now() < deadline && recheck().is_ok() && Instant::now() < deadline
            })).await {
                Ok(Ok((data,snapshot,generation))) => {
                    recheck()?;
                    report.basis=ContextBasis::ActiveRuntime; report.reason=None; report.window=data.window; report.categories=data.categories; report.entries=data.entries; report.sampled_at_ms=Some(data.sampled_at_ms);
                    let mut reg=REGISTRY.lock().map_err(|_|InspectionError::Internal)?;
                    reg.purge();
                    if !reg.grants.contains_key(&key) {return Err(InspectionError::Denied);}
                    if Instant::now() >= deadline {
                        return Ok(empty(&target,"The agent didn’t return a context snapshot in time."));
                    }
                    let stamp = ArchiveStamp { dispatch: *dispatch, instance: *instance, snapshot, generation };
                    reg.freeze(&target, &report, stamp, entries);
                    return Ok(report);
                }
                Ok(Err(runtime::BUSY)) if requires_private_owner() => {
                    // Busy is an authenticated answer, not snapshot permission.
                    // Re-attest the exact still-connected seat before reporting it.
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    tokio::time::timeout(remaining, runtime::attest_grant(&target.key.selection, *dispatch))
                        .await.ok().flatten().ok_or(InspectionError::Denied)?;
                    report.reason = Some(runtime::BUSY.into());
                }
                _ if requires_private_owner() => return Err(InspectionError::Denied),
                Ok(Err(reason))=>report.reason=Some(reason.into()),
                Err(_)=>report.reason=Some("The agent didn’t return a context snapshot in time.".into()),
            }
        }
        Mode::Completed(stamp) => {
            let stored = {
                let mut reg = REGISTRY.lock().map_err(|_| InspectionError::Internal)?;
                reg.purge();
                reg.frozen.get(&target.key).filter(|f| Some(&f.stamp)==stamp.as_ref()).map(|f| f.report.clone())
            };
            if let Some(mut saved)=stored {
                saved.basis=ContextBasis::TaskSnapshot; saved.reason=Some("Showing the last verified snapshot from this completed attempt.".into());
                if !entries { saved.entries.clear(); saved.categories.clear(); }
                report=saved;
            } else if entries { public_fields(database,&target,&mut report)?; }
        }
        Mode::NativeSnapshot if entries => public_fields(database,&target,&mut report)?,
        Mode::Inactive|Mode::NativeSnapshot=>{},
    }
    recheck()?;
    Ok(report)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MintRequest {
    project_id: Uuid,
    task_id: Uuid,
    owner: ContextOwner,
    #[serde(default)] entries: bool,
    #[serde(default)] draft: bool,
}

const OWNER_WIRE: &str = "trackr.owner/1";
pub(crate) const INPUT_EDIT_FRAME: usize = 2 * 1024 * 1024;
pub(crate) const INPUT_SAMPLE_FRAME: usize = owner::ROOT_SAMPLE_FRAME + 8 * 1024 * 1024;

#[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum OperatorProjection {
    #[default] #[serde(skip)] Storage,
    #[serde(rename="paper/1")] Paper,
    #[serde(rename="paper/2")] RequestInputs,
    #[serde(rename="paper/3")] RequestObservation,
}

impl OperatorProjection {
    pub(crate) fn inputs(self) -> bool { matches!(self, Self::RequestInputs | Self::RequestObservation) }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerEnvelope<'a> {
    v: &'a str,
    api_url: &'a str,
    #[serde(default)] projection: OperatorProjection,
    // Existing clients deny unknown receipt fields. They must opt in to the new
    // directory-bearing full-session list; the new category list always includes it.
    #[serde(default, deserialize_with = "owner::present")] preset_directory: Option<bool>,
    request: owner::OwnerRequest,
}

#[derive(Serialize)]
#[serde(untagged)]
enum OwnerReply<T> {
    Document { v: &'static str, document: T },
    Failure { v: &'static str, error: owner::Error },
}

#[derive(Clone, Copy)]
enum PeerAccess { Operator(u32), TrustedLocal(u32) }

async fn handle_operator_peer(
    stream: &mut tokio::net::UnixStream, access: PeerAccess, database: &Path, workdir: &Path, api_url: &str, origin: Option<&str>,
    serial: &tokio::sync::Mutex<()>,
) -> Option<()> {
    let (PeerAccess::Operator(uid) | PeerAccess::TrustedLocal(uid)) = access;
    if !stream.peer_cred().is_ok_and(|cred| cred.uid() == uid) { return None; }
    let bytes = tokio::time::timeout(Duration::from_secs(2), runtime::frame(stream, INPUT_EDIT_FRAME)).await.ok()?.ok()?;
    // Parse distinct strict envelopes. A versioned request can never fall
    // through to mint: v, api_url and request are unknown fields there.
    let mut response = if let Ok(envelope) = serde_json::from_slice::<OwnerEnvelope<'_>>(&bytes) {
        let version = envelope.request.action.operator_wire();
        let storage = envelope.projection == OperatorProjection::Storage && envelope.v == OWNER_WIRE;
        let projection = envelope.projection;
        let input_edit = matches!(envelope.request.action, owner::Operation::EditRequestInput { .. });
        let unsupported = storage && match &envelope.request.action {
            owner::Operation::SavePreset { .. } | owner::Operation::LoadPreset { .. } | owner::Operation::ListCategoryPresets
                | owner::Operation::SaveCategoryPreset { .. } | owner::Operation::LoadCategoryPreset { .. } => true,
            owner::Operation::ReadSince { stamp, .. } => !stamp.starts_with("read:"),
            _ => false,
        };
        let unsupported = unsupported || projection == OperatorProjection::RequestObservation && !envelope.request.action.paper_read();
        let full_listing = matches!(envelope.request.action, owner::Operation::ListPresets);
        let unsupported = unsupported || envelope.preset_directory.is_some_and(|want| !want || !full_listing || storage);
        // Both authenticated listeners serve the same database and archive directories.
        // A second transport cannot interleave an edit or rotate a sample during a preset.
        let _serial = serial.lock().await;
        let result = if envelope.v != version || unsupported || (input_edit && !projection.inputs()) || (!input_edit && bytes.len() >= 64*1024) {
            Err(owner::Error::Invalid)
        } else if origin != Some(envelope.api_url) {
            Err(owner::Error::Denied)
        } else if envelope.request.action.is_preset() {
            owner::preset_operation(database, workdir, envelope.request).await.map(|mut document| {
                if full_listing && envelope.preset_directory != Some(true) { document.preset_directory = None; }
                document
            })
        } else if input_edit || matches!(envelope.request.action, owner::Operation::SaveLive { .. }) {
            // The live route owns the send and receipt deadlines. Dropping it
            // after dispatch would misreport a possibly applied save as unavailable.
            owner::operate(database, envelope.request, projection).await
        } else {
            // A follow timeout is not an affirmative same-occupancy witness.
            let timeout = if matches!(envelope.request.action, owner::Operation::ReadSince { .. }) {
                owner::Error::Denied
            } else { owner::Error::Unavailable };
            tokio::time::timeout(Duration::from_secs(5), owner::operate(database, envelope.request, projection))
                .await.unwrap_or(Err(timeout))
        };
        match result {
            Ok(document) if storage => serde_json::to_vec(&OwnerReply::Document { v: version, document: owner::storage_read_view(document) }),
            Ok(document) => serde_json::to_vec(&OwnerReply::Document { v: version, document }),
            // A v1 client can only recognize a definite pre-dispatch refusal
            // in its own reply envelope. Do not report an ambiguous live write.
            Err(error) => serde_json::to_vec(&OwnerReply::<()>::Failure { v: if envelope.v == OWNER_WIRE { OWNER_WIRE } else { version }, error }),
        }.ok()?
    } else if let PeerAccess::Operator(uid) = access && bytes.len() + 1 < 8192
        && let Ok(request) = serde_json::from_slice::<MintRequest>(&bytes) {
        let reply = match issue_with_draft(database,request.project_id,request.task_id,&request.owner,
            request.entries, request.draft.then_some(uid)).await {
            Ok(grant) => serde_json::json!({"status":"ok","api_url":api_url,"project_id":request.project_id,"task_id":request.task_id,"owner":request.owner,"grant":grant}),
            Err(_) => serde_json::json!({"status":"denied"}),
        };
        serde_json::to_vec(&reply).ok()?
    } else {
        serde_json::to_vec(&OwnerReply::<()>::Failure { v: OWNER_WIRE, error: owner::Error::Invalid }).ok()?
    };
    response.push(b'\n');
    tokio::time::timeout(Duration::from_secs(1), stream.write_all(&response)).await.ok()?.ok()
}

// A crash leaves the socket in place. Never unlink/rebind an existing pathname.
pub(crate) struct BoundSocket {
    listener: UnixListener,
    _unlink: runtime::SocketFile,
    // For a trusted-local socket, keep its pinned parent through unlink (field drop order).
    _parent: Option<fs::File>,
}

impl BoundSocket {
    fn bind(path: &Path, mode: u32, parent: Option<fs::File>) -> std::io::Result<Self> {
        let listener = UnixListener::bind(path)?;
        let guard = runtime::SocketFile::protect(path, mode)?;
        Ok(Self { listener, _unlink: guard, _parent: parent })
    }

    pub(crate) fn trusted_local(path: &Path) -> anyhow::Result<Self> {
        let (parent, path) = crate::context_client::trusted_local_target(path)?;
        Ok(Self::bind(&path, 0o600, Some(parent))?)
    }

    pub(crate) async fn accept(&self) -> std::io::Result<tokio::net::UnixStream> {
        self.listener.accept().await.map(|(stream, _)| stream)
    }

    fn serve(self, access: PeerAccess, database: &Path, workdir: &Path, api_url: &str, serial: Arc<tokio::sync::Mutex<()>>) {
        let database = database.to_owned();
        let workdir = workdir.to_owned();
        let api_url = api_url.to_owned();
        let origin = crate::context_client::origin(&api_url).ok();
        tokio::spawn(async move {
            let socket = self;
            while let Ok(mut stream) = socket.accept().await {
                let _ = handle_operator_peer(&mut stream, access, &database, &workdir, &api_url, origin.as_deref(), &serial).await;
            }
        });
    }
}

/// Witness that *this backend* bound the editor transport; a configured pathname
/// alone (including another backend's socket) does not authorize native launch.
pub(crate) struct LocalEditorSocket { path: PathBuf, node: (u64, u64) }

impl LocalEditorSocket {
    pub(crate) fn available(&self) -> bool {
        crate::context_client::trusted_local_target(&self.path).ok().is_some_and(|(_dir, target)|
            fs::symlink_metadata(target).is_ok_and(|m| (m.dev(), m.ino()) == self.node
                && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o7777 == 0o600 && m.nlink() == 1))
    }
}

pub(crate) fn start_operator_listener(database:&Path, workdir:&Path, api_url:&str) -> Option<LocalEditorSocket> {
    let operator = std::env::var_os("TRACKR_CONTEXT_OPERATOR_SOCKET").map(PathBuf::from);
    let local = std::env::var_os(crate::context_client::TRUSTED_LOCAL_SOCKET).map(PathBuf::from);
    if operator.is_none() && local.is_none() { return None; }
    let backend=unsafe {libc::geteuid()};
    // A daemon (or tool running under its OS identity) must not be able to
    // bypass the other reader's private file permissions.
    let unprivileged = fs::read_to_string("/proc/self/status").is_ok_and(|s| {
        ["CapEff:", "CapInh:", "CapPrm:", "CapAmb:"].iter().all(|name| {
            s.lines().find_map(|line| line.strip_prefix(name)).is_some_and(|v| u64::from_str_radix(v.trim(),16)==Ok(0))
        })
    });
    if backend == 0 || !unprivileged {
        eprintln!("Context sockets require an unprivileged backend.");
        return None;
    }
    let mut editor = None;
    let serial = Arc::new(tokio::sync::Mutex::new(()));
    if let Some(path) = local {
        match BoundSocket::trusted_local(&path) {
            Ok(socket) => {
                editor = Some(LocalEditorSocket { path, node: socket._unlink.inode() });
                socket.serve(PeerAccess::TrustedLocal(backend), database, workdir, api_url, Arc::clone(&serial));
            }
            Err(_) => eprintln!("Trusted-local Context requires an unused socket path in a private 0700 directory."),
        }
    }

    // The original operator authority is independent and always requires a distinct UID.
    let Some(path) = operator else { return editor };
    let uid=std::env::var("TRACKR_CONTEXT_OPERATOR_UID").ok().and_then(|s|s.parse::<u32>().ok());
    let Some(uid)=uid.filter(|uid|*uid!=backend) else {eprintln!("Context operator socket requires a distinct configured operator UID.");return editor};
    let Some(dir)=path.parent() else {return editor};
    if !path.is_absolute() || fs::canonicalize(dir).ok().as_deref()!=Some(dir) || !fs::symlink_metadata(dir).is_ok_and(|m|m.is_dir()&&m.uid()==backend&&m.mode()&0o022==0) {eprintln!("Unsafe context operator socket directory.");return editor;}
    match BoundSocket::bind(&path, 0o660, None) {
        Ok(socket) => socket.serve(PeerAccess::Operator(uid), database, workdir, api_url, serial),
        Err(_) => eprintln!("Context operator socket could not be bound."),
    }
    editor
}

/// Expire sensitive memory even when no client ever refreshes its view.
pub(crate) fn purge_expired() { if let Ok(mut reg)=REGISTRY.lock() {reg.purge();} }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::UsageGuard;

    #[tokio::test]
    async fn broker_listener_restarts_after_shutdown_but_never_reclaims_a_replacement() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("launch.sock");
        let bind = || {
            let parent = fs::File::open(dir.path()).unwrap();
            let anchored = PathBuf::from(format!("/proc/self/fd/{}/launch.sock", parent.as_raw_fd()));
            BoundSocket::bind(&anchored, 0o600, Some(parent))
        };
        let socket = bind().unwrap();
        assert!(bind().is_err(), "live listener must never be replaced");
        let worker = tokio::spawn(async move { socket.accept().await });
        tokio::task::yield_now().await;
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        assert!(!path.exists(), "runtime shutdown must remove its own procfd-relative socket");

        let restarted = bind().unwrap();
        fs::rename(&path, dir.path().join("original")).unwrap();
        let replacement = bind().unwrap();
        let inode = fs::symlink_metadata(&path).unwrap().ino();
        drop(restarted);
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), inode);
        drop(replacement);
        // Emulate an unclean exit without a guard: a leftover socket name is
        // not a provenance record and cannot authorize later removal.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let stale = fs::symlink_metadata(&path).unwrap().ino();
        assert!(bind().is_err());
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), stale);
    }

    #[tokio::test]
    async fn trusted_local_frames_are_owner_only_and_peer_and_origin_bound() {
        const URL: &str = "http://127.0.0.1:8101";
        async fn exchange(f: &Fixture, uid: u32, payload: &serde_json::Value) -> Option<serde_json::Value> {
            let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
            let mut bytes = serde_json::to_vec(payload).unwrap();
            bytes.push(b'\n');
            client.write_all(&bytes).await.unwrap();
            handle_operator_peer(&mut server, PeerAccess::TrustedLocal(uid), &f.path, f._dir.path(), URL, Some(URL), &tokio::sync::Mutex::new(())).await?;
            drop(server);
            serde_json::from_slice(&runtime::frame(&mut client, 8192).await.unwrap()).ok()
        }
        let f = Fixture::new();
        let uid = unsafe { libc::geteuid() };
        let agent = Uuid::new_v4();
        let owner = ContextOwner::Managed { agent_id: agent };
        f.conn.execute("INSERT INTO managed_agents(id,project_id,name,model,color) VALUES(?1,?2,'owner','provider/model','#0099aa')",
            params![agent.to_string(),f.project.to_string()]).unwrap();
        f.conn.execute("UPDATE tasks SET agent_id=?1 WHERE id=?2", params![agent.to_string(),f.task.to_string()]).unwrap();
        let mut envelope = serde_json::json!({"v":OWNER_WIRE,"api_url":URL,
            "request":{"project_id":f.project,"owner":owner,"op":"add","expected_revision":0,"text":"future note"}});
        assert!(exchange(&f, uid.wrapping_add(1), &envelope).await.is_none());
        envelope["api_url"] = "http://127.0.0.1:8102".into();
        assert_eq!(exchange(&f, uid, &envelope).await.unwrap()["error"], "denied");
        envelope["api_url"] = URL.into();
        assert_eq!(exchange(&f, uid, &envelope).await.unwrap()["document"]["revision"], 1);
        assert_eq!(exchange(&f, uid, &envelope).await.unwrap()["error"], "conflict");

        let mut input = serde_json::json!({"v":"trackr.owner.request-write/1","api_url":URL,"projection":"paper/1",
            "request":{"project_id":f.project,"owner":owner,"op":"edit_request_input","session_id":"session","stamp":"loaded",
                "expected_scope":{"session_id":"session","epoch":Uuid::new_v4()},
                "request_edit":{"revision":"revision","id":"row","action":"exclude"}}});
        assert_eq!(exchange(&f, uid, &input).await.unwrap()["error"], "invalid");
        input["projection"] = "paper/2".into();
        // A name in the project is not a connected runtime, even on the new protocol.
        assert_eq!(exchange(&f, uid, &input).await.unwrap()["error"], "unavailable");
        input["projection"] = "paper/3".into();
        assert_eq!(exchange(&f, uid, &input).await.unwrap()["error"], "invalid");

        let mut list = serde_json::json!({"v":OWNER_WIRE,"api_url":URL,
            "request":{"project_id":f.project,"owner":owner,"op":"list_category_presets"}});
        // The storage-only read frame cannot enumerate category archives.
        assert_eq!(exchange(&f,uid,&list).await.unwrap()["error"],"invalid");
        list["projection"] = "paper/2".into();
        let doc = exchange(&f,uid,&list).await.unwrap();
        assert_eq!(doc["document"]["presets"],serde_json::json!([]));
        assert_eq!(doc["document"]["preset_directory"],serde_json::json!(f._dir.path().join("CategoryPresets")));
        list["preset_directory"] = true.into();
        assert_eq!(exchange(&f,uid,&list).await.unwrap()["error"],"invalid");
        list["request"]["op"] = "list_presets".into();
        assert_eq!(exchange(&f,uid,&list).await.unwrap()["document"]["preset_directory"],serde_json::json!(f._dir.path().join("ContextPresets")));
        list.as_object_mut().unwrap().remove("preset_directory");
        assert!(exchange(&f,uid,&list).await.unwrap()["document"].get("preset_directory").is_none());
        let mut guard = serde_json::json!({"v":OWNER_WIRE,"api_url":URL,
            "request":{"op":"load_category_preset","project_id":f.project,"owner":owner,"name":"Missing","stamp":"seen",
                "session_id":"session","expected_revision":1,"expected_scope":{"session_id":"session","epoch":Uuid::new_v4()},
                "destination":{"kind":"root"}}});
        assert_eq!(exchange(&f,uid,&guard).await.unwrap()["error"],"invalid");
        guard["projection"] = "paper/3".into();
        assert_eq!(exchange(&f,uid,&guard).await.unwrap()["error"],"invalid");
        guard["projection"] = "paper/2".into();
        assert_eq!(exchange(&f,uid,&guard).await.unwrap()["error"],"denied");

        for draft in [false, true] {
            // The same request would qualify for a grant on the separate operator channel.
            let grant = issue_with_draft(&f.path, f.project, f.task, &owner, true, draft.then_some(uid)).await.unwrap();
            revoke_grant(&grant).unwrap();
            let mint = serde_json::json!({"project_id":f.project,"task_id":f.task,"owner":owner,"entries":true,"draft":draft});
            assert_eq!(exchange(&f, uid, &mint).await.unwrap(), serde_json::json!({"v":OWNER_WIRE,"error":"invalid"}));
        }
    }

    #[tokio::test]
    async fn trusted_local_bind_requires_private_directory_and_never_replaces_stale_socket() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("owner.sock");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(BoundSocket::trusted_local(&path).is_err());
        assert!(!path.exists());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        if unsafe { libc::geteuid() } == 0 {
            assert!(BoundSocket::trusted_local(&path).is_err());
            return;
        }
        let bound = BoundSocket::trusted_local(&path).unwrap();
        assert_eq!(path.symlink_metadata().unwrap().mode() & 0o7777, 0o600);
        drop(bound);
        assert!(!path.exists());
        drop(UnixListener::bind(&path).unwrap()); // inode left behind by an unclean shutdown
        let before = path.symlink_metadata().unwrap();
        assert!(BoundSocket::trusted_local(&path).is_err());
        let after = path.symlink_metadata().unwrap();
        assert_eq!((before.dev(), before.ino(), before.mode()), (after.dev(), after.ino(), after.mode()));
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        path: PathBuf,
        conn: Connection,
        project: Uuid,
        task: Uuid,
        executor: VerifiedOmpExecutor,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("inspection.sqlite");
            crate::store::initialize(&path).unwrap();
            let conn = Connection::open(&path).unwrap();
            let project = Uuid::new_v4();
            let task = Uuid::new_v4();
            conn.execute("INSERT INTO projects(id,name) VALUES(?1,'fixture')", [project.to_string()]).unwrap();
            conn.execute("INSERT INTO tasks(id,project_id,title,status,execution_state) VALUES(?1,?2,'public request','done','succeeded')",params![task.to_string(),project.to_string()]).unwrap();
            let executor = VerifiedOmpExecutor::new(path.clone(),dir.path().into(),UsageGuard::disabled(),"http://127.0.0.1:1".into());
            Self { _dir:dir,path,conn,project,task,executor }
        }
        async fn read(&self, owner: &ContextOwner, grant: &str) -> Result<ContextReport> {
            read(&self.path,&self.executor,self.project,self.task,ContextReadRequest{owner:owner.clone(),grant:grant.into()}).await
        }
    }

    #[tokio::test]
    async fn completed_grants_bind_attempt_rights_and_revocation() {
        let f = Fixture::new();
        let agent = Uuid::new_v4();
        let owner = ContextOwner::Managed { agent_id: agent };
        f.conn.execute("INSERT INTO managed_agents(id,project_id,name,model,color) VALUES(?1,?2,'owner','provider/model','#0099aa')",params![agent.to_string(),f.project.to_string()]).unwrap();
        f.conn.execute("UPDATE tasks SET agent_id=?1,execution_output='published',execution_error='private diagnostics' WHERE id=?2",params![agent.to_string(),f.task.to_string()]).unwrap();
        let attempt=Uuid::new_v4();
        f.conn.execute("INSERT INTO connection_task_attempts(task_id,attempt_id) VALUES(?1,?2)",params![f.task.to_string(),attempt.to_string()]).unwrap();

        let metrics=issue_grant(&f.path,f.project,f.task,owner.clone()).await.unwrap();
        assert_eq!(f.read(&owner,&metrics).await.unwrap().basis,ContextBasis::Unavailable);
        let full=issue(&f.path,f.project,f.task,&owner,true).await.unwrap();
        let report=f.read(&owner,&full).await.unwrap();
        assert_eq!(report.basis,ContextBasis::TaskSnapshot);
        assert_eq!(report.attempt,Some(attempt));
        assert_eq!(report.entries.iter().map(|e| e.raw.as_deref()).collect::<Vec<_>>(),[Some("public request"),Some("published")]);
        assert!(!serde_json::to_string(&report).unwrap().contains("private diagnostics"));
        assert!(report.window.is_none() && report.sampled_at_ms.is_none());
        assert!(matches!(f.read(&ContextOwner::Managed{agent_id:Uuid::new_v4()},&full).await,Err(InspectionError::Denied)));

        revoke_grant(&metrics).unwrap();
        assert!(matches!(f.read(&owner,&metrics).await,Err(InspectionError::Denied)));
        f.conn.execute("UPDATE connection_task_attempts SET attempt_id=?1 WHERE task_id=?2",params![Uuid::new_v4().to_string(),f.task.to_string()]).unwrap();
        assert!(matches!(f.read(&owner,&full).await,Err(InspectionError::Denied)));
    }

    #[tokio::test]
    async fn native_snapshot_requires_prompt_index_and_exact_occupancy() {
        let f=Fixture::new();
        let occupancy=Uuid::new_v4();
        let durable=Uuid::new_v4();
        let native=serde_json::json!({"session_id":"session","endpoint":"source","workspace_durable_id":durable,"tab_id":"t1","session_file":"/never-open-me.jsonl","prompt_id":"p1","agent_id":"a1","occupancy_id":occupancy});
        let owner=ContextOwner::Native{agent_id:"a1".into(),occupancy_id:occupancy,prompt_id:"p1".into()};
        let long=format!("{}界", "x".repeat(MAX_TEXT-1));
        f.conn.execute("UPDATE tasks SET description=?1,native_source_json=?2,execution_output='never borrow retained output' WHERE id=?3",params![long,native.to_string(),f.task.to_string()]).unwrap();
        assert!(matches!(issue(&f.path,f.project,f.task,&owner,true).await,Err(InspectionError::Denied)));
        f.conn.execute("INSERT INTO native_task_prompts(project_id,task_id,endpoint,workspace_durable_id,session_id,prompt_id) VALUES(?1,?2,'source',?3,'session','p1')",params![f.project.to_string(),f.task.to_string(),durable.to_string()]).unwrap();
        let grant=issue(&f.path,f.project,f.task,&owner,true).await.unwrap();
        let r=f.read(&owner,&grant).await.unwrap();
        assert_eq!(r.basis,ContextBasis::TaskSnapshot);
        assert_eq!(r.session_id.as_deref(),Some("session"));
        assert_eq!(r.entries.len(),1);
        assert!(!r.entries[0].truncated);
        assert_eq!(r.entries[0].raw.as_deref(),Some(long.as_str()));
        f.conn.execute("UPDATE tasks SET native_source_json=json_set(native_source_json,'$.occupancy_id',?1) WHERE id=?2",params![Uuid::new_v4().to_string(),f.task.to_string()]).unwrap();
        assert!(matches!(f.read(&owner,&grant).await,Err(InspectionError::Denied)));
        revoke_grant(&grant).unwrap();
    }

    #[tokio::test]
    async fn archive_grants_pin_one_confirmed_capture_and_never_outlive_revocation() {
        let f=Fixture::new();
        let owner=ContextOwner::Managed {agent_id:Uuid::new_v4()};
        let ContextOwner::Managed{agent_id}=owner else {unreachable!()};
        f.conn.execute("INSERT INTO managed_agents(id,project_id,name,model,color) VALUES(?1,?2,'owner','provider/model','#0099aa')",params![agent_id.to_string(),f.project.to_string()]).unwrap();
        f.conn.execute("UPDATE tasks SET agent_id=?1 WHERE id=?2",params![agent_id.to_string(),f.task.to_string()]).unwrap();
        f.conn.execute("INSERT INTO connection_task_attempts(task_id,attempt_id) VALUES(?1,?2)",params![f.task.to_string(),Uuid::new_v4().to_string()]).unwrap();
        let target=resolve(&f.path,f.project,f.task,&owner).unwrap();
        let mut report=empty(&target,"fixture");
        report.sampled_at_ms=Some(42);
        report.entries.push(ContextEntry {category:"assistant".into(),label:"Assistant response".into(),raw:Some("confirmed".into()),timestamp_ms:None,estimate:None,tool:None,truncated:false});
        let stamp=ArchiveStamp { dispatch:Uuid::new_v4(),instance:Uuid::new_v4(),snapshot:"one".into(),generation:7 };
        {
            let mut reg = REGISTRY.lock().unwrap();
            reg.freeze(&target, &report, stamp.clone(), true);
            let mut metrics_report = empty(&target, "metrics only");
            metrics_report.sampled_at_ms = Some(43);
            reg.freeze(&target, &metrics_report, ArchiveStamp { generation: 8, ..stamp }, false);
        }
        let metrics=issue_grant(&f.path,f.project,f.task,owner.clone()).await.unwrap();
        let full=issue(&f.path,f.project,f.task,&owner,true).await.unwrap();
        let saved=f.read(&owner,&metrics).await.unwrap();
        assert_eq!(saved.basis,ContextBasis::TaskSnapshot);
        assert_eq!(saved.sampled_at_ms,Some(42));
        assert!(saved.entries.is_empty());
        assert_eq!(f.read(&owner,&full).await.unwrap().entries[0].raw.as_deref(),Some("confirmed"));
        // A grant cannot silently select another immutable capture.
        REGISTRY.lock().unwrap().frozen.get_mut(&target.key).unwrap().stamp.generation+=1;
        assert!(matches!(f.read(&owner,&full).await,Err(InspectionError::Denied)));
        revoke_grant(&full).unwrap();
        assert!(!REGISTRY.lock().unwrap().frozen.contains_key(&target.key));
        let fresh=issue(&f.path,f.project,f.task,&owner,true).await.unwrap();
        REGISTRY.lock().unwrap().grants.get_mut(&digest(&fresh).unwrap()).unwrap().expires=Instant::now();
        assert!(matches!(f.read(&owner,&fresh).await,Err(InspectionError::Denied)));
    }

    #[tokio::test]
    async fn draft_reopen_preserves_bytes_and_rejects_stale_or_foreign_edits() {
        use draft::{DraftChange, DraftEdit, DraftError, DraftPresentation, DraftSaveRequest, UNCATEGORIZED};
        let f = Fixture::new();
        let (occupancy, durable) = (Uuid::new_v4(), Uuid::new_v4());
        let owner = ContextOwner::Native { agent_id: "a1".into(), occupancy_id: occupancy, prompt_id: "p1".into() };
        let native = serde_json::json!({"session_id":"original-session","endpoint":"source","workspace_durable_id":durable,"tab_id":"t1","session_file":"/never-read-synthetic.jsonl","prompt_id":"p1","agent_id":"a1","occupancy_id":occupancy});
        let original = "Synthetic immutable original not saved in draft";
        f.conn.execute("UPDATE tasks SET description=?1,native_source_json=?2 WHERE id=?3", params![original, native.to_string(), f.task.to_string()]).unwrap();
        f.conn.execute("INSERT INTO native_task_prompts(project_id,task_id,endpoint,workspace_durable_id,session_id,prompt_id) VALUES(?1,?2,'source',?3,'original-session','p1')",
            params![f.project.to_string(), f.task.to_string(), durable.to_string()]).unwrap();
        let mint = async |uid| issue_with_draft(&f.path, f.project, f.task, &owner, true, uid).await.unwrap();
        let read = async |grant: &str| draft::open(&f.path, f.project, f.task, &owner, grant).await;
        let save = |grant: &str, change| draft::save(&f.path, &f.executor, f.project, f.task,
            DraftSaveRequest { owner: owner.clone(), grant: grant.into(), change });
        let grant = mint(Some(1000)).await;
        assert!(read(&grant).await.unwrap().draft.is_none());
        assert!(matches!(read(&mint(None).await).await, Err(DraftError::Denied)));
        let started = save(&grant, DraftChange::Start).await.unwrap();
        assert!(started.categories.iter().all(|c| c.parent_id.is_none()));
        let id = started.entries[0].id;
        assert_eq!(started.entries[0].markdown, None);
        assert_eq!(started.source.session_id, "original-session");
        assert!(matches!(save(&grant, DraftChange::Start).await, Err(DraftError::Conflict)));
        assert!(read(&mint(Some(2000)).await).await.unwrap().draft.is_none());
        let custom = Uuid::new_v4();
        let branch = Uuid::new_v4();
        let leaf = Uuid::new_v4();
        let presentation = |name: &str| DraftPresentation { name: name.into(), symbol: "❖".into(), color: "#ea88bc".into() };
        let markdown = "## Heading\r\n\r\n**é**  \n\n| unparsed |\\|\n\t😀  \n";
        let edit = |rev, edits| DraftChange::Edit { draft_id: started.id, expected_revision: rev, edits };
        let saved = save(&grant, edit(1, vec![
            DraftEdit::EditCategory { id: "user".into(), presentation: presentation("Renamed source category") },
            DraftEdit::AddCategory { id: custom, presentation: presentation("Notes") },
            DraftEdit::AddSubcategory { id: branch, parent_id: custom.to_string(), presentation: presentation("Branch") },
            DraftEdit::AddSubcategory { id: leaf, parent_id: branch.to_string(), presentation: presentation("Leaf") },
            DraftEdit::MoveEntry { entry_id: id, category_id: leaf.to_string() },
            DraftEdit::SetMarkdown { entry_id: id, markdown: markdown.into() },
        ])).await.unwrap();
        assert_eq!(saved.entries[0].category_id, leaf.to_string());
        let remove = || DraftEdit::DeleteCategory { id: branch.to_string() };
        assert!(matches!(save(&grant, edit(1, vec![remove()])).await, Err(DraftError::Conflict)));
        assert!(matches!(save(&grant, edit(2, vec![remove(), DraftEdit::DeleteCategory { id: UNCATEGORIZED.into() }])).await, Err(DraftError::Invalid(_))));
        let unchanged = read(&grant).await.unwrap().draft.unwrap();
        assert_eq!(unchanged.categories, saved.categories);
        assert_eq!(unchanged.revision, 2);
        let promoted = save(&grant, edit(2, vec![remove()])).await.unwrap();
        let leaf_id = leaf.to_string();
        let leaf_category = |doc: &draft::ContextDraft| doc.categories.iter().position(|c| c.id == leaf_id).unwrap();
        assert_eq!(promoted.categories[leaf_category(&promoted)].parent_id, Some(custom.to_string()));
        assert_eq!(promoted.entries[0].category_id, leaf.to_string());
        save(&grant, edit(3, vec![DraftEdit::DeleteCategory { id: custom.to_string() }])).await.unwrap();
        let rooted = read(&grant).await.unwrap().draft.unwrap();
        assert_eq!(rooted.categories[leaf_category(&rooted)].parent_id, None);
        assert_eq!(rooted.entries[0].category_id, leaf.to_string());
        save(&grant, edit(4, vec![
            DraftEdit::DeleteCategory { id: leaf.to_string() },
            DraftEdit::DeleteCategory { id: "user".into() },
        ])).await.unwrap();
        let reopened = read(&mint(Some(1000)).await).await.unwrap().draft.unwrap();
        assert_eq!(reopened.revision, 5);
        assert_eq!(reopened.entries.len(), 1);
        let entry = &reopened.entries[0];
        assert_eq!(entry.id, id);
        assert_eq!(entry.category_id, UNCATEGORIZED);
        assert_eq!(entry.source_category_id, "user");
        assert_eq!(entry.markdown.as_deref().map(str::as_bytes), Some(markdown.as_bytes()));
        let persisted: String = f.conn.query_row("SELECT document FROM context_inspector_drafts", [], |r| r.get(0)).unwrap();
        assert!(!persisted.contains(original) && !persisted.contains(&grant));
        assert_eq!(f.read(&owner, &grant).await.unwrap().entries[0].raw.as_deref(), Some(original));
        let expired = mint(Some(1000)).await;
        REGISTRY.lock().unwrap().grants.get_mut(&digest(&expired).unwrap()).unwrap().expires = Instant::now();
        assert!(matches!(read(&expired).await, Err(DraftError::Denied)));
        revoke_grant(&grant).unwrap();
        assert!(matches!(save(&grant, edit(5, vec![remove()])).await, Err(DraftError::Denied)));
        let before_switch = mint(Some(1000)).await;
        f.conn.execute("UPDATE native_task_prompts SET session_id='new-session' WHERE task_id=?1", [f.task.to_string()]).unwrap();
        f.conn.execute("UPDATE tasks SET native_source_json=json_set(native_source_json,'$.session_id','new-session') WHERE id=?1", [f.task.to_string()]).unwrap();
        assert!(matches!(read(&before_switch).await, Err(DraftError::Denied)));
        assert!(matches!(read(&mint(Some(1000)).await).await, Err(DraftError::Conflict)));
        f.conn.execute("DELETE FROM tasks WHERE id=?1", [f.task.to_string()]).unwrap();
        let remaining: i64 = f.conn.query_row("SELECT count(*) FROM context_inspector_drafts", [], |r| r.get(0)).unwrap();
        assert_eq!(remaining, 0);
    }
}
