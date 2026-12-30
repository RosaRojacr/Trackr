//! Native authority comes from the installation, never from a request or a stored binding.
//! The launcher witnesses each peer before backend activation. A replacement peer cannot
//! inherit that authority, even with the same executable or socket name.
use std::{borrow::Cow, env, fs, io, os::unix::fs::MetadataExt, path::{Path, PathBuf}, sync::{Arc, LazyLock, OnceLock}};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const ENV: &str = "TRACKR_NATIVE_SOURCES_V1";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceDescriptor {
    pub(crate) endpoint: String,
    pub(crate) herdr: PathBuf,
    pub(crate) sha256: String,
    pub(crate) incarnation: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceProfile {
    pub(crate) version: u8,
    pub(crate) legacy: SourceDescriptor,
    pub(crate) private_editor: SourceDescriptor,
}

impl SourceProfile {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.version != 1 || self.legacy.endpoint == self.private_editor.endpoint
            || self.legacy.incarnation == self.private_editor.incarnation {
            return Err("source_coexistence requires version 1 and two distinct native endpoints and process incarnations".into());
        }
        for d in [&self.legacy, &self.private_editor] { d.validate()?; }
        Ok(())
    }
}

pub(crate) fn valid_pin(pin: &str) -> bool {
    pin.len() == 64 && pin.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl SourceDescriptor {
    fn validate(&self) -> Result<(), String> {
        for path in [Path::new(&self.endpoint), self.herdr.as_path()] {
            // Syntax only: an unavailable peer in a pair must not invalidate
            // observations already authorized on the other peer.
            if !path.is_absolute() || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
                || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                return Err("source paths must be absolute and normalized".into());
            }
        }
        let mut parts = self.incarnation.split(':');
        let valid_boot = parts.next().and_then(|s| uuid::Uuid::parse_str(s).ok()).is_some_and(|u| !u.is_nil());
        if !valid_boot || parts.next().and_then(|s| s.parse::<u32>().ok()).is_none_or(|n| n == 0)
            || parts.next().and_then(|s| s.parse::<u64>().ok()).is_none_or(|n| n == 0) || parts.next().is_some() {
            return Err("missing or invalid native process incarnation".into());
        }
        if !valid_pin(&self.sha256) {
            return Err("each native source requires its lowercase SHA-256".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role { Legacy, PrivateEditor }

// An executing Linux ELF is immutable while executing. Include change time and size
// to invalidate the cached digest on replacement or permission changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp { device: u64, inode: u64, change_seconds: i64, change_nanos: i64, size: u64 }
impl From<&fs::Metadata> for FileStamp {
    fn from(m: &fs::Metadata) -> Self {
        Self { device: m.dev(), inode: m.ino(), change_seconds: m.ctime(), change_nanos: m.ctime_nsec(), size: m.len() }
    }
}

#[derive(Debug)]
pub(crate) struct Registry { profile: SourceProfile, legacy: OnceLock<FileStamp>, private_editor: OnceLock<FileStamp> }
impl Registry {
    fn new(profile: SourceProfile) -> Self {
        Self { profile, legacy: OnceLock::new(), private_editor: OnceLock::new() }
    }
    pub(crate) fn descriptor(&self, role: Role) -> &SourceDescriptor {
        match role { Role::Legacy => &self.profile.legacy, Role::PrivateEditor => &self.profile.private_editor }
    }

    /// Linux abstract socket. Both receiver incarnations are part of the name so
    /// a viewer of an earlier generation cannot admit work on a replacement.
    pub(crate) fn viewer_address(&self) -> String {
        let p = &self.profile;
        let mut hash = Sha256::new();
        for field in [&p.legacy.endpoint, &p.private_editor.endpoint, &p.legacy.incarnation] {
            hash.update(field.as_bytes());
            hash.update([0]);
        }
        hash.update(p.private_editor.incarnation.as_bytes());
        format!("\0trackr.normal-viewer.{:x}", hash.finalize())
    }
    pub(crate) fn role(&self, endpoint: &str) -> Option<Role> {
        [Role::Legacy, Role::PrivateEditor].into_iter().find(|r| self.descriptor(*r).endpoint == endpoint)
    }
    pub(crate) fn verify(&self, role: Role, pid: u32, uid: u32, incarnation: &str) -> io::Result<()> {
        let cache = match role { Role::Legacy => &self.legacy, Role::PrivateEditor => &self.private_editor };
        verify_descriptor(self.descriptor(role), cache, pid, uid, incarnation)
    }
}

fn verify_descriptor(descriptor: &SourceDescriptor, cache: &OnceLock<FileStamp>, pid: u32, uid: u32, incarnation: &str) -> io::Result<()> {
    let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "native source peer does not match installation authority");
    if uid != unsafe { libc::geteuid() } || descriptor.incarnation != incarnation { return Err(denied()); }
    let mut exe = fs::File::open(format!("/proc/{pid}/exe"))?;
    let stamp = FileStamp::from(&exe.metadata()?);
    if stamp != FileStamp::from(&fs::metadata(&descriptor.herdr)?) { return Err(denied()); }
    if let Some(verified) = cache.get() {
        return if *verified == stamp { Ok(()) } else { Err(denied()) };
    }
    let mut digest = Sha256::new();
    io::copy(&mut exe, &mut digest)?;
    if format!("{:x}", digest.finalize()) != descriptor.sha256 || FileStamp::from(&exe.metadata()?) != stamp { return Err(denied()); }
    if *cache.get_or_init(|| stamp) != stamp { return Err(denied()); }
    Ok(())
}

/// The single receiver witnessed by an explicit native_launch configuration.
/// Its object shape is disjoint from the historical pair; old backends reject it.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NormalSource {
    pub(crate) normal: SourceDescriptor,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::launcher::present")]
    pub(crate) installation: Option<InstalledClient>,
    #[serde(skip)]
    stamp: OnceLock<FileStamp>,
}
impl NormalSource {
    pub(crate) fn new(normal: SourceDescriptor) -> Self { Self { normal, installation: None, stamp: OnceLock::new() } }
    pub(crate) fn verify(&self, pid: u32, uid: u32, incarnation: &str) -> io::Result<()> {
        if let Some(installation) = &self.installation { installation.verify_omp()?; }
        verify_descriptor(&self.normal, &self.stamp, pid, uid, incarnation)
    }
}

/// Separate wire shape: an older unnamed-only backend must reject this witness.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstalledClient {
    version: u8,
    pub(crate) session: String,
    pub(crate) omp: PathBuf,
    pub(crate) omp_sha256: String,
    #[serde(skip)]
    stamp: OnceLock<FileStamp>,
}

impl InstalledClient {
    pub(crate) fn new(session: &str, omp: &Path, pin: &str) -> Self {
        Self { version: 1, session: session.into(), omp: omp.into(), omp_sha256: pin.into(), stamp: OnceLock::new() }
    }

    fn validate(&self, source: &SourceDescriptor) -> Result<(), String> {
        if self.version != 1 || !crate::launcher::installation_session(&self.session)
            || !valid_pin(&self.omp_sha256) || self.omp_sha256 == source.sha256
            || !self.omp.is_absolute() || self.omp.file_name().is_none_or(|n| n != "omp")
            || self.omp.components().collect::<PathBuf>().as_os_str() != self.omp.as_os_str()
            || self.omp.components().any(|c| matches!(c, std::path::Component::ParentDir))
            || !Path::new(&source.endpoint).ends_with(Path::new("sessions").join(&self.session).join("herdr.sock")) {
            return Err("Invalid named installation client witness".into());
        }
        Ok(())
    }

    fn verify_omp(&self) -> io::Result<()> {
        let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "Pinned installation OMP changed");
        let meta = fs::symlink_metadata(&self.omp)?;
        if !meta.is_file() || meta.mode() & 0o111 == 0 { return Err(denied()); }
        let stamp = FileStamp::from(&meta);
        if let Some(initial) = self.stamp.get() {
            return if *initial == stamp { Ok(()) } else { Err(denied()) };
        }
        let mut file = fs::File::open(&self.omp)?;
        let mut digest = Sha256::new();
        io::copy(&mut file, &mut digest)?;
        if format!("{:x}", digest.finalize()) != self.omp_sha256 || FileStamp::from(&file.metadata()?) != stamp
            || *self.stamp.get_or_init(|| stamp) != stamp { return Err(denied()); }
        Ok(())
    }
}

/// Physically absent configuration is the existing single-source contract. A present
/// but invalid configuration is a permanent refusal, not a route back to CLI discovery.
#[derive(Clone, Debug)]
pub(crate) enum Authority { Single, Normal(Arc<NormalSource>), Pair(Arc<Registry>), Invalid(Arc<str>) }
impl Authority {
    pub(crate) fn installation() -> Self {
        static INSTALLATION: LazyLock<Authority> = LazyLock::new(|| Authority::load());
        INSTALLATION.clone()
    }
    fn load() -> Self {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Installed { Normal(NormalSource), Pair(SourceProfile) }
        match env::var(ENV) {
            Err(env::VarError::NotPresent) => Self::Single,
            Err(_) => Self::Invalid("native source configuration must be UTF-8".into()),
            Ok(raw) => match serde_json::from_str::<Installed>(&raw).map_err(|e| e.to_string()).and_then(|profile| match profile {
                Installed::Pair(p) => { p.validate()?; Ok(Self::Pair(Arc::new(Registry::new(p)))) }
                Installed::Normal(n) => {
                    n.normal.validate()?;
                    if let Some(i) = &n.installation { i.validate(&n.normal)?; }
                    Ok(Self::Normal(Arc::new(n)))
                }
            }) {
                Ok(authority) => authority,
                Err(e) => Self::Invalid(e.into()),
            },
        }
    }
    #[cfg(test)]
    pub(crate) fn test_pair(legacy: &str, private: &str) -> Self {
        let exe = env::current_exe().unwrap();
        static DIGEST: LazyLock<String> = LazyLock::new(|| {
            let mut hash = Sha256::new();
            io::copy(&mut fs::File::open(env::current_exe().unwrap()).unwrap(), &mut hash).unwrap();
            format!("{:x}", hash.finalize())
        });
        let source = |endpoint: &str| SourceDescriptor { endpoint:endpoint.into(), herdr:exe.clone(), sha256:DIGEST.clone(),
            incarnation:crate::process::ProcessIdentity::read(std::process::id()).unwrap().incarnation().unwrap() };
        Self::Pair(Arc::new(Registry::new(SourceProfile {version:1, legacy:source(legacy), private_editor:source(private)})))
    }
}

/// Synchronous admission paths run under SQLite transactions. Never block on the
/// listener backlog and never send a native request to test a stale binding.
pub(crate) fn verify_ready_endpoint(endpoint: &str, incarnation: &str) -> io::Result<()> {
    let registry = match Authority::installation() {
        Authority::Single => return Ok(()),
        Authority::Normal(source) => return verify_normal_listener(&source, endpoint, incarnation),
        Authority::Invalid(e) => return Err(io::Error::new(io::ErrorKind::InvalidInput, e.to_string())),
        Authority::Pair(registry) => registry,
    };
    verify_listener(&registry, endpoint, incarnation)
}

fn verify_normal_listener(source: &NormalSource, endpoint: &str, incarnation: &str) -> io::Result<()> {
    if source.normal.endpoint != endpoint || source.normal.incarnation != incarnation {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Not the configured normal receiver"));
    }
    let (pid, uid, current) = listener_identity(endpoint)?;
    source.verify(pid, uid, &current)
}

fn verify_listener(registry: &Registry, endpoint: &str, incarnation: &str) -> io::Result<()> {
    let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "Unverified workspace source");
    let role = registry.role(endpoint).ok_or_else(denied)?;
    if registry.descriptor(role).incarnation != incarnation {
        return Err(denied());
    }
    let (pid, uid, current) = listener_identity(endpoint)?;
    registry.verify(role, pid, uid, &current)
}

fn listener_identity(endpoint: &str) -> io::Result<(u32, u32, String)> {
    use std::os::fd::AsRawFd;
    let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "Unverified workspace source");
    if fs::canonicalize(endpoint)?.as_os_str() != std::ffi::OsStr::new(endpoint) {
        return Err(denied());
    }
    let peer = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    peer.set_nonblocking(true)?;
    peer.connect(&socket2::SockAddr::unix(endpoint)?)?;
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED writes into the supplied buffer; only read a complete result.
    if unsafe { libc::getsockopt(peer.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, cred.as_mut_ptr().cast(), &mut size) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if size as usize != std::mem::size_of::<libc::ucred>() { return Err(denied()); }
    let cred = unsafe { cred.assume_init() };
    let pid: u32 = cred.pid.try_into().map_err(|_| denied())?;
    let current = crate::process::ProcessIdentity::read(pid).and_then(|p| p.incarnation()).ok_or_else(denied)?;
    Ok((pid, cred.uid, current))
}

fn endpoint_roles_digest(legacy: &str, private: &str) -> Sha256 {
    let mut digest = Sha256::new();
    digest.update(b"trackr-native-endpoint-roles/1\0");
    digest.update(legacy.as_bytes());
    digest.update([0]);
    digest.update(private.as_bytes());
    digest
}

fn installation_digest(session: &str, endpoint: &str) -> Sha256 {
    let mut digest = Sha256::new();
    digest.update(b"trackr-installation-native-endpoint/1\0");
    digest.update(session.as_bytes());
    digest.update([0]);
    digest.update(endpoint.as_bytes());
    digest
}

// Only the three record types already present in a completed, authenticated
// pre-enrollment snapshot are eligible. No historical row is migrated into
// a current runtime, task grant, workspace binding, or private-source role.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoricalRow { Provenance, Session, Prompt }

fn canonical_uuid(s: &str) -> Option<uuid::Uuid> {
    let id = uuid::Uuid::parse_str(s).ok()?;
    (id.hyphenated().encode_lower(&mut uuid::Uuid::encode_buffer()) == s).then_some(id)
}

fn positive_ticks(s: &str) -> bool {
    !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u64>().is_ok_and(|n| n > 0)
}

pub(crate) fn old_birth<'a>(value: &'a str, current_boot: &str) -> Option<&'a str> {
    let (boot, process) = value.split_once(':')?;
    let (pid, start) = process.split_once(':')?;
    (boot != current_boot && !canonical_uuid(boot)?.is_nil()
        && !pid.starts_with('0') && pid.bytes().all(|b| b.is_ascii_digit()) && pid.parse::<i32>().ok()? > 0
        && positive_ticks(start))
        .then_some(boot)
}

fn historical_binding(
    db: &rusqlite::Connection, project: &str, legacy: &SourceDescriptor,
) -> anyhow::Result<crate::types::WorkspaceBinding> {
    let mut query = db.prepare_cached("SELECT b.binding FROM project_workspace_bindings b JOIN projects p ON p.id=b.project_id
        WHERE b.project_id=?1 AND b.endpoint=?2 AND b.incarnation=?3
        AND b.workspace_id=b.binding->>'$.workspace_id' AND b.endpoint=b.binding->>'$.endpoint'
        AND b.incarnation=b.binding->>'$.server_incarnation'")?;
    let mut rows = query.query(rusqlite::params![project, legacy.endpoint, legacy.incarnation])?;
    let row = rows.next()?.ok_or_else(|| anyhow::anyhow!("Missing exact legacy binding for historical project"))?;
    let b: crate::types::WorkspaceBinding = serde_json::from_slice(row.get_ref(0)?.as_bytes()?)?;
    anyhow::ensure!(b.status == crate::types::WorkspaceBindingStatus::Ready && b.durable_id.is_some_and(|id| !id.is_nil())
        && b.cwd.as_deref().is_some_and(|s| Path::new(s).is_absolute() && !s.contains('\0'))
        && b.workspace_id.as_deref().is_some_and(|s| !s.is_empty() && !s.contains('\0'))
        && b.error.is_none() && b.candidates.is_empty() && b.operation.as_ref().is_none_or(|op| op.state == "completed"),
        "Historical project does not have an unambiguous ready legacy binding");
    Ok(b)
}

#[derive(Deserialize)]
struct ArchivedIdentity<'a> {
    project: &'a str, id: &'a str, incarnation: &'a str, boot: &'a str,
    #[serde(borrow)]
    slot: Cow<'a, str>,
    #[serde(borrow)]
    endpoint: Cow<'a, str>,
    workspace_durable_id: uuid::Uuid, occupancy_id: Option<uuid::Uuid>,
}

#[derive(Deserialize)]
struct ArchivedProcess<'a> { pid: i32, start: &'a str }

#[derive(Deserialize)]
struct ArchivedRuntime<'a> {
    #[serde(borrow)]
    identity: ArchivedIdentity<'a>, phase: &'a str, workspace: &'a str,
    pane: &'a str, tab: &'a str, session: &'a str,
    #[serde(borrow)]
    cwd: Cow<'a, str>,
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    model: Cow<'a, str>,
    #[serde(borrow)]
    directory: Cow<'a, str>,
    #[serde(borrow)]
    extension: Cow<'a, str>,
    #[serde(borrow)]
    session_file: Cow<'a, str>,
    #[serde(borrow)]
    root: ArchivedProcess<'a>,
    #[serde(borrow)]
    shell: ArchivedProcess<'a>,
}

// Only independent named roots and shared model seats are qualified here.
// Never infer the privileges of a task-local or recovery seat from a prefix.
enum ArchivedSlot<'a> { Named(&'a str), Shared(Option<ArchivedModel<'a>>) }

#[derive(Deserialize)]
struct ArchivedModel<'a>(#[serde(borrow)] Cow<'a, str>);

fn archived_slot(slot: &str) -> anyhow::Result<ArchivedSlot<'_>> {
    if let Some(owner) = slot.strip_prefix("agent:") {
        anyhow::ensure!(canonical_uuid(owner).is_some_and(|id| !id.is_nil()), "Invalid historical owner slot");
        return Ok(ArchivedSlot::Named(owner));
    }
    let (model, local): (Option<ArchivedModel<'_>>, Option<uuid::Uuid>) = serde_json::from_str(slot)?;
    anyhow::ensure!(local.is_none() && crate::types::Task::slot_key(None, model.as_ref().map(|m| m.0.as_ref()), None) == slot,
        "Unsupported historical legacy model seat");
    Ok(ArchivedSlot::Shared(model))
}

fn verify_archived_runtime(
    db: &rusqlite::Connection, kind: HistoricalRow, row: &rusqlite::Row<'_>, project: &str,
    binding: &crate::types::WorkspaceBinding, legacy: &SourceDescriptor, current_boot: &str,
) -> anyhow::Result<()> {
    let e: ArchivedRuntime = serde_json::from_slice(row.get_ref("evidence")?.as_bytes()?)?;
    let i = &e.identity;
    let session = kind == HistoricalRow::Session;
    let directory = Path::new(e.directory.as_ref());
    let extension = Path::new(e.extension.as_ref());
    let file = Path::new(e.session_file.as_ref());
    anyhow::ensure!(i.project == project && i.endpoint == legacy.endpoint && old_birth(i.incarnation, current_boot) == Some(i.boot)
        && Some(i.workspace_durable_id) == binding.durable_id && Some(e.workspace) == binding.workspace_id.as_deref()
        && Some(e.cwd.as_ref()) == binding.cwd.as_deref()
        && canonical_uuid(i.id).is_some_and(|id| !id.is_nil()) && i.occupancy_id.is_none_or(|id| !id.is_nil())
        && canonical_uuid(e.session).is_some_and(|id| !id.is_nil())
        && [e.name.as_ref(),e.model.as_ref(),e.pane,e.tab].into_iter().all(|s| !s.is_empty() && !s.contains('\0'))
        && directory.is_absolute() && extension.parent() == Some(directory)
        && extension.file_name().is_some_and(|s| s == "bridge.ts")
        && file.is_absolute() && !file.starts_with(directory)
        && e.shell.pid > 0 && e.root.pid > 0 && e.shell.pid != e.root.pid
        && positive_ticks(e.root.start) && positive_ticks(e.shell.start),
        "Historical legacy runtime identity, process evidence or workspace differs");
    if session {
        anyhow::ensure!(row.get_ref("slot_key")?.as_str()? == i.slot.as_ref() && e.phase == "running",
            "Unsupported historical legacy conversation seat");
    } else {
        let task = row.get_ref("task_id")?.as_str()?;
        anyhow::ensure!(row.get_ref("runtime_id")?.as_str()? == i.id && e.phase == "cleaned"
            && db.prepare_cached("SELECT EXISTS(SELECT 1 FROM project_session_provenance WHERE project_id=?1
                AND task_id=?2 AND slot_key=?3 AND endpoint=?4 AND incarnation=?5 AND workspace_id=?6 AND active=0)")?
                .query_row(rusqlite::params![project,task,i.slot.as_ref(),i.endpoint.as_ref(),i.incarnation,e.workspace], |r| r.get::<_,bool>(0))?,
            "Historical prompt lacks its exact released task/seat provenance");
    }
    let conflicts = db.prepare_cached("SELECT EXISTS(SELECT 1 FROM project_managed_runtimes r WHERE
        r.runtime_id=?1 OR (r.project_id=?2 AND (r.slot_key=?3 OR instr(r.slot_key,?3||':task:')=1))
        OR r.evidence->>'$.identity.id'=?1 OR r.evidence->>'$.identity.occupancy_id'=?4
        OR r.evidence->>'$.directory'=?5 OR r.evidence->>'$.session_file'=?6 OR r.evidence->>'$.session'=?7)
        OR EXISTS(SELECT 1 FROM project_managed_sessions s WHERE
            (s.evidence->>'$.identity.incarnation' IS NOT ?8 OR s.evidence->>'$.identity.endpoint' IS NOT ?9
                OR s.project_id IS NOT ?2 OR s.slot_key IS NOT ?3)
            AND (s.evidence->>'$.identity.id'=?1 OR s.evidence->>'$.identity.occupancy_id'=?4
                OR s.evidence->>'$.directory'=?5 OR s.evidence->>'$.session_file'=?6 OR s.evidence->>'$.session'=?7))
        OR EXISTS(SELECT 1 FROM pending_native_exits WHERE runtime_id=?1 OR
            (project_id=?2 AND (slot_key=?3 OR instr(slot_key,?3||':task:')=1)))
        OR EXISTS(SELECT 1 FROM project_session_provenance WHERE active!=0 AND
            ((project_id=?2 AND (slot_key=?3 OR instr(slot_key,?3||':task:')=1)) OR session_id=?7))
        OR EXISTS(SELECT 1 FROM question_sessions WHERE active!=0 AND (session_id=?7 OR snapshot->>'$.session_file'=?6))
        OR EXISTS(SELECT 1 FROM question_bindings WHERE session_id=?7)
        OR EXISTS(SELECT 1 FROM todo_sources s WHERE (s.snapshot->>'$.snapshot.sessionId'=?7 OR s.snapshot->>'$.snapshot.sessionFile'=?6)
            AND ((s.active!=0 AND s.closed=0) OR EXISTS(SELECT 1 FROM todo_bindings b WHERE b.source_id=s.id AND b.active!=0)))
        OR EXISTS(SELECT 1 FROM connection_task_attempts a JOIN tasks t ON a.task_id=t.id
            WHERE t.execution_state='running' AND a.worker_dispatch->>'$.runtime.identity.id'=?1)
        OR EXISTS(SELECT 1 FROM worker_runtime_cleanup WHERE runtime_id=?1)")?
        .query_row(rusqlite::params![i.id,project,i.slot.as_ref(),i.occupancy_id.map(|id| id.to_string()),
            e.directory.as_ref(),e.session_file.as_ref(),e.session,i.incarnation,i.endpoint.as_ref()], |r| r.get::<_,bool>(0))?;
    anyhow::ensure!(!conflicts, "Historical legacy seat collides with live custody");

    // Executor::claim_runtime can use a retained named root as permission to
    // reconnect. Do not classify an extant roster owner's seat as inert, even
    // when paused. A shared model seat can resume its journal only on a new
    // dispatch: rule out queued/running work before admitting a retained seat.
    match archived_slot(&i.slot)? {
        ArchivedSlot::Named(owner) => anyhow::ensure!(
            db.prepare_cached("SELECT EXISTS(SELECT 1 FROM managed_agents WHERE project_id=?1 AND id=?2
                AND deleted=1 AND paused=1 AND provision_pending=0)")?.query_row([project,owner], |r| r.get::<_,bool>(0))?,
            "Historical named legacy seat does not belong to a retired owner"),
        ArchivedSlot::Shared(model) if session => {
            let dispatch: bool = db.prepare_cached("SELECT EXISTS(SELECT 1 FROM tasks WHERE project_id=?1 AND agent_id IS NULL
                AND native_source_json IS NULL AND (model IS NULL OR model IS ?2) AND
                (execution_state='running' OR (status!='done' AND execution_state!='failed')))")?
                .query_row(rusqlite::params![project,model.as_ref().map(|m| m.0.as_ref())], |r| r.get(0))?;
            anyhow::ensure!(!dispatch, "Historical shared legacy conversation still has dispatchable work");
        }
        ArchivedSlot::Shared(_) => (),
    }
    Ok(())
}

fn verify_legacy_history(
    db: &rusqlite::Connection, original: &rusqlite::Connection, legacy: &SourceDescriptor,
) -> anyhow::Result<()> {
    use HistoricalRow::*;
    legacy.validate().map_err(anyhow::Error::msg)?;
    let (current_boot, _) = legacy.incarnation.split_once(':').expect("validated descriptor");
    anyhow::ensure!(original.is_readonly(rusqlite::DatabaseName::Main)?
        && original.pragma_query_value(None,"user_version",|r|r.get::<_,i32>(0))? == 2
        && !original.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='native_source_policy')",[],|r|r.get::<_,bool>(0))?,
        "Legacy history requires the original pre-enrollment database");
    let mut bindings = std::collections::HashMap::new();
    for (kind,table,endpoint,birth,key) in [
        (Provenance,"project_session_provenance","endpoint","incarnation","task_id=?2"),
        (Session,"project_managed_sessions","evidence->>'$.identity.endpoint'","evidence->>'$.identity.incarnation'","slot_key=?2"),
        (Prompt,"project_managed_prompt_sources","evidence->>'$.identity.endpoint'","evidence->>'$.identity.incarnation'","task_id=?2 AND runtime_id=?3"),
    ] {
        let mut query = db.prepare(&format!("SELECT * FROM {table} WHERE {endpoint} IS ?1 AND {birth} IS NOT ?2"))?;
        let mut source = original.prepare(&format!("SELECT * FROM {table} WHERE project_id=?1 AND {key}"))?;
        let columns = query.column_count();
        anyhow::ensure!(columns == source.column_count() && (0..columns).all(|n| query.column_name(n) == source.column_name(n)),
            "Legacy history schema differs from enrollment");
        let mut rows = query.query([&legacy.endpoint,&legacy.incarnation])?;
        while let Some(row) = rows.next()? {
            let project = row.get_ref("project_id")?.as_str()?;
            let key = row.get_ref(if kind == Session { "slot_key" } else { "task_id" })?.as_str()?;
            let mut saved = if kind == Prompt {
                source.query([project,key,row.get_ref("runtime_id")?.as_str()?])?
            } else { source.query([project,key])? };
            let before = saved.next()?.ok_or_else(|| anyhow::anyhow!("Historical legacy row absent at enrollment"))?;
            for n in 0..columns {
                anyhow::ensure!(row.get_ref(n)? == before.get_ref(n)?, "Historical legacy row changed since enrollment");
            }
            let binding = if let Some(b) = bindings.get(project) { b } else {
                anyhow::ensure!(canonical_uuid(project).is_some(), "Invalid historical project identity");
                let b = historical_binding(db,project,legacy)?;
                let prior = historical_binding(original,project,legacy)?;
                anyhow::ensure!(b.workspace_id == prior.workspace_id && b.durable_id == prior.durable_id
                    && b.cwd == prior.cwd && b.revision >= prior.revision, "Historical workspace differs from enrollment");
                bindings.entry(project.to_owned()).or_insert(b)
            };
            if kind == Provenance {
                let birth = row.get_ref("incarnation")?.as_str()?;
                let revision: u64 = row.get("binding_revision")?;
                let slot = row.get_ref("slot_key")?.as_str()?;
                archived_slot(slot)?;
                let session: Option<&str> = row.get_ref("session_id")?.as_str_or_null()?;
                let instance: Option<&str> = row.get_ref("instance_id")?.as_str_or_null()?;
                anyhow::ensure!(row.get::<_,i64>("active")? == 0 && revision > 0 && revision < binding.revision
                    && old_birth(birth,current_boot).is_some() && Some(row.get_ref("workspace_id")?.as_str()?) == binding.workspace_id.as_deref()
                    && canonical_uuid(key).is_some_and(|id| !id.is_nil())
                    && session.is_some() == instance.is_some() && [session,instance].into_iter().flatten()
                        .all(|s| canonical_uuid(s).is_some_and(|id| !id.is_nil())),
                    "Historical legacy provenance is active, malformed, or outside its workspace");
                let grant: bool = db.prepare_cached("SELECT EXISTS(SELECT 1 FROM question_bindings
                    WHERE task_id=?1 OR instance_id=?2 OR session_id=?3)
                    OR EXISTS(SELECT 1 FROM question_sessions WHERE active!=0 AND (instance_id=?2 OR session_id=?3))
                    OR EXISTS(SELECT 1 FROM todo_sources s WHERE
                        (s.snapshot->>'$.question_instance_id'=?2 OR s.snapshot->>'$.snapshot.sessionId'=?3)
                        AND ((s.active!=0 AND s.closed=0) OR EXISTS(SELECT 1 FROM todo_bindings b WHERE b.source_id=s.id AND b.active!=0)))
                    OR EXISTS(SELECT 1 FROM project_session_provenance WHERE active!=0 AND
                        (task_id=?1 OR instance_id=?2 OR session_id=?3 OR (project_id=?4 AND slot_key=?5)))
                    OR EXISTS(SELECT 1 FROM project_managed_runtimes WHERE project_id=?4 AND slot_key=?5)
                    OR EXISTS(SELECT 1 FROM pending_native_exits WHERE project_id=?4 AND slot_key=?5)
                    OR EXISTS(SELECT 1 FROM tasks WHERE id=?1 AND (execution_state='running' OR project_id IS NOT ?4))")?
                    .query_row(rusqlite::params![key,instance,session,project,slot], |r| r.get(0))?;
                anyhow::ensure!(!grant, "Historical legacy provenance overlaps a live grant");
            } else { verify_archived_runtime(db,kind,row,project,binding,legacy,current_boot)?; }
        }
    }
    let (pid, uid, current) = listener_identity(&legacy.endpoint)?;
    verify_descriptor(legacy, &OnceLock::new(), pid, uid, &current)?;
    Ok(())
}

/// A missing private birth means permission to start a *new* receiver is requested.
/// Never infer that permission from an empty session directory alone. In particular,
/// old native task memberships and detached owner journals can outlive their binding.
fn runtime_history(
    db: &rusqlite::Connection, legacy: Option<(&SourceDescriptor, Option<&rusqlite::Connection>)>,
    private: &str, private_birth: Option<&str>,
) -> Result<(), crate::store::StoreError> {
    use crate::store::StoreError::ProjectConflict;
    let legacy_endpoint = legacy.map(|(d,_)| d.endpoint.as_str());
    let legacy_birth = legacy.map(|(d,_)| d.incarnation.as_str());
    let has_history = matches!(legacy, Some((_,Some(_))));
    // Only the offline named-installation reattestation writes these receipts.
    // They admit inert history, never a binding, live owner or vacant receiver.
    let cold_history: Option<String> = if legacy.is_none() && private_birth.is_some()
        && db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema
            WHERE type='table' AND name='native_installation_cold_sources')", [], |row| row.get::<_, bool>(0))?
    {
        Some(db.query_row("SELECT json_group_array(incarnation) FROM native_installation_cold_sources
            WHERE endpoint=?1", [private], |row| row.get(0))?)
    } else {
        None
    };
    let mismatch: bool = db.query_row(
        "WITH witnesses(endpoint,birth,historical) AS (
            SELECT endpoint,incarnation,0 FROM project_workspace_bindings WHERE endpoint IS NOT NULL
            UNION ALL SELECT NULL,NULL,0 FROM project_workspace_bindings WHERE binding->>'$.status'='ready'
                AND (endpoint IS NULL OR incarnation IS NULL OR workspace_id IS NULL
                    OR binding->>'$.endpoint' IS NOT endpoint OR binding->>'$.server_incarnation' IS NOT incarnation
                    OR binding->>'$.workspace_id' IS NOT workspace_id)
            UNION ALL SELECT endpoint,incarnation,active=0 FROM project_session_provenance
            UNION ALL SELECT evidence->>'$.identity.endpoint',evidence->>'$.identity.incarnation',0 FROM project_managed_runtimes
            UNION ALL SELECT evidence->>'$.identity.endpoint',evidence->>'$.identity.incarnation',1 FROM project_managed_sessions
            UNION ALL SELECT evidence->>'$.identity.endpoint',evidence->>'$.identity.incarnation',1 FROM project_managed_prompt_sources
        ) SELECT EXISTS(SELECT 1 FROM witnesses WHERE NOT (
            (?1 IS NOT NULL AND endpoint IS ?1 AND (birth IS ?2 OR (?5 AND historical)))
            OR (endpoint IS ?3 AND ?4 IS NOT NULL AND
                (birth IS ?4 OR (historical
                    AND EXISTS(SELECT 1 FROM json_each(?6) WHERE value IS birth))))))",
        rusqlite::params![legacy_endpoint, legacy_birth, private, private_birth, has_history, cold_history], |row| row.get(0),
    )?;
    if mismatch {
        return Err(ProjectConflict("Durable source or owner witness differs; refusing a replacement native receiver.".into()));
    }
    // Membership rows with no birth do not authorize reuse of a private endpoint.
    // They need the same project's still-bound durable workspace on this exact birth.
    // Archived board projections can outlive their original workspace. They
    // grant no native membership, but only an already-bound receiver birth may
    // retain them: they must still veto cold creation or receiver replacement.
    let orphan: bool = db.query_row(
        "WITH memberships(project_id,endpoint,durable) AS (
            SELECT project_id,endpoint,workspace_durable_id FROM native_task_sessions
            UNION ALL SELECT project_id,endpoint,workspace_durable_id FROM native_task_prompts
            UNION ALL SELECT project_id,endpoint,workspace_durable_id FROM native_agent_deletions
            UNION ALL SELECT project_id,endpoint,durable FROM owner_context_documents WHERE endpoint!=''
            UNION ALL SELECT project_id,native_source_json->>'$.endpoint',native_source_json->>'$.workspace_durable_id'
                FROM tasks WHERE native_source_json IS NOT NULL AND NOT (
                    ?2 IS NOT NULL AND native_source_json->>'$.endpoint' IS ?1
                    AND native_source_json->>'$.activity' IS 'archived'
                    AND EXISTS(SELECT 1 FROM project_workspace_bindings
                        WHERE endpoint=?1 AND incarnation=?2 AND binding->>'$.status'='ready'))
        ) SELECT EXISTS(SELECT 1 FROM memberships m WHERE (?3 IS NULL OR m.endpoint IS NOT ?3) AND
           (m.endpoint IS NOT ?1 OR ?2 IS NULL OR NOT EXISTS(SELECT 1 FROM project_workspace_bindings b
                WHERE b.project_id=m.project_id AND b.endpoint=m.endpoint AND b.incarnation=?2
                    AND b.binding->>'$.durable_id'=m.durable)))",
        rusqlite::params![private, private_birth, legacy_endpoint], |row| row.get(0),
    )?;
    if orphan {
        return Err(ProjectConflict("Retained private workspace membership has no matching private receiver binding.".into()));
    }
    if let Some((descriptor,Some(original))) = legacy {
        verify_legacy_history(db, original, descriptor).map_err(|e| ProjectConflict(format!(
            "Unverified historical legacy evidence; refusing native receiver transition: {e}")))?;
    }
    Ok(())
}

/// Launcher veto before starting a receiver. Only a new/unenrolled installation may
/// omit the policy, and never when asked to qualify a transition of an enrolled pair.
/// `enrollment_backup` must be the immutable snapshot authenticated by the
/// caller's completed managed enrollment, never a path nominated by this DB.
pub(crate) fn check_pair_transition(
    path: &Path, legacy: &SourceDescriptor, private: &str, private_birth: Option<&str>, require_enrolled: bool,
    enrollment_backup: Option<&rusqlite::Connection>,
) -> anyhow::Result<()> {
    anyhow::ensure!(enrollment_backup.is_none() || require_enrolled, "Historical evidence requires an enrolled pair");
    anyhow::ensure!(legacy.endpoint != private && private_birth != Some(&legacy.incarnation),
        "Legacy and private sources must be distinct");
    if !require_enrolled && !path.try_exists()? { return Ok(()); }
    let mut db = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = db.transaction()?;
    let version = crate::store::supported_schema_version(&tx)?;
    if !require_enrolled && (0..=2).contains(&version) {
        let marked: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='native_source_policy')", [], |r| r.get(0))?;
        anyhow::ensure!(!marked, "Inconsistent source policy version; refusing private receiver startup");
        return Ok(());
    }
    anyhow::ensure!(version == 3, "Runtime transition requires an enrolled pair");
    let saved: String = tx.query_row("SELECT endpoint_roles_sha256 FROM native_source_policy WHERE id=1", [], |r| r.get(0))?;
    anyhow::ensure!(saved == format!("{:x}", endpoint_roles_digest(&legacy.endpoint, private).finalize()),
        "Installation source roles differ from the paired database enrollment");
    runtime_history(&tx, Some((legacy, enrollment_backup)), private, private_birth)?;
    Ok(())
}

/// An existing DB can veto a new named receiver even after its socket directory
/// has disappeared. Called only under its writer and sidecar locks.
pub(crate) fn check_installation_birth(path: &Path, session: &str, endpoint: &str) -> anyhow::Result<()> {
    let mut db = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = db.transaction()?;
    check_installation_history(&tx, session, endpoint, None)?;
    Ok(())
}

pub(crate) fn check_installation_history(
    tx: &rusqlite::Connection, session: &str, endpoint: &str, birth: Option<&str>,
) -> Result<(), crate::store::StoreError> {
    use crate::store::StoreError::ProjectConflict;
    if crate::store::supported_schema_version(tx)? != 3 {
        return Err(ProjectConflict("Existing DB is not enrolled with this installation".into()));
    }
    let saved: String = tx.query_row("SELECT endpoint_roles_sha256 FROM native_source_policy WHERE id=1", [], |r| r.get(0))?;
    if saved != format!("{:x}", installation_digest(session, endpoint).finalize()) {
        return Err(ProjectConflict("Database belongs to a different native installation".into()));
    }
    runtime_history(tx, None, endpoint, birth)
}

/// A DB can veto a changed installation policy, never introduce a socket.
/// Schema 3 intentionally prevents older single-source backends from opening
/// an enrolled database and treating the other endpoint as missing.
pub(crate) fn database_policy(
    db: &rusqlite::Connection, version: i32, authority: &Authority, offline_check: bool,
    allow_enrollment: bool,
) -> Result<(), crate::store::StoreError> {
    use crate::store::StoreError::ProjectConflict;
    let marked: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='native_source_policy')",
        [], |r| r.get(0),
    )?;
    if marked != (version == 3) {
        return Err(ProjectConflict("Native source policy/schema inconsistency. No recovery or downgrade performed.".into()));
    }
    let saved: Option<String> = if marked {
        Some(db.query_row("SELECT endpoint_roles_sha256 FROM native_source_policy WHERE id=1", [], |r| r.get(0))?)
    } else { None };
    if offline_check { return Ok(()); } // integrity-only migration has no runtime authority
    let mut digest = Sha256::new();
    let primary = match authority {
        Authority::Single if !marked => return Ok(()),
        Authority::Single => return Err(ProjectConflict("This database requires its configured native source installation.".into())),
        Authority::Invalid(e) => return Err(ProjectConflict(e.to_string())),
        Authority::Normal(source) => {
            if let Some(i) = &source.installation {
                digest = installation_digest(&i.session, &source.normal.endpoint);
            } else {
                digest.update(b"trackr-normal-native-endpoint/1\0");
                digest.update(source.normal.endpoint.as_bytes());
            }
            &source.normal
        }
        Authority::Pair(registry) => {
            let pair = &registry.profile;
            digest = endpoint_roles_digest(&pair.legacy.endpoint, &pair.private_editor.endpoint);
            &pair.legacy
        }
    };
    let expected = format!("{:x}", digest.finalize());
    if let Some(saved) = &saved {
        if *saved != expected { return Err(ProjectConflict("Installation source roles differ from the database enrollment.".into())); }
    } else if !allow_enrollment {
        return Err(ProjectConflict("Offline recovery cannot enroll a new source configuration.".into()));
    } else if version != 0 && matches!(authority, Authority::Normal(s) if s.installation.is_some()) {
        return Err(ProjectConflict("A named installation client requires its fresh database, not an existing unenrolled database.".into()));
    }
    if saved.is_none() || matches!(authority, Authority::Normal(_)) {
        let foreign: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_workspace_bindings WHERE endpoint IS NOT NULL AND (endpoint != ?1 OR incarnation IS NOT ?2))",
            [&primary.endpoint, &primary.incarnation], |r| r.get(0),
        )?;
        if foreign { return Err(ProjectConflict("Existing bindings do not match the configured original endpoint and incarnation. Nothing was rebound.".into())); }
        match authority {
            Authority::Normal(source) => {
                if source.installation.is_some() {
                    runtime_history(db, None, &primary.endpoint, Some(&primary.incarnation))?;
                }
                verify_normal_listener(source, &primary.endpoint, &primary.incarnation)?;
            }
            Authority::Pair(registry) => for source in [primary, &registry.profile.private_editor] {
                verify_listener(registry, &source.endpoint, &source.incarnation)?;
            },
            _ => unreachable!(),
        }
    }
    if saved.is_none() {
        db.execute_batch("CREATE TABLE native_source_policy(id INTEGER PRIMARY KEY CHECK(id=1),endpoint_roles_sha256 TEXT NOT NULL CHECK(length(endpoint_roles_sha256)=64))")?;
        db.execute("INSERT INTO native_source_policy VALUES(1,?1)", [expected])?;
        // Installing the native policy must retain an existing completion-check
        // downgrade fence: checked single-source (4) becomes checked native (5).
        let raw: i32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        db.pragma_update(None, "user_version", if raw == 4 { 5 } else { 3 })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn idle_reboot_accepts_clean_shutdown_not_pending_work_or_same_boot_replacement() {
        use serde_json::json;
        use uuid::Uuid;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("board.sqlite3");
        crate::store::initialize(&path).unwrap();
        let db = crate::executor::runtime_database(&path).unwrap();
        let endpoint = "/test/sessions/installed/herdr.sock";
        let session = "installed";
        let old = format!("{}:11:22", Uuid::new_v4());
        let current = crate::process::ProcessIdentity::read(std::process::id()).unwrap().incarnation().unwrap();
        let durable = Uuid::new_v4();
        let cwd = directory.path().canonicalize().unwrap();
        let binding = json!({"status":"ready","revision":1,"endpoint":endpoint,"server_incarnation":old,
            "workspace_id":"w1","durable_id":durable,"cwd":cwd,"observed_name":"Study","candidates":[]});
        db.execute_batch("DELETE FROM project_workspace_bindings; DELETE FROM projects;
            INSERT INTO projects(id,name) VALUES('p','Study');
            PRAGMA user_version=3;
            CREATE TABLE native_source_policy(id INTEGER PRIMARY KEY,endpoint_roles_sha256 TEXT);").unwrap();
        db.execute("INSERT INTO native_source_policy VALUES(1,?1)",
            [format!("{:x}", installation_digest(session, endpoint).finalize())]).unwrap();
        db.execute("INSERT INTO project_workspace_bindings VALUES('p',?1,?2,'w1',?3,'[]')",
            rusqlite::params![endpoint, old, binding.to_string()]).unwrap();
        let layout = json!({"workspaces":[{"id":"w1","durable_id":durable,"identity_cwd":cwd,"custom_name":"Study"}]});
        let snapshot = json!({"identity_version":1,"workspaces":[{"workspace_id":"w1","durable_id":durable,
            "identity_persisted":true,"label":"Study","cwd":cwd}]});
        let recover = || crate::project_binding::reattest_cold_installation(
            &path, session, endpoint, &current, &snapshot, Some(&old), Some(&layout));
        db.execute("UPDATE maintenance SET operation_id=?1", [Uuid::new_v4().to_string()]).unwrap();
        assert!(recover().is_err());
        db.execute("UPDATE maintenance SET operation_id=NULL", []).unwrap();
        // An interrupted native observation stays in Doing but has no queued
        // dispatch to recover. Never replay or complete it here.
        db.execute("INSERT INTO tasks(id,project_id,title,status,execution_state)
                    VALUES('msg','p','OMP Prompt','doing','idle')", []).unwrap();
        assert!(recover().is_err());
        let source = json!({"endpoint":endpoint,"workspace_durable_id":durable,"activity":"offline"});
        for (activity, workspace, state) in [
            ("working", durable, "idle"),
            ("offline", Uuid::new_v4(), "idle"),
            ("offline", durable, "running"),
        ] {
            let mut unsafe_source = source.clone();
            unsafe_source["activity"] = json!(activity);
            unsafe_source["workspace_durable_id"] = json!(workspace);
            db.execute("UPDATE tasks SET native_source_json=?1,execution_state=?2 WHERE id='msg'",
                [unsafe_source.to_string(), state.to_owned()]).unwrap();
            assert!(recover().is_err());
        }
        db.execute("UPDATE tasks SET native_source_json=?1,execution_state='idle' WHERE id='msg'",
            [source.to_string()]).unwrap();
        assert_eq!(recover().unwrap(), 1);
        assert!(db.query_row("SELECT status='doing' AND execution_state='idle' AND native_source_json=?1
            FROM tasks WHERE id='msg'", [source.to_string()], |r| r.get::<_,bool>(0)).unwrap());
        assert!(recover().is_err());
        assert!(crate::project_binding::check_idle_crash(&db, session, endpoint, &current).is_err());
    }

    #[test]
    fn reboot_archives_only_unused_paused_tabs_and_keeps_them_dormant_across_boots() {
        use rusqlite::params;
        use serde_json::json;
        use uuid::Uuid;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.sqlite3");
        crate::store::initialize(&path).unwrap();
        let db = crate::executor::runtime_database(&path).unwrap();
        let endpoint = "/test/sessions/installed/herdr.sock";
        let project = Uuid::new_v4().to_string();
        let owner = Uuid::new_v4().to_string();
        let runtime = Uuid::new_v4().to_string();
        let slot = format!("agent:{owner}");
        let boot = Uuid::new_v4();
        let old = format!("{boot}:11:22");
        let next = format!("{}:33:44", Uuid::new_v4());
        let current = crate::process::ProcessIdentity::read(std::process::id()).unwrap().incarnation().unwrap();
        let durable = Uuid::new_v4();
        let cwd = dir.path().canonicalize().unwrap();
        let binding = json!({"status":"ready","revision":1,"endpoint":endpoint,"server_incarnation":old,
            "workspace_id":"w1","durable_id":durable,"cwd":cwd,"observed_name":"Study","candidates":[]});
        let layout = json!({"workspaces":[{"id":"w1","durable_id":durable,"identity_cwd":cwd,"custom_name":"Study"}]});
        let snapshot = json!({"identity_version":1,"workspaces":[{"workspace_id":"w1","durable_id":durable,
            "identity_persisted":true,"label":"Study","cwd":cwd}]});
        let evidence = json!({"phase":"tab_created","workspace":"w1","cwd":cwd,"model":"model","name":"Owner",
            "directory":cwd,"extension":cwd.join("bridge.ts"),"identity":{"id":runtime,"project":project,
            "slot":slot,"endpoint":endpoint,"boot":boot,"incarnation":old,"workspace_durable_id":durable}});
        db.execute_batch("DELETE FROM project_workspace_bindings; DELETE FROM projects;
            UPDATE user_presence SET mode='afk'; PRAGMA user_version=3;
            CREATE TABLE native_source_policy(id INTEGER PRIMARY KEY,endpoint_roles_sha256 TEXT);").unwrap();
        db.execute("INSERT INTO native_source_policy VALUES(1,?1)",
            [format!("{:x}", installation_digest("installed", endpoint).finalize())]).unwrap();
        db.execute("INSERT INTO projects(id,name) VALUES(?1,'Study')", [&project]).unwrap();
        db.execute("INSERT INTO project_workspace_bindings VALUES(?1,?2,?3,'w1',?4,'[]')",
            params![project,endpoint,old,binding.to_string()]).unwrap();
        db.execute("INSERT INTO managed_agents(id,project_id,name,model,color,paused,provision_pending)
            VALUES(?1,?2,'Owner','model','#abcdef',1,1)", params![owner,project]).unwrap();
        db.execute("INSERT INTO project_managed_runtimes VALUES(?1,?2,?3,?4,'[]')",
            params![project,slot,runtime,evidence.to_string()]).unwrap();
        let recover = |from: &str, to: &str| crate::project_binding::reattest_cold_installation(
            &path, "installed", endpoint, to, &snapshot, Some(from), Some(&layout));
        db.execute("INSERT INTO tasks(id,project_id,title,agent_id,status,execution_state)
            VALUES('work',?1,'Unfinished',?2,'todo','idle')", params![project,owner]).unwrap();
        assert!(recover(&old, &next).is_err());
        db.execute("DELETE FROM tasks WHERE id='work'", []).unwrap();
        db.execute("UPDATE project_managed_runtimes SET evidence=json_set(evidence,'$.session','uncertain')", []).unwrap();
        assert!(recover(&old, &next).is_err());
        db.execute("UPDATE project_managed_runtimes SET evidence=?1", [evidence.to_string()]).unwrap();
        assert_eq!(recover(&old, &next).unwrap(), 1);
        assert_eq!(recover(&next, &current).unwrap(), 1);
        assert!(db.query_row("SELECT paused AND provision_pending AND NOT deleted
            AND (SELECT mode='afk' FROM user_presence) AND NOT EXISTS(SELECT 1 FROM project_managed_runtimes)
            AND (SELECT evidence=?1 FROM native_installation_cold_runtimes WHERE runtime_id=?2)
            FROM managed_agents WHERE id=?3", params![evidence.to_string(),runtime,owner], |r| r.get::<_,bool>(0)).unwrap());
    }

    #[test]
    fn cold_named_recovery_keeps_history_but_never_reuses_owner_authority() {
        use rusqlite::params;
        use serde_json::json;
        use uuid::Uuid;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("trackr.sqlite3");
        crate::store::initialize(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        let cwd = directory.path().canonicalize().unwrap();
        let endpoint = "/test/sessions/installed/herdr.sock";
        let session = "installed";
        let old_boot = Uuid::new_v4();
        let old = format!("{old_boot}:11:22");
        let current = format!("{}:33:44", Uuid::new_v4());
        let durable = Uuid::new_v4();
        let workspace = json!({"workspace_id":"w1","durable_id":durable,"identity_persisted":true,
            "label":"Study","cwd":cwd});
        let snapshot = json!({"identity_version":1,"workspaces":[workspace]});
        let binding = json!({"status":"disconnected","revision":3,"endpoint":endpoint,"server_incarnation":old,
            "workspace_id":"w1","durable_id":durable,"cwd":cwd,"observed_name":"Study","error":"Disconnected","candidates":[]});
        db.execute_batch("DELETE FROM project_workspace_bindings; DELETE FROM projects;
            INSERT INTO projects(id,name) VALUES('p','Study');
            INSERT INTO managed_agents(id,project_id,name,model,color) VALUES('owner','p','Owner','model','#abcdef');
            PRAGMA user_version=3;
            CREATE TABLE native_source_policy(id INTEGER PRIMARY KEY,endpoint_roles_sha256 TEXT);
            CREATE TABLE IF NOT EXISTS project_managed_sessions(project_id TEXT,slot_key TEXT,evidence TEXT);").unwrap();
        db.execute("INSERT INTO native_source_policy VALUES(1,?1)",
            [format!("{:x}", installation_digest(session, endpoint).finalize())]).unwrap();
        db.execute("INSERT INTO project_workspace_bindings VALUES('p',?1,?2,'w1',?3,'[]')",
            params![endpoint, old, binding.to_string()]).unwrap();
        let evidence = json!({"phase":"running","cwd":cwd,"identity":{"id":"runtime","project":"p",
            "slot":"agent:owner","endpoint":endpoint,"boot":old_boot,"incarnation":old,"workspace_durable_id":durable}});
        db.execute("INSERT INTO project_managed_sessions VALUES('p','agent:owner',?1)", [evidence.to_string()]).unwrap();
        db.execute("INSERT INTO project_managed_runtimes VALUES('p','agent:owner','runtime',?1,'[]')",
            [evidence.to_string()]).unwrap();
        let recover = |snapshot: &serde_json::Value| crate::project_binding::reattest_cold_installation(
            &path, session, endpoint, &current, snapshot, None, None,
        );
        let mut wrong = snapshot.clone();
        wrong["workspaces"][0]["durable_id"] = json!(Uuid::new_v4());
        assert!(recover(&wrong).is_err());
        db.execute("UPDATE project_managed_runtimes SET evidence=json_set(evidence,'$.phase','stopping')", []).unwrap();
        assert!(recover(&snapshot).is_err());
        assert_eq!(db.query_row("SELECT binding FROM project_workspace_bindings", [], |r| r.get::<_, String>(0)).unwrap(),
            binding.to_string());
        db.execute("UPDATE project_managed_runtimes SET evidence=?1", [evidence.to_string()]).unwrap();
        assert_eq!(recover(&snapshot).unwrap(), 1);
        let (shape, archived, saved, paused, leases): (String, String, String, bool, i64) = db.query_row(
            "SELECT b.binding,r.evidence,s.evidence,a.paused,(SELECT count(*) FROM project_managed_runtimes)
             FROM project_workspace_bindings b JOIN native_installation_cold_runtimes r USING(project_id)
             JOIN project_managed_sessions s USING(project_id,slot_key) JOIN managed_agents a USING(project_id)",
            [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)),
        ).unwrap();
        let rebound: serde_json::Value = serde_json::from_str(&shape).unwrap();
        assert_eq!(rebound["server_incarnation"], current);
        assert_eq!(rebound["durable_id"], json!(durable));
        assert_eq!(rebound["status"], "ready");
        assert_eq!(archived, evidence.to_string());
        assert_eq!(saved, archived);
        assert!(paused);
        assert_eq!(leases, 0);
        check_installation_history(&db, session, endpoint, Some(&current)).unwrap();
        assert!(check_installation_birth(&path, session, endpoint).is_err());
        assert!(recover(&snapshot).is_err());
        db.execute("INSERT INTO project_managed_runtimes VALUES('p','agent:owner','runtime',?1,'[]')",
            [evidence.to_string()]).unwrap();
        assert!(check_installation_history(&db, session, endpoint, Some(&current)).is_err());
        db.execute("DELETE FROM project_managed_runtimes", []).unwrap();
        let rotation = format!("{}:34:55", current.split_once(':').unwrap().0);
        let rotate = |retired| crate::project_binding::reattest_cold_installation(
            &path, session, endpoint, &rotation, &snapshot, retired, None,
        );
        assert!(rotate(None).is_err());
        assert!(rotate(Some(&old)).is_err());
        let live = crate::process::ProcessIdentity::read(std::process::id()).unwrap().incarnation().unwrap();
        assert!(crate::executor::require_retired_receiver(&live).is_err());
        assert_eq!(rotate(Some(&current)).unwrap(), 1);
        check_installation_history(&db, session, endpoint, Some(&rotation)).unwrap();
        assert!(check_installation_birth(&path, session, endpoint).is_err());
    }

    #[test]
    fn named_enrollment_is_not_an_unnamed_receiver_or_a_replacement_birth() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dir = root.join("sessions/private");
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("herdr.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let endpoint = socket.to_str().unwrap();
        let omp = root.join("omp");
        fs::write(&omp, b"selected OMP").unwrap();
        fs::set_permissions(&omp, fs::Permissions::from_mode(0o500)).unwrap();
        let Authority::Pair(pair) = Authority::test_pair(endpoint, "/other") else { unreachable!() };
        let ordinary = Authority::Normal(Arc::new(NormalSource::new(pair.profile.legacy.clone())));
        let mut named = NormalSource::new(pair.profile.legacy.clone());
        named.installation = Some(InstalledClient::new("private", &omp, &format!("{:x}", Sha256::digest(b"selected OMP"))));
        named.installation.as_ref().unwrap().validate(&named.normal).unwrap();
        let named = Authority::Normal(Arc::new(named));
        let path = root.join("db");
        crate::store::initialize(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        assert!(database_policy(&db, 2, &named, false, true).is_err());
        database_policy(&db, 0, &named, false, true).unwrap();
        database_policy(&db, 3, &named, false, false).unwrap();
        assert!(database_policy(&db, 3, &ordinary, false, false).is_err());
        check_installation_birth(&path, "private", endpoint).unwrap();
        assert!(check_installation_birth(&path, "other", endpoint).is_err());
        // The additional checker floor changes compatibility, never receiver identity.
        let p = crate::types::DEFAULT_PROJECT_ID;
        crate::store::set_project_goals(&path,p,crate::types::UpdateProjectGoals {goals:"Verify artifact".into(),expected_revision:0}).unwrap();
        crate::store::completion_checks::enroll(&path,&[crate::store::completion_checks::Enrollment {
            project_id:p,goals_revision:1,checker_id:"validator".into(),criteria:"Matches specification".into(),authority_sha256:"ed".repeat(32),
        }]).unwrap();
        assert_eq!(db.pragma_query_value(None,"user_version",|r|r.get::<_,i32>(0)).unwrap(),5);
        check_installation_birth(&path,"private",endpoint).unwrap();
        assert!(check_installation_birth(&path,"other",endpoint).is_err());
        db.execute("INSERT INTO projects(id,name) VALUES('p','Private')", []).unwrap();
        db.execute("INSERT INTO native_task_sessions VALUES('p',?1,'w','historical')", [endpoint]).unwrap();
        assert!(check_installation_birth(&path, "private", endpoint).is_err());
        db.execute("DELETE FROM native_task_sessions", []).unwrap();
        fs::rename(&omp, root.join("old-omp")).unwrap();
        fs::copy(root.join("old-omp"), &omp).unwrap();
        assert!(database_policy(&db, 3, &named, false, false).is_err());
    }

    #[test]
    fn transition_preserves_original_legacy_and_refuses_stale_or_orphaned_private_owners() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.db");
        crate::store::initialize(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        let legacy = SourceDescriptor { endpoint: "/legacy".into(), incarnation: "original".into(),
            sha256: "0".repeat(64), herdr: "/legacy-herdr".into() };
        let check = |birth| check_pair_transition(&path, &legacy, "/private", birth, true, None);
        assert!(check(None).is_err()); // no implicit enrollment
        db.execute_batch("PRAGMA user_version=3; CREATE TABLE native_source_policy(id INTEGER PRIMARY KEY,endpoint_roles_sha256 TEXT);
            INSERT INTO projects(id,name) VALUES('l','Legacy'),('p','Private');
            INSERT INTO project_workspace_bindings(project_id,endpoint,incarnation,binding,audit)
                VALUES('l','/legacy','original','{\"durable_id\":\"keep\"}','[]')").unwrap();
        db.execute("INSERT INTO native_source_policy VALUES(1,?1)",
            [format!("{:x}", endpoint_roles_digest("/legacy", "/private").finalize())]).unwrap();
        check(None).unwrap();
        assert!(check_pair_transition(&path, &legacy, "/neighbor", None, true, None).is_err());
        db.execute("INSERT INTO project_managed_sessions VALUES('p','shared',
            '{\"identity\":{\"endpoint\":\"/private\",\"incarnation\":\"old\"}}')", []).unwrap();
        assert!(check(None).is_err());
        assert!(check(Some("replacement")).is_err());
        check(Some("old")).unwrap();
        db.execute("DELETE FROM project_managed_sessions WHERE project_id='p'", []).unwrap();
        db.execute("INSERT INTO native_task_sessions VALUES('p','/private','w','session')", []).unwrap();
        assert!(check(None).is_err());
        assert!(check(Some("old")).is_err());
        db.execute("INSERT INTO project_workspace_bindings(project_id,endpoint,incarnation,binding,audit)
            VALUES('p','/private','old','{\"durable_id\":\"w\"}','[]')", []).unwrap();
        check(Some("old")).unwrap();
        assert!(check(Some("replacement")).is_err());
        assert!(check(None).is_err());
        assert_eq!(db.query_row("SELECT incarnation || binding FROM project_workspace_bindings WHERE project_id='l'",
            [], |r| r.get::<_,String>(0)).unwrap(), "original{\"durable_id\":\"keep\"}");
        assert_eq!(db.query_row("SELECT session_id FROM native_task_sessions WHERE project_id='p'",
            [], |r| r.get::<_,String>(0)).unwrap(), "session");
    }

    #[test]
    fn archived_board_history_preserves_restart_without_authorizing_a_new_receiver() {
        use rusqlite::params;
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.db");
        crate::store::initialize(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        let legacy = SourceDescriptor { endpoint: "/legacy".into(), incarnation: "original".into(),
            sha256: "0".repeat(64), herdr: "/legacy-herdr".into() };
        db.execute_batch("PRAGMA user_version=3; CREATE TABLE native_source_policy(id INTEGER PRIMARY KEY,endpoint_roles_sha256 TEXT);
            INSERT INTO projects(id,name) VALUES('p','Private')").unwrap();
        db.execute("INSERT INTO native_source_policy VALUES(1,?1)",
            [format!("{:x}", endpoint_roles_digest("/legacy", "/private").finalize())]).unwrap();
        let binding = json!({"status":"ready","endpoint":"/private","server_incarnation":"old",
            "workspace_id":"w1","durable_id":"current"});
        db.execute("INSERT INTO project_workspace_bindings VALUES('p','/private','old','w1',?1,'[]')",
            [binding.to_string()]).unwrap();
        let source = json!({"endpoint":"/private","workspace_durable_id":"previous","activity":"archived"}).to_string();
        db.execute("INSERT INTO tasks(id,title,project_id,status,execution_state,native_source_json)
            VALUES('history','Preserved prompt','p','doing','running',?1)", [&source]).unwrap();
        let check = |birth| check_pair_transition(&path, &legacy, "/private", birth, true, None);
        check(Some("old")).unwrap();
        assert!(check(None).is_err());
        assert!(check(Some("replacement")).is_err());
        assert_eq!(db.query_row("SELECT native_source_json FROM tasks WHERE id='history'", [],
            |r| r.get::<_,String>(0)).unwrap(), source);
        for activity in ["working", "blocked", "idle", "offline", "unknown"] {
            db.execute("UPDATE tasks SET native_source_json=json_set(?1,'$.activity',?2)", params![source,activity]).unwrap();
            assert!(check(Some("old")).is_err(), "{activity}");
        }
        db.execute("UPDATE tasks SET native_source_json=json_set(?1,'$.endpoint','/foreign')", [&source]).unwrap();
        assert!(check(Some("old")).is_err());
        db.execute("UPDATE tasks SET native_source_json=?1", [&source]).unwrap();
        db.execute("INSERT INTO native_task_sessions VALUES('p','/private','previous','session')", []).unwrap();
        assert!(check(Some("old")).is_err());
        db.execute("DELETE FROM native_task_sessions", []).unwrap();
        db.execute("DELETE FROM project_workspace_bindings", []).unwrap();
        assert!(check(Some("old")).is_err());
    }

    #[test]
    fn paired_transition_requires_unchanged_inert_history_on_the_pinned_legacy_peer() {
        use rusqlite::params;
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("legacy.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let endpoint = socket.to_str().unwrap();
        let private = "/private";
        let Authority::Pair(pair) = Authority::test_pair(endpoint, private) else { unreachable!() };
        let legacy = pair.descriptor(Role::Legacy);
        let path = dir.path().join("db");
        crate::store::initialize(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        let uuid = || uuid::Uuid::new_v4().to_string();
        let (project, durable, task, runtime, journal, boot) = (uuid(),uuid(),uuid(),uuid(),uuid(),uuid());
        let birth = format!("{boot}:232:1792");
        let slot = r#"["fixture\"model",null]"#;
        let binding = json!({"status":"ready","revision":3,"endpoint":endpoint,"server_incarnation":legacy.incarnation,
            "workspace_id":"w1","durable_id":durable,"cwd":"/fixture","candidates":[]});
        db.execute("INSERT INTO projects(id,name) VALUES(?1,'History')",[&project]).unwrap();
        db.execute("INSERT INTO project_workspace_bindings VALUES(?1,?2,?3,'w1',?4,'[]')",
            params![project,endpoint,legacy.incarnation,binding.to_string()]).unwrap();
        db.execute("INSERT INTO project_session_provenance(project_id,binding_revision,endpoint,incarnation,workspace_id,task_id,active,slot_key)
            VALUES(?1,1,?2,?3,'w1',?4,0,?5)",params![project,endpoint,birth,task,slot]).unwrap();
        let mut evidence = json!({"identity":{"project":project,"id":runtime,"slot":slot,"boot":boot,"incarnation":birth,
            "endpoint":endpoint,"workspace_durable_id":durable}, "phase":"running","workspace":"w1","cwd":"/fixture",
            "pane":"w1:p1","tab":"w1:t1","root":{"pid":128,"start":"321"},"shell":{"pid":123,"start":"300"},
            "directory":"/fixture/bridge","extension":"/fixture/bridge/bridge.ts","name":"Fixture \"Agent\"","model":"fixture\"model",
            "session":journal,"session_file":"/fixture/\"conversation\".jsonl"});
        db.execute("INSERT INTO project_managed_sessions VALUES(?1,?2,?3)",
            params![project,slot,evidence.to_string()]).unwrap();
        evidence["phase"] = json!("cleaned");
        db.execute("INSERT INTO project_managed_prompt_sources VALUES(?1,?2,?3,?4)",
            params![project,task,runtime,evidence.to_string()]).unwrap();
        let retired = uuid();
        let retired_slot = format!("agent:{retired}");
        db.execute("INSERT INTO managed_agents(id,project_id,name,model,color,paused,deleted,provision_pending)
            VALUES(?1,?2,'Retired','fixture','red',1,1,0)",params![retired,project]).unwrap();
        db.execute("INSERT INTO project_managed_sessions VALUES(?1,?2,json_set(?3,'$.phase','running',
            '$.identity.slot',?2,'$.identity.id',?4,'$.session',?5,'$.session_file','/fixture/retired.jsonl',
            '$.directory','/fixture/retired','$.extension','/fixture/retired/bridge.ts'))",
            params![project,retired_slot,evidence.to_string(),uuid(),uuid()]).unwrap();
        let archive = dir.path().join("enrollment.db");
        db.execute_batch("PRAGMA user_version=2").unwrap();
        db.execute("VACUUM INTO ?1",[archive.to_str().unwrap()]).unwrap();
        let original = Connection::open_with_flags(&archive,rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        db.execute_batch("PRAGMA user_version=3; CREATE TABLE native_source_policy(id INTEGER PRIMARY KEY,endpoint_roles_sha256 TEXT)").unwrap();
        db.execute("INSERT INTO native_source_policy VALUES(1,?1)",
            [format!("{:x}",endpoint_roles_digest(endpoint,private).finalize())]).unwrap();
        let check = |history| check_pair_transition(&path, legacy, private, None, true, history);
        assert!(check(None).is_err());
        check(Some(&original)).unwrap();
        assert!(check_pair_transition(&path, legacy, private, None, false, Some(&original)).is_err());
        assert!(runtime_history(&db,None,endpoint,Some(&legacy.incarnation)).is_err());
        let mut wrong = legacy.clone();
        wrong.sha256 = "0".repeat(64);
        assert!(check_pair_transition(&path,&wrong,private,None,true,Some(&original)).is_err());

        // Leave the witness byte-for-byte alone. Each transactional corruption
        // targets one independent veto and is never visible to another case.
        for change in [
            "UPDATE project_session_provenance SET active=1",
            "UPDATE managed_agents SET deleted=0",
            "UPDATE project_managed_sessions SET evidence=json_set(evidence,'$.name','changed')",
            "UPDATE project_managed_prompt_sources SET evidence=json_set(evidence,'$.identity.endpoint','/foreign')",
            "UPDATE project_managed_sessions SET evidence=json_set(evidence,'$.identity.endpoint','/private')",
            "INSERT INTO project_managed_runtimes SELECT project_id,slot_key,evidence->>'$.identity.id',evidence,'[]' FROM project_managed_sessions",
            "INSERT INTO project_managed_runtimes SELECT s.project_id,s.slot_key,'new-runtime',json_set(s.evidence,'$.identity.incarnation',b.incarnation),'[]'
                FROM project_managed_sessions s JOIN project_workspace_bindings b USING(project_id) LIMIT 1",
            "INSERT INTO pending_native_exits SELECT project_id,slot_key,evidence->>'$.identity.id' FROM project_managed_sessions",
            "INSERT INTO question_bindings SELECT 'session','instance',project_id,task_id,1 FROM project_session_provenance",
            "DELETE FROM project_workspace_bindings WHERE workspace_id='w1'",
            "UPDATE project_workspace_bindings SET binding=json_set(binding,'$.status','disconnected') WHERE workspace_id='w1'",
            "UPDATE project_workspace_bindings SET binding=json_set(binding,'$.durable_id','ee222222-2222-4222-8222-222222222222') WHERE workspace_id='w1'",
        ] {
            db.execute_batch("SAVEPOINT bad_history").unwrap();
            db.execute_batch(change).unwrap();
            assert!(runtime_history(&db,Some((legacy,Some(&original))),private,None).is_err(),"{change}");
            db.execute_batch("ROLLBACK TO bad_history; RELEASE bad_history").unwrap();
        }

        // Even a byte match with a pre-enrollment row cannot make a same-boot
        // replacement or a malformed source a historical receiver.
        let archive_fixture = Connection::open(&archive).unwrap();
        let boot = legacy.incarnation.split_once(':').unwrap().0;
        for invalid in [format!("{boot}:232:1792"), "not-a-boot:232:1792".into()] {
            for conn in [&db,&archive_fixture] {
                conn.execute("UPDATE project_session_provenance SET incarnation=?1",[&invalid]).unwrap();
            }
            assert!(check(Some(&original)).is_err());
        }
    }

    #[test]
    fn historical_birth_is_kernel_shaped_not_a_textual_boot_inequality() {
        let now = "00000000-0000-4000-8000-000000000001";
        let old = "d47d9842-4121-4ea1-b5b4-86878814a5e3";
        assert_eq!(old_birth(&format!("{old}:42:1"),now),Some(old));
        for birth in [format!("{}:42:1",old.to_uppercase()),format!("{}:42:1",old.replace('-',"")),
            format!("{old}:0:1"),format!("{old}:42:0"),format!("{old}:042:1"),format!("{old}:42:+1"),
            format!("{old}:42:1:x"),format!("{now}:43:2"),format!("{}:42:1",uuid::Uuid::nil())] {
            assert!(old_birth(&birth,now).is_none(),"{birth}");
        }
    }

    #[test]
    fn loss_or_swap_of_configuration_cannot_downgrade_enrolled_db() {
        let mut db = Connection::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a"); let b = dir.path().join("b");
        let _legacy = std::os::unix::net::UnixListener::bind(&a).unwrap();
        let _private = std::os::unix::net::UnixListener::bind(&b).unwrap();
        let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
        db.execute_batch("PRAGMA user_version=2; CREATE TABLE project_workspace_bindings(endpoint TEXT,incarnation TEXT);").unwrap();
        let incarnation = crate::process::ProcessIdentity::read(std::process::id()).unwrap().incarnation().unwrap();
        db.execute("INSERT INTO project_workspace_bindings VALUES(?1,?2)", [a, &incarnation]).unwrap();
        let correct = Authority::test_pair(a, b);
        let swapped = Authority::test_pair(b, a);
        let tx = db.transaction().unwrap();
        assert!(database_policy(&tx, 2, &swapped, false, true).is_err());
        database_policy(&tx, 2, &correct, false, true).unwrap();
        tx.commit().unwrap();
        assert_eq!(db.query_row("PRAGMA user_version", [], |r| r.get::<_,i64>(0)).unwrap(), 3);
        assert!(database_policy(&db, 3, &Authority::Single, false, false).is_err());
        assert!(database_policy(&db, 3, &swapped, false, false).is_err());
        let Authority::Pair(pair) = &correct else { unreachable!() };
        let normal = Authority::Normal(Arc::new(NormalSource::new(pair.profile.legacy.clone())));
        assert!(database_policy(&db, 3, &normal, false, true).is_err());
        database_policy(&db, 3, &correct, false, false).unwrap();
        assert_eq!(db.query_row("SELECT endpoint FROM project_workspace_bindings", [], |r| r.get::<_,String>(0)).unwrap(), a);
        let checked = Connection::open_in_memory().unwrap();
        checked.execute_batch("PRAGMA user_version=4;
            CREATE TABLE project_workspace_bindings(endpoint TEXT,incarnation TEXT);
            CREATE TABLE completion_enrollments(project_id TEXT); INSERT INTO completion_enrollments VALUES('checked');").unwrap();
        database_policy(&checked,crate::store::supported_schema_version(&checked).unwrap(),&correct,false,true).unwrap();
        assert_eq!(checked.pragma_query_value(None,"user_version",|r|r.get::<_,i32>(0)).unwrap(),5);
        let base = crate::store::supported_schema_version(&checked).unwrap();
        assert!(database_policy(&checked,base,&Authority::Single,false,false).is_err());
        database_policy(&checked,base,&correct,false,false).unwrap();
    }

    #[test]
    fn pinned_normal_installation_refuses_foreign_bindings_wrong_birth_or_pair_downgrade() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir.path().join("normal.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&endpoint).unwrap();
        let endpoint = endpoint.to_str().unwrap();
        let pair = Authority::test_pair(endpoint, "/other");
        let Authority::Pair(registry) = &pair else { unreachable!() };
        let normal = Authority::Normal(Arc::new(NormalSource::new(registry.profile.legacy.clone())));
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA user_version=2; CREATE TABLE project_workspace_bindings(endpoint TEXT,incarnation TEXT);
            INSERT INTO project_workspace_bindings VALUES('/other','historical');").unwrap();
        assert!(database_policy(&db, 2, &normal, false, true).is_err());
        db.execute("UPDATE project_workspace_bindings SET endpoint=?1", [endpoint]).unwrap();
        assert!(database_policy(&db, 2, &normal, false, true).is_err());
        db.execute("UPDATE project_workspace_bindings SET incarnation=?1", [&registry.profile.legacy.incarnation]).unwrap();
        assert!(database_policy(&db, 2, &normal, false, false).is_err());
        database_policy(&db, 2, &normal, false, true).unwrap();
        database_policy(&db, 3, &normal, false, false).unwrap();
        assert!(database_policy(&db, 3, &pair, false, true).is_err());
        assert!(database_policy(&db, 3, &Authority::Single, false, true).is_err());
    }

    #[test]
    fn refuses_reused_peer_name_wrong_birth_identity_and_unknown_endpoint() {
        let Authority::Pair(pair) = Authority::test_pair("/old", "/new") else { unreachable!() };
        let pid = std::process::id();
        let uid = unsafe { libc::geteuid() };
        let inc = &pair.profile.legacy.incarnation;
        pair.verify(Role::Legacy, pid, uid, inc).unwrap();
        assert!(pair.verify(Role::Legacy, pid, uid, "other-process").is_err());
        assert!(pair.verify(Role::Legacy, pid, uid.wrapping_add(1), inc).is_err());
        assert_eq!(pair.role("/database-nominated"), None);
        let mut wrong = pair.profile.clone();
        wrong.legacy.sha256 = "0".repeat(64);
        assert!(Registry::new(wrong).verify(Role::Legacy, pid, uid, inc).is_err());
    }
}
