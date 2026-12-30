use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tokio::{
    io::AsyncReadExt,
    net::TcpStream,
    process::Command,
    time::{Instant, sleep, timeout},
};

use crate::{
    native_sources::{ENV as SOURCES_ENV, InstalledClient, NormalSource, SourceDescriptor, SourceProfile},
    process::{CommandChild, ProcessIdentity},
    types::{ProjectList, QueueState},
};

const CLI_TIMEOUT: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(25);
const POLL: Duration = Duration::from_millis(200);
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;
const EDITOR_EXEC: [&str; 5] = ["/usr/bin/setpriv", "--inh-caps=-all", "--ambient-caps=-all", "--no-new-privs", "--"];
const CHECKS_PATH_ENV: &str = "TRACKR_COMPLETION_CHECKS";
const CHECKS_DIGEST_ENV: &str = "TRACKR_COMPLETION_CHECKS_SHA256";
const MCP_APPROVALS_ENV: &str = "TRACKR_MCP_APPROVALS";
const MCP_BINDING_ENV: [&str; 4] = ["TRACKR_MCP_SOCKET", "TRACKR_MCP_ROOT_PID", "TRACKR_MCP_ROOT_START_TICKS", "TRACKR_MCP_CAP"];

// KDE resolves application identity from this escaped ancestor slice, while
// keeping each configuration's backend/dashboard service independently owned.
pub(crate) const APPLICATION_SLICE: &str = r"app-herdr\x2dtrackr.slice";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchConfig {
    pub backend: PathBuf,
    pub dashboard: PathBuf,
    pub database: PathBuf,
    pub workdir: PathBuf,
    pub save_directory: PathBuf,
    pub listen: SocketAddr,
    pub herdr_session: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub native_editor: Option<NativeEditor>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub source_coexistence: Option<SourceCoexistence>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub native_launch: Option<NativeLaunch>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub completion_checks: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub mcp_approvals: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeEditor {
    pub herdr: PathBuf,
    pub omp: PathBuf,
    pub herdr_socket: PathBuf,
    pub owner_socket: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeLaunch {
    pub broker_socket: PathBuf,
    pub model: String,
    pub herdr_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub client: Option<NativeClient>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub omp_sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeClient {
    Installation,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacySource {
    pub herdr: PathBuf,
    pub herdr_socket: PathBuf,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrivateLaunch {
    pub broker_socket: PathBuf,
    pub model: String,
}

/// Immutable historical evidence, never an executable, endpoint, or session selector.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyHistory {
    pub backup: PathBuf,
    pub sha256: String,
    pub legacy_incarnation: String,
    pub database_dev: u64,
    pub database_ino: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceCoexistence {
    pub legacy: LegacySource,
    pub private_session: String,
    pub private_herdr_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub private_omp_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub private_launch: Option<PrivateLaunch>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub legacy_history: Option<LegacyHistory>,
    pub native_editor: NativeEditor,
}

pub(crate) fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where D: serde::Deserializer<'de>, T: Deserialize<'de> {
    T::deserialize(d).map(Some)
}

impl LaunchConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "Launch configuration is not a regular file");
        let config: Self = serde_json::from_reader(io::BufReader::new(file))?;
        ensure!(config.native_editor.is_none() || config.source_coexistence.is_none(),
            "Specify only one of native_editor and source_coexistence");
        if let Some(launch) = &config.native_launch {
            ensure!(config.native_editor.is_some(), "native_launch requires a single native_editor");
            launch.selection(config.herdr_session.as_deref())?;
        }
        if config.editor().is_some() || config.completion_checks.is_some() || config.mcp_approvals.is_some() {
            // Validate the inode that supplied the bytes, not a later path lookup.
            trusted_profile_config(&meta)?;
        }
        Ok(config)
    }

    fn editor(&self) -> Option<&NativeEditor> {
        self.native_editor.as_ref().or_else(|| self.source_coexistence.as_ref().map(|s| &s.native_editor))
    }

    // The selected release's named socket lives at
    // XDG_CONFIG_HOME/herdr/sessions/NAME/herdr.sock. validate() checks the suffix.
    fn installation_home(&self) -> Option<&Path> {
        self.native_launch.as_ref()?.client?;
        self.native_editor.as_ref()?.herdr_socket.ancestors().nth(4)
    }

    fn broker(&self) -> Option<(&Path, &str)> {
        self.native_launch.as_ref().map(|l| (l.broker_socket.as_path(), l.model.as_str())).or_else(||
            self.source_coexistence.as_ref()?.private_launch.as_ref().map(|l| (l.broker_socket.as_path(), l.model.as_str())))
    }
}

/// A launcher always supplies its canonical `<launch config>.extension.json`.
/// Under the writer lock this is an independent veto on a queued, pre-upgrade
/// launcher starting the new executable with obsolete environment. It never
/// supplies a native endpoint to the backend.
pub fn check_launcher_profile(
    extension_state: Option<&Path>, database: &Path, workdir: &Path, saves: &Path, listen: SocketAddr,
) -> Result<()> {
    use crate::native_sources::{Authority, Role};
    use std::ffi::OsStr;
    let Some(state) = extension_state else { return Ok(()); };
    let Some(name) = state.file_name().and_then(|n| n.as_bytes().strip_suffix(b".extension.json")) else {
        return Ok(()); // A standalone extension observation file, not a launch configuration.
    };
    ensure!(!name.is_empty(), "Empty launch configuration name");
    let path = state.with_file_name(OsStr::from_bytes(name));
    let cfg = LaunchConfig::load(&path).context("Cannot read the installation profile while holding the database lock")?;
    ensure!(env::var_os(CHECKS_PATH_ENV).as_deref() == cfg.completion_checks.as_deref().map(Path::as_os_str),
        "Completion-check manifest differs from the installed launch configuration");
    ensure!(env::var_os(MCP_APPROVALS_ENV).as_deref() == cfg.mcp_approvals.as_deref().map(Path::as_os_str),
        "MCP approvals differ from the installed launch configuration");
    if cfg.completion_checks.is_some() {
        ensure!(cfg.database.canonicalize()? == database && cfg.workdir == workdir
            && cfg.save_directory == saves && cfg.listen == listen && env::var_os(CHECKS_DIGEST_ENV).is_some(),
            "Completion-check launch requires its exact installation and manifest digest");
    }
    let current = Authority::installation();
    let (pair, registry) = match (cfg.source_coexistence.as_ref(), current) {
        (None, Authority::Normal(source)) => {
            let launch = cfg.native_launch.as_ref().context("Missing normal native launch configuration")?;
            let ed = cfg.native_editor.as_ref().context("Missing normal native editor")?;
            let selected = launch.selection(cfg.herdr_session.as_deref())?;
            ensure!(source.installation.as_ref().map(|i| (i.session.as_str(), i.omp_sha256.as_str())) == selected
                && source.installation.as_ref().is_none_or(|i| i.omp == ed.omp),
                "Single-receiver launch witness differs from the installed client profile");
            if selected.is_some() {
                launch.validate(&cfg)?;
                crate::native_sources::verify_ready_endpoint(&source.normal.endpoint, &source.normal.incarnation)?;
            }
            ensure!(cfg.database.canonicalize()? == database && cfg.workdir == workdir && cfg.save_directory == saves
                && cfg.listen == listen && Path::new(&source.normal.endpoint) == ed.herdr_socket
                && source.normal.herdr == ed.herdr && source.normal.sha256 == launch.herdr_sha256
                && env::var_os("HERDR_ENV").as_deref() == Some(OsStr::new("1"))
                && env::var_os("HERDR_SOCKET_PATH").as_deref() == Some(ed.herdr_socket.as_os_str())
                && env::var_os("HERDR_BIN").as_deref() == Some(ed.herdr.as_os_str())
                && env::var_os("TRACKR_OMP_BIN").as_deref() == Some(ed.omp.as_os_str())
                && env::var_os(crate::native_launch::SOCKET).as_deref() == Some(launch.broker_socket.as_os_str())
                && env::var_os(crate::native_launch::MODEL).as_deref() == Some(OsStr::new(&launch.model))
                && env::var_os(crate::context_client::TRUSTED_LOCAL_SOCKET).as_deref() == Some(ed.owner_socket.as_os_str())
                && env::var("TASK_TRACKER_API_URL").ok() == Some(format!("http://{listen}")),
                "The native receiver or editor doesn't match this installation. Database writes are blocked");
            return Ok(());
        }
        (None, Authority::Single) if cfg.native_launch.is_none() => return Ok(()),
        (Some(c), Authority::Pair(registry)) => (c, registry),
        _ => bail!("The launcher's source selection doesn't match the installed profile. Database writes are blocked"),
    };
    let ed = &pair.native_editor;
    let legacy = registry.descriptor(Role::Legacy);
    let private = registry.descriptor(Role::PrivateEditor);
    ensure!(cfg.database.canonicalize()? == database && cfg.workdir == workdir
        && cfg.save_directory == saves && cfg.listen == listen
        && Path::new(&legacy.endpoint) == pair.legacy.herdr_socket && legacy.herdr == pair.legacy.herdr
        && legacy.sha256 == pair.legacy.sha256 && Path::new(&private.endpoint) == ed.herdr_socket
        && private.herdr == ed.herdr && private.sha256 == pair.private_herdr_sha256
        && env::var_os(PRIVATE_OMP).as_deref() == Some(ed.omp.as_os_str())
        && env::var_os(crate::native_launch::SOCKET).as_deref() == cfg.broker().map(|(s, _)| s.as_os_str())
        && env::var_os(crate::native_launch::MODEL).as_deref() == cfg.broker().map(|(_, m)| OsStr::new(m))
        && env::var_os(crate::context_client::TRUSTED_LOCAL_SOCKET).as_deref() == Some(ed.owner_socket.as_os_str()),
        "The launcher's source selection doesn't match the installed profile. Database writes are blocked");
    if pair.private_omp_sha256.is_some() || pair.private_launch.is_some() {
        // This backend owns the database lock. A queued launcher, stale snapshot
        // or direct backend invocation cannot enroll an unprofiled DB or introduce
        // a new private birth with retained owners after preflight.
        pair.validate(cfg.herdr_session.as_deref())?;
        for d in [legacy, private] {
            crate::native_sources::verify_ready_endpoint(&d.endpoint, &d.incarnation)?;
        }
        pair.check_transition(database, legacy, Some(&private.incarnation), true)?;
    }
    Ok(())
}

fn session_name(session: &str) -> bool {
    !session.is_empty() && !session.starts_with('-')
        && session.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(crate) fn installation_session(name: &str) -> bool {
    session_name(name) && name.len() <= 64 && name != "default"
}

// An absent private socket may have not-yet-created parents (a fresh named session).
// Do not resolve aliases, even when only the final components are missing.
fn canonical_native_path(path: &Path) -> Result<()> {
    ensure!(path.is_absolute() && path.file_name().is_some(), "Expected absolute native path");
    let normalized: PathBuf = path.components().collect();
    ensure!(normalized.as_os_str() == path.as_os_str()
        && !path.components().any(|part| part == std::path::Component::ParentDir),
        "Native paths must be canonical");
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => ensure!(!meta.file_type().is_symlink(), "Native paths must not follow symlinks"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn require_digest(path: &Path, digest: &str) -> Result<()> {
    ensure!(crate::native_sources::valid_pin(digest),
        "Executable SHA-256 pin must be 64 lowercase hexadecimal characters");
    let mut hasher = Sha256::new();
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
    ensure!(file.metadata()?.is_file(), "Executable pin requires a regular file");
    io::copy(&mut file, &mut hasher)?;
    ensure!(format!("{:x}", hasher.finalize()) == digest, "Configured executable SHA-256 mismatch: {}", path.display());
    Ok(())
}

fn validate_pane_launcher(ed: &NativeEditor) -> Result<()> {
    let exe = fs::metadata(&ed.herdr)?;
    let pane = fs::metadata(ed.herdr.with_file_name("trackr-pane-bin/omp")).context("Missing private native pane launcher")?;
    let real = fs::metadata(&ed.omp)?;
    ensure!((exe.dev(), exe.ino()) == (pane.dev(), pane.ino()) && (real.dev(), real.ino()) != (exe.dev(), exe.ino()),
        "Native pane launcher must identify the configured Herdr ELF, not the real OMP");
    Ok(())
}

impl SourceCoexistence {
    fn check_transition(&self, database: &Path, legacy: &SourceDescriptor, private_birth: Option<&str>, enrolled: bool) -> Result<()> {
        let history = self.legacy_history.as_ref().map(|h| h.open(database, legacy)).transpose()?;
        crate::native_sources::check_pair_transition(database, legacy, path_text(&self.native_editor.herdr_socket)?,
            private_birth, enrolled, history.as_ref())
    }

    fn validate(&self, legacy_session: Option<&str>) -> Result<()> {
        let ed = &self.native_editor;
        ensure!(session_name(&self.private_session) && self.private_session != "default"
            && Some(self.private_session.as_str()) != legacy_session,
            "source_coexistence needs a distinct private named session");
        ensure!(self.legacy.herdr.file_name().is_some_and(|n| n == "herdr") && ed.omp.file_name().is_some_and(|n| n == "omp"),
            "source_coexistence requires executables named herdr and omp for PATH-based native commands");
        ensure!(self.legacy.herdr_socket != ed.herdr_socket && self.legacy.herdr_socket != ed.owner_socket,
            "Legacy, private Herdr and owner sockets must all be distinct");
        for p in [&self.legacy.herdr, &self.legacy.herdr_socket, &ed.herdr, &ed.herdr_socket, &ed.omp, &ed.owner_socket] {
            canonical_native_path(p)?;
            path_text(p)?;
        }
        if let Some(history) = &self.legacy_history {
            ensure!(self.private_launch.is_some() && self.private_omp_sha256.is_some(),
                "Legacy history requires an explicitly staged paired runtime");
            history.validate()?;
        }
        match (&self.private_omp_sha256, &self.private_launch) {
            (Some(pin), Some(launch)) => {
                ensure!(pin != &self.private_herdr_sha256, "The real OMP must not be a copy of the Herdr pane launcher");
                require_digest(&ed.omp, pin)?;
                validate_pane_launcher(ed)?;
                crate::types::validate_model(&launch.model)?;
                ensure!(!launch.model.chars().any(char::is_control), "Native model must not contain control characters");
                canonical_native_path(&launch.broker_socket)?;
                let broker = &launch.broker_socket;
                let renderer_stem = broker.file_name().and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix("-client.sock"));
                ensure!(broker != &ed.owner_socket && [&self.legacy.herdr_socket, &ed.herdr_socket].into_iter().all(|api|
                    broker != api && !(broker.parent() == api.parent()
                        && renderer_stem.is_some_and(|stem| api.file_stem().is_some_and(|name| name == stem)))),
                    "Paired native launch broker must be distinct from native API, renderer and owner sockets");
                crate::context_client::trusted_local_target(&launch.broker_socket)?;
            }
            (None, None) => {}
            _ => bail!("Paired private runtime requires both private_omp_sha256 and private_launch"),
        }
        executable(&self.legacy.herdr)?;
        require_digest(&self.legacy.herdr, &self.legacy.sha256)?;
        require_digest(&ed.herdr, &self.private_herdr_sha256)
    }
}

impl LegacyHistory {
    fn validate(&self) -> Result<()> {
        canonical_native_path(&self.backup)?;
        ensure!(crate::native_sources::valid_pin(&self.sha256) && self.database_ino != 0
            && self.backup.file_name() == Some(OsStr::new(&format!("{}.sqlite3", self.sha256)))
            && self.backup.parent().and_then(Path::file_name) == Some(OsStr::new("runtime-history")),
            "Invalid staged legacy enrollment backup selection");
        Ok(())
    }

    fn open(&self, database: &Path, legacy: &SourceDescriptor) -> Result<rusqlite::Connection> {
        use std::io::Seek;
        self.validate()?;
        let db = fs::metadata(database)?;
        ensure!(legacy.incarnation == self.legacy_incarnation && (db.dev(), db.ino()) == (self.database_dev, self.database_ino),
            "Legacy history belongs to a different receiver or database");
        let parent = self.backup.parent().context("Missing enrollment history directory")?;
        let dir = fs::metadata(parent)?;
        let uid = unsafe { libc::geteuid() };
        ensure!(dir.is_dir() && dir.uid() == uid && dir.mode() & 0o077 == 0, "Enrollment history directory is not private");
        let mut src = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&self.backup)?;
        let info = src.metadata()?;
        ensure!(info.is_file() && info.nlink() == 1 && info.uid() == uid && info.mode() & 0o7777 == 0o400
            && (info.dev(), info.ino()) != (db.dev(), db.ino()), "Unsafe enrollment history file");
        // SQLite must read exactly the image we hash, even if the staging path is replaced.
        // Prefer a reflink; on other filesystems copy into the same private directory.
        let mut image = tempfile::NamedTempFile::new_in(parent)?;
        if unsafe { libc::ioctl(image.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) } != 0 {
            io::copy(&mut src, image.as_file_mut())?;
        }
        image.as_file_mut().rewind()?;
        let mut hash = Sha256::new();
        io::copy(image.as_file_mut(), &mut hash)?;
        ensure!(format!("{:x}", hash.finalize()) == self.sha256, "Staged enrollment backup digest differs");
        let conn = rusqlite::Connection::open_with_flags(
            format!("file:/proc/self/fd/{}?immutable=1", image.as_raw_fd()),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI)?;
        conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
        // The private snapshot name is removed on return. The immutable read handle stays valid.
        Ok(conn)
    }

    /// A rollback restores the original config inode. It may borrow only the
    /// historical evidence from that exact config's sealed runtime selection.
    fn from_rollback_selection(path: &Path, config: &LaunchConfig, selection: &Path) -> Result<Self> {
        use serde_json::{Value, json};
        use std::io::Read;
        canonical_native_path(selection)?;
        let mut root = path.as_os_str().to_owned();
        root.push(".promotion");
        let root = Path::new(&root);
        let dir = selection.parent().context("Missing runtime selection directory")?;
        let id = dir.file_name().and_then(OsStr::to_str).context("Invalid runtime selection ID")?;
        ensure!(selection.file_name() == Some(OsStr::new("launch.json")) && crate::native_sources::valid_pin(id)
            && dir.parent() == Some(root.join("runtimes").as_path()), "Not an original installation runtime selection");
        let sealed = |file: &Path| -> Result<Vec<u8>> {
            let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(file)?;
            let m = f.metadata()?;
            ensure!(m.is_file() && m.nlink() == 1 && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o7777 == 0o400
                && m.len() <= 1024 * 1024, "Invalid sealed runtime selection file");
            let mut bytes = Vec::with_capacity(m.len() as usize);
            f.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
            ensure!(bytes.len() as u64 == m.len(), "Runtime selection changed");
            Ok(bytes)
        };
        let bytes = sealed(&dir.join("record.json"))?;
        ensure!(format!("{:x}", Sha256::digest(&bytes)) == id, "Runtime selection digest differs");
        let record: Value = serde_json::from_slice(&bytes)?;
        let original = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
        let m = original.metadata()?;
        let mut digest = Sha256::new();
        io::copy(&mut &original, &mut digest)?;
        ensure!(record["version"] == 2 && record["config"] == path_text(path)? && record["original"] == json!({
            "dev":m.dev(),"ino":m.ino(),"mode":m.mode() & 0o7777,"sha256":format!("{:x}",digest.finalize())
        }), "The rollback selection doesn't match the restored original launch file");
        let mut staged: LaunchConfig = serde_json::from_slice(&sealed(selection)?)?;
        let old = config.source_coexistence.as_ref().context("Rollback requires a paired original config")?;
        let pair = staged.source_coexistence.as_mut().context("Missing staged source pair")?;
        let history = pair.legacy_history.take().context("No legacy enrollment history in selection")?;
        history.validate()?;
        ensure!(old.legacy_history.is_none() && record["legacy_history"] == serde_json::to_value(&history)?
            && record["database"] == json!([history.database_dev,history.database_ino])
            && history.backup.parent() == Some(root.join("runtime-history").as_path()),
            "Rollback enrollment evidence differs from original staging");
        pair.native_editor.herdr.clone_from(&old.native_editor.herdr);
        pair.native_editor.omp.clone_from(&old.native_editor.omp);
        pair.private_herdr_sha256.clone_from(&old.private_herdr_sha256);
        pair.private_omp_sha256.clone_from(&old.private_omp_sha256);
        pair.private_launch.clone_from(&old.private_launch);
        ensure!(serde_json::to_value(&staged)? == serde_json::to_value(config)?,
            "Staged and restored installation scopes differ");
        Ok(history)
    }
}

fn trusted_profile_config(meta: &fs::Metadata) -> Result<()> {
    ensure!(meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
        "The editor profile requires a launch configuration you own and others cannot write to");
    Ok(())
}

impl NativeEditor {
    fn validate(&self, config_path: &Path) -> Result<()> {
        trusted_profile_config(&fs::metadata(config_path)?)?;
        executable(&self.herdr)?;
        executable(&self.omp)?;
        ensure!(self.herdr.file_name().is_some_and(|n| n == "herdr"),
            "native_editor.herdr must name the herdr executable (also used for PATH-based native commands)");
        ensure!(self.herdr_socket.is_absolute() && self.herdr_socket != self.owner_socket,
            "native_editor requires separate absolute Herdr and owner sockets");
        for path in [&self.herdr, &self.omp, &self.herdr_socket, &self.owner_socket] {
            path_text(path)?;
        }
        crate::context_client::trusted_local_target(&self.owner_socket)?;
        Ok(())
    }
}

/// Do not manufacture a private PATH which works only inside the launcher: a
/// user typing `herdr` in this installation must get the same no-selector client.
fn normal_client_on_path(search: &std::ffi::OsStr, expected: &Path) -> Result<()> {
    for dir in env::split_paths(search) {
        ensure!(dir.is_absolute(), "Relative PATH entry before the normal Herdr client");
        let candidate = dir.join("herdr");
        if executable(&candidate).is_ok() {
            ensure!(candidate.canonicalize()? == expected,
                "The first herdr on PATH doesn't match native_editor.herdr. Nothing was selected or replaced");
            return Ok(());
        }
    }
    bail!("Your login PATH must include the herdr executable specified by native_editor.herdr")
}

impl NativeLaunch {
    fn selection<'a>(&'a self, session: Option<&'a str>) -> Result<Option<(&'a str, &'a str)>> {
        match (self.client, session, self.omp_sha256.as_deref()) {
            (None, None, None) => Ok(None),
            (Some(NativeClient::Installation), Some(name), Some(pin))
                if installation_session(name) && pin != self.herdr_sha256
                    && crate::native_sources::valid_pin(pin) => Ok(Some((name, pin))),
            _ => bail!("Use an unnamed receiver without client or omp_sha256, or client:\"installation\" with a non-default named herdr_session and independent lowercase omp_sha256"),
        }
    }

    fn validate(&self, config: &LaunchConfig) -> Result<()> {
        let ed = config.native_editor.as_ref().context("native_launch requires a single native_editor")?;
        ensure!(config.source_coexistence.is_none(), "native_launch cannot select a source pair");
        let installation = self.selection(config.herdr_session.as_deref())?;
        crate::types::validate_model(&self.model)?;
        ensure!(!self.model.chars().any(char::is_control), "Native model must not contain control characters");
        ensure!(self.broker_socket != ed.herdr_socket && self.broker_socket != ed.owner_socket,
            "Native receiver, launch broker and editor sockets must be distinct");
        for path in [&ed.herdr, &ed.omp, &ed.herdr_socket, &self.broker_socket] {
            canonical_native_path(path)?;
            path_text(path)?;
        }
        crate::context_client::trusted_local_target(&self.broker_socket)?;
        if let Some((name, pin)) = installation {
            ensure!(ed.omp.file_name().is_some_and(|n| n == "omp"), "Installation client requires the real omp executable");
            let home = config.installation_home().context("Installation receiver has no native configuration root")?;
            ensure!(ed.herdr_socket == home.join("herdr/sessions").join(name).join("herdr.sock"),
                "Installation receiver must be the release client's configured named session socket");
            let renderer = ed.herdr_socket.with_file_name("herdr-client.sock");
            ensure!(renderer != self.broker_socket && renderer != ed.owner_socket,
                "Installation renderer, broker and owner sockets must be distinct");
            for socket in [&ed.herdr_socket, &renderer, &ed.owner_socket, &self.broker_socket] {
                std::os::unix::net::SocketAddr::from_pathname(socket)
                    .with_context(|| format!("Invalid Unix socket path: {}", socket.display()))?;
            }
            canonical_native_path(&ed.owner_socket)?;
            require_digest(&ed.omp, pin)?;
        } else {
            normal_client_on_path(&env::var_os("PATH").context("No login PATH for normal native launch")?, &ed.herdr)?;
        }
        require_digest(&ed.herdr, &self.herdr_sha256)?;
        validate_pane_launcher(ed)
    }
}

// Status/CLI version alone does not distinguish the guarded and stock v0.8.0 builds.
async fn peer_executable(socket: &Path, executable: &Path, required_pid: Option<u32>) -> Result<ProcessIdentity> {
    let stream = tokio::net::UnixStream::connect(socket).await.context("Connect to configured native peer")?;
    let cred = stream.peer_cred()?;
    let pid = cred.pid().and_then(|pid| u32::try_from(pid).ok()).filter(|pid| *pid != 0)
        .context("Missing native socket peer PID")?;
    ensure!(cred.uid() == unsafe { libc::geteuid() } && required_pid.is_none_or(|p| p == pid),
        "Configured native socket is not served by the expected login/process");
    let identity = ProcessIdentity::read(pid).context("Missing live native peer process")?;
    let actual = fs::metadata(format!("/proc/{pid}/exe"))?;
    let expected = fs::metadata(executable)?;
    ensure!((actual.dev(), actual.ino()) == (expected.dev(), expected.ino()),
        "Another executable serves the configured native socket. Trackr won't reuse or replace it");
    ensure!(identity.alive(), "Native peer changed during validation");
    Ok(identity)
}

fn process_env<'a>(bytes: &'a [u8], key: &str) -> Result<Option<&'a [u8]>> {
    let mut values = bytes.split(|&b| b == 0).filter_map(|entry|
        entry.strip_prefix(key.as_bytes())?.strip_prefix(b"="));
    let value = values.next();
    ensure!(values.next().is_none(), "Duplicate environment key: {key}");
    Ok(value)
}

fn verify_private_omp(pid: u32, expected: &Path) -> Result<()> {
    let env = fs::read(format!("/proc/{pid}/environ"))?;
    let path = process_env(&env, "PATH")?.context("Private receiver has no executable search path")?;
    let mut found = None;
    for dir in env::split_paths(std::ffi::OsStr::from_bytes(path)) {
        ensure!(dir.is_absolute(), "Private receiver has an ambiguous relative PATH entry");
        let candidate = dir.join("omp");
        if executable(&candidate).is_ok() {
            found = Some(fs::metadata(candidate)?);
            break;
        }
    }
    let found = found.context("Private receiver cannot resolve omp")?;
    let expected = fs::metadata(expected)?;
    ensure!((found.dev(), found.ino()) == (expected.dev(), expected.ino()),
        "Private receiver does not resolve the configured private omp; nothing was replaced");
    Ok(())
}

fn verify_paired_receiver(pid: u32, c: &SourceCoexistence) -> Result<()> {
    let ed = &c.native_editor;
    verify_private_omp(pid, &ed.omp)?;
    if let Some(launch) = &c.private_launch {
        let bytes = fs::read(format!("/proc/{pid}/environ"))?;
        for (key, path) in [(crate::native_launch::SOCKET, &launch.broker_socket), (PRIVATE_OMP, &ed.omp),
                            ("TRACKR_OMP_BIN", &ed.omp)] {
            ensure!(process_env(&bytes, key)? == Some(path.as_os_str().as_bytes()),
                "Private receiver has a different {key}; refusing reuse");
        }
    }
    Ok(())
}

async fn verified_descriptor(receiver: Receiver<'_>, digest: &str, check: impl FnOnce(u32) -> Result<()>) -> Result<SourceDescriptor> {
    let socket = receiver.socket.context("Missing configured socket")?;
    canonical_native_path(socket)?;
    let meta = fs::symlink_metadata(socket)?;
    ensure!(meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() }, "Native socket is not login-owned");
    let peer = peer_executable(socket, receiver.exe, None).await?;
    require_digest(&PathBuf::from(format!("/proc/{}/exe", peer.pid)), digest)?;
    check(peer.pid)?;
    ensure!(peer.alive(), "Native peer changed during attestation");
    Ok(SourceDescriptor {
        endpoint: path_text(socket)?.to_owned(), herdr: receiver.exe.to_owned(), sha256: digest.to_owned(),
        incarnation: peer.incarnation().context("Cannot determine the native peer's boot:pid:start ID")?,
    })
}

async fn single_witness(config: &LaunchConfig) -> Result<NormalSource> {
    ensure!(config.native_launch.is_some(), "No native_launch configured");
    let ed = config.native_editor.as_ref().context("No single native_editor configured")?;
    let mut cmd = Command::new(&ed.herdr);
    cmd.current_dir(&config.workdir);
    if let Some(session) = &config.herdr_session { cmd.args(["--session", session]); }
    cmd.args(["status", "server", "--json"]);
    for (name, _) in env::vars_os() {
        if name.to_str().is_some_and(identity_variable) { cmd.env_remove(name); }
    }
    let receiver = Receiver { exe: &ed.herdr, session: config.herdr_session.as_deref(), socket: Some(&ed.herdr_socket) };
    ensure!(read_herdr_status(receiver, cmd).await?.running,
        "Selected Herdr is not serving the configured receiver; nothing adopted or replaced");
    single_descriptor(config, receiver).await
}

async fn single_descriptor(config: &LaunchConfig, receiver: Receiver<'_>) -> Result<NormalSource> {
    let ed = config.native_editor.as_ref().context("No single native_editor configured")?;
    let launch = config.native_launch.as_ref().context("No native_launch configured")?;
    let installed = launch.selection(receiver.session)?;
    let normal = verified_descriptor(receiver, &launch.herdr_sha256, |pid| {
        let bytes = fs::read(format!("/proc/{pid}/environ"))?;
        if let Some(home) = config.installation_home() {
            ensure!(process_env(&bytes, "XDG_CONFIG_HOME")? == Some(home.as_os_str().as_bytes())
                && process_env(&bytes, "HERDR_CONFIG_PATH")?.is_none(), "Receiver configuration root differs from installation");
        }
        if installed.is_some() {
            ensure!(process_env(&bytes, "TRACKR_OMP_BIN")? == Some(ed.omp.as_os_str().as_bytes()),
                "Installation receiver has a different real OMP selection");
        }
        for (key, path) in [(crate::native_launch::SOCKET, &launch.broker_socket), (PRIVATE_OMP, &ed.omp)] {
            ensure!(process_env(&bytes, key)? == Some(path.as_os_str().as_bytes()),
                "The running Herdr instance has a different {key}. Trackr won't reuse or change it");
        }
        Ok(())
    }).await?;
    let mut source = NormalSource::new(normal);
    source.installation = installed.map(|(name, pin)| InstalledClient::new(name, &ed.omp, pin));
    Ok(source)
}

async fn verify_backend_socket(socket: &Path, backend: &Path, pid: u32) -> Result<()> {
    let (_dir, target) = crate::context_client::trusted_local_target(socket)?;
    let info = fs::symlink_metadata(&target)?;
    ensure!(info.file_type().is_socket() && info.uid() == unsafe { libc::geteuid() } && info.mode() & 0o777 == 0o600,
        "Configured backend socket is not a private login-owned listener: {}", socket.display());
    peer_executable(&target, backend, Some(pid)).await.context("Verify configured backend listener")?;
    Ok(())
}

fn verify_completion_profile(config: &LaunchConfig, pid: u32) -> Result<()> {
    let bytes = fs::read(format!("/proc/{pid}/environ"))?;
    ensure!(process_env(&bytes, MCP_APPROVALS_ENV)? == config.mcp_approvals.as_deref().map(|p| p.as_os_str().as_bytes()),
        "Owned backend did not load the configured workspace MCP approvals; refusing reuse");
    let path = config.completion_checks.as_deref();
    let digest = path.map(crate::completion_checks::manifest_sha256).transpose()?;
    verify_completion_binding(&bytes, path, digest.as_deref())
}

fn verify_completion_binding(env: &[u8], path: Option<&Path>, digest: Option<&str>) -> Result<()> {
    ensure!(process_env(env, CHECKS_PATH_ENV)? == path.map(|p| p.as_os_str().as_bytes())
        && process_env(env, CHECKS_DIGEST_ENV)? == digest.map(str::as_bytes),
        "Owned backend did not load the configured completion-check manifest; refusing reuse");
    Ok(())
}

fn verify_backend_env(config_path: &Path, config: &LaunchConfig, sources: Option<&str>, omp: &Path, pid: u32) -> Result<()> {
    let editor = config.editor().context("Missing configured native editor")?;
    let (herdr, socket) = config.source_coexistence.as_ref().map_or((&editor.herdr, &editor.herdr_socket),
        |pair| (&pair.legacy.herdr, &pair.legacy.herdr_socket));
    let command = fs::read(format!("/proc/{pid}/cmdline"))?;
    let listen = config.listen.to_string();
    let extension = crate::install::extension_state_path(config_path);
    for (flag, expected) in [
        ("--database", path_text(&config.database)?), ("--listen", &listen),
        ("--workdir", path_text(&config.workdir)?), ("--save-directory", path_text(&config.save_directory)?),
        ("--extension-state", path_text(&extension)?),
    ] {
        let mut args = command.split(|&b| b == 0);
        ensure!(args.any(|a| a == flag.as_bytes()) && args.next() == Some(expected.as_bytes())
            && !args.any(|a| a == flag.as_bytes()), "Owned backend arguments disagree with launch config: {flag}");
    }
    let bytes = fs::read(format!("/proc/{pid}/environ"))?;
    if let Some(home) = config.installation_home() {
        ensure!(process_env(&bytes, "XDG_CONFIG_HOME")? == Some(home.as_os_str().as_bytes())
            && process_env(&bytes, "HERDR_CONFIG_PATH")?.is_none(), "Backend configuration root differs from installation");
    }
    let origin = format!("http://{}", config.listen);
    for (key, expected) in [
        ("HERDR_ENV", Some("1")), ("HERDR_SOCKET_PATH", Some(path_text(socket)?)),
        ("HERDR_BIN", Some(path_text(herdr)?)), ("TRACKR_OMP_BIN", Some(path_text(omp)?)),
        (crate::context_client::TRUSTED_LOCAL_SOCKET, Some(path_text(&editor.owner_socket)?)),
        ("TASK_TRACKER_API_URL", Some(origin.as_str())), ("TASK_TRACKER_PROJECT_ID", None),
        (SOURCES_ENV, sources),
        (PRIVATE_OMP, config.source_coexistence.as_ref().map(|c| path_text(&c.native_editor.omp)).transpose()?),
        (crate::native_launch::SOCKET, config.broker().map(|(s, _)| path_text(s)).transpose()?),
        (crate::native_launch::MODEL, config.broker().map(|(_, m)| m)),
    ] {
        ensure!(process_env(&bytes, key)? == expected.map(str::as_bytes),
            "Owned backend environment disagrees with the launch configuration: {key}; refusing reuse");
    }
    Ok(())
}

/// Read-only normal installation preflight; never start a service, enroll a DB or adopt a pane.
pub async fn check_source(path: &Path, pid: Option<u32>) -> Result<String> {
    let config = LaunchConfig::load(path)?;
    let launch = config.native_launch.as_ref().context("check-source requires native_launch")?;
    validate_config(path, &config, LaunchMode::BackendOnly).await?;
    let witness = serde_json::to_string(&running_single(path, &config).await?)?;
    if let Some(pid) = pid {
        let ed = config.native_editor.as_ref().context("Missing single native_editor")?;
        verify_backend_socket(&ed.owner_socket, &config.backend, pid).await?;
        verify_backend_socket(&launch.broker_socket, &config.backend, pid).await?;
        verify_http_listener(pid, config.listen)?;
        verify_backend_env(path, &config, Some(&witness), &ed.omp, pid)?;
    }
    Ok(witness)
}

async fn running_single(path: &Path, config: &LaunchConfig) -> Result<NormalSource> {
    if config.native_launch.as_ref().is_some_and(|l| l.client.is_some()) {
        let runtime = Runtime::prepare(config, LaunchMode::BackendOnly).await?;
        runtime.installation_receiver(&Units::for_config(path, config)?, ReceiverStart::Never).await
    } else {
        single_witness(config).await
    }
}

enum ReceiverStart {
    Never,
    Vacant,
    RestoreLayout,
}

/// The terminal may restore a stopped layout, but cannot grant Trackr authority
/// over a new receiver. Backend re-attestation remains a separate operation.
pub async fn open_herdr(path: &Path, restore_layout: bool) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let _lock = LaunchLock::acquire(path).await?;
    let config = LaunchConfig::load(path)?;
    ensure!(config.native_launch.as_ref().is_some_and(|l| l.client == Some(NativeClient::Installation)),
        "open-herdr requires an explicitly selected installation client");
    validate_config(path, &config, LaunchMode::BackendOnly).await?;
    let runtime = Runtime::prepare(&config, LaunchMode::BackendOnly).await?;
    let start = if restore_layout { ReceiverStart::RestoreLayout } else { ReceiverStart::Never };
    let source = runtime.installation_receiver(&Units::for_config(path, &config)?, start).await?;
    let installed = source.installation.context("Missing installed receiver witness")?;
    let binary = crate::context_client::open_native_file(&source.normal.herdr, libc::O_RDONLY)?;
    let exe = PathBuf::from(format!("/proc/self/fd/{}", binary.as_raw_fd()));
    require_digest(&exe, &source.normal.sha256)?;
    let socket = Path::new(&source.normal.endpoint).with_file_name("herdr-client.sock");
    let (inode, target, peer) = pinned_renderer(&socket, &exe, &source.normal.incarnation).await?;

    let mut command = std::process::Command::new(exe);
    for (key, _) in env::vars_os() {
        if key.to_str().is_some_and(|name| name != "HERDR_ENV" && (identity_variable(name) || name.starts_with("TRACKR_"))) {
            command.env_remove(key);
        }
    }
    // Use the installation's config and state locations for the native UI and
    // its logs, even when open-herdr was invoked from an ordinary login shell.
    let bytes = fs::read(format!("/proc/{}/environ", peer.pid))?;
    ensure!(peer.alive(), "Installation receiver changed while opening the renderer");
    for name in ["HOME", "HERDR_CONFIG_PATH", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
        if let Some(value) = process_env(&bytes, name)? {
            command.env(name, std::ffi::OsStr::from_bytes(value));
        } else {
            command.env_remove(name);
        }
    }
    // A CLI --session selector takes precedence over HERDR_CLIENT_SOCKET_PATH.
    // Supply the same name as an environment selector so the native `client`
    // reopens the authenticated socket *inode*, not a replaceable pathname.
    command.current_dir(&config.workdir).arg0(&source.normal.herdr).arg("client")
        .env("HERDR_SESSION", installed.session).env("HERDR_CLIENT_SOCKET_PATH", target);
    if unsafe { libc::fcntl(inode.as_raw_fd(), libc::F_SETFD, 0) } == -1 {
        return Err(io::Error::last_os_error()).context("Cannot pass the authenticated renderer to Herdr");
    }
    Err(command.exec()).context("Cannot open the installation's native Herdr client")
}

async fn pinned_renderer(path: &Path, executable: &Path, birth: &str) -> Result<(File, PathBuf, ProcessIdentity)> {
    canonical_native_path(path)?;
    let inode = crate::context_client::open_native_file(path, libc::O_PATH)?;
    let meta = inode.metadata()?;
    ensure!(meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "Installation renderer must be a private login-owned native listener");
    let target = PathBuf::from(format!("/proc/self/fd/{}", inode.as_raw_fd()));
    let peer = peer_executable(&target, executable, None).await?;
    ensure!(peer.incarnation().as_deref() == Some(birth),
        "Renderer is not served by the qualified installation receiver");
    Ok((inode, target, peer))
}

/// Read-only qualification, not an activation permit. The launcher and backend
/// recheck the relevant state when they actually acquire ownership.
pub async fn check_paired_runtime(
    path: &Path, herdr_sha256: &str, omp_sha256: &str, legacy_birth: &str, private_birth: Option<&str>,
    candidate_backend: Option<&Path>,
) -> Result<String> {
    let mut config = LaunchConfig::load(path)?;
    if let Some(backend) = candidate_backend {
        canonical_native_path(backend)?;
        let meta = fs::metadata(backend)?;
        ensure!(meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
            "You must own the candidate backend, and other users must not have write access");
        config.backend = backend.into();
    }
    let pair = config.source_coexistence.as_ref().context("check-paired-runtime requires source_coexistence")?;
    ensure!(herdr_sha256 == pair.private_herdr_sha256 && Some(omp_sha256) == pair.private_omp_sha256.as_deref(),
        "The supplied Herdr or OMP hash doesn't match the installed private runtime");
    validate_config(path, &config, LaunchMode::BackendOnly).await?;
    let ed = &pair.native_editor;
    let primary = Receiver { exe: &pair.legacy.herdr, session: config.herdr_session.as_deref(), socket: Some(&pair.legacy.herdr_socket) };
    let private = Receiver { exe: &ed.herdr, session: Some(&pair.private_session), socket: Some(&ed.herdr_socket) };
    let probe = |receiver: Receiver<'_>, args: &[&str]| {
        let mut cmd = Command::new(receiver.exe);
        cmd.current_dir(&config.workdir);
        for (key, _) in env::vars_os() {
            if key.to_str().is_some_and(identity_variable) { cmd.env_remove(key); }
        }
        if let Some(session) = receiver.session { cmd.args(["--session", session]); }
        cmd.args(args);
        cmd
    };
    let status = ["status", "server", "--json"];
    ensure!(read_herdr_status(primary, probe(primary, &status)).await?.running, "The original legacy receiver isn't running");
    let legacy = verified_descriptor(primary, &pair.legacy.sha256, |_| Ok(())).await?;
    ensure!(legacy.incarnation == legacy_birth, "The running legacy receiver doesn't match --legacy-incarnation");
    check_guarded_schema(probe(private, &["api", "schema", "--json"])).await?;
    let running = read_herdr_status(private, probe(private, &status)).await?.running;
    ensure!(running == private_birth.is_some(), "The private receiver must be running if you supply --private-incarnation and stopped if you omit it");
    let private_editor = if let Some(birth) = private_birth {
        let descriptor = verified_descriptor(private, herdr_sha256, |pid| verify_paired_receiver(pid, pair)).await?;
        ensure!(descriptor.incarnation == birth && descriptor.incarnation != legacy.incarnation,
            "The private receiver must match --private-incarnation and be distinct from the legacy receiver");
        Some(descriptor)
    } else {
        vacant_session(&ed.herdr_socket, SessionUse::Inspect)?;
        None
    };
    pair.check_transition(&config.database, &legacy, private_birth, true)?;
    #[derive(Serialize)]
    struct Qualification { version: u8, legacy: SourceDescriptor, private_editor: Option<SourceDescriptor> }
    Ok(serde_json::to_string(&Qualification { version: 1, legacy, private_editor })?)
}

/// Called only by the explicit offline recovery command while it owns both DB locks.
/// No native server startup or CLI discovery; neither DB rows nor ambient env select a peer.
pub async fn reattest_cold_legacy(path: &Path, config: &LaunchConfig) -> Result<usize> {
    let _lock = LaunchLock::acquire(path).await?;
    ensure!(serde_json::to_vec(config)? == serde_json::to_vec(&LaunchConfig::load(path)?)?,
        "Launch configuration changed while waiting for ownership");
    ensure!(env::var_os(SOURCES_ENV).is_none() && unsafe { libc::geteuid() } != 0,
        "Use the installation login outside any inherited source registry");
    let pair = config.source_coexistence.as_ref().context("Cold recovery requires an explicitly paired profile")?;
    validate_config(path, config, LaunchMode::BackendOnly).await?;
    let receiver = Receiver { exe: &pair.legacy.herdr, session: config.herdr_session.as_deref(),
        socket: Some(&pair.legacy.herdr_socket) };
    let peer = verified_descriptor(receiver, &pair.legacy.sha256, |_| Ok(())).await?;
    let pinned = crate::herdr::Herdr::new(config.workdir.clone()).pinned(peer.endpoint.clone(), peer.incarnation.clone());
    let mut connection = pinned.binding_connection().await?;
    let snapshot = connection.request("workspace.list", serde_json::json!({})).await?;
    // A changed path/ELF must not inherit the login/process witness of that socket.
    ensure!(verified_descriptor(receiver, &pair.legacy.sha256, |_| Ok(())).await?.incarnation == peer.incarnation,
        "Stock receiver changed during workspace observation");
    Ok(crate::project_binding::reattest_cold(&config.database, &peer.endpoint, &peer.incarnation, &snapshot)?)
}

fn open_layout_backup(path: &Path) -> Result<File> {
    canonical_native_path(path)?;
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.uid()==unsafe {libc::geteuid()} && meta.mode() & 0o077 == 0 && meta.nlink()==1,
        "The pre-restart session backup must be a private regular file you own, with a single link");
    Ok(file)
}

/// The caller holds both DB locks. Normal cold re-attestation never starts a
/// service. Explicit crash recovery may restore the layout, never an agent.
pub async fn reattest_cold_installation(path: &Path, config: &LaunchConfig, retired: Option<&str>, backup: Option<&Path>) -> Result<usize> {
    let _lock = LaunchLock::acquire(path).await?;
    ensure!(serde_json::to_vec(config)? == serde_json::to_vec(&LaunchConfig::load(path)?)?,
        "Launch configuration changed while waiting for ownership");
    ensure!(env::var_os(SOURCES_ENV).is_none() && unsafe { libc::geteuid() } != 0,
        "Use the installation login outside any inherited source registry");
    let launch = config.native_launch.as_ref().filter(|l| l.client == Some(NativeClient::Installation))
        .context("Cold recovery requires an explicitly selected named installation client")?;
    let editor = config.native_editor.as_ref().context("Missing installation native_editor")?;
    prepare_socket(&editor.owner_socket)?;
    prepare_socket(&launch.broker_socket)?;
    validate_config(path, config, LaunchMode::BackendOnly).await?;
    let mut saved = None;
    if let Some(backup) = backup {
        let layout: serde_json::Value = serde_json::from_reader(io::BufReader::new(open_layout_backup(backup)?))?;
        ensure!(layout["workspaces"].as_array().is_some_and(|ws| !ws.is_empty()), "No saved layout");
        let old = retired.context("Crash recovery requires the exact retired receiver")?;
        let session = config.herdr_session.as_deref().context("Missing named session")?;
        let socket = &editor.herdr_socket;
        let db = rusqlite::Connection::open_with_flags(&config.database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        crate::project_binding::check_idle_crash(&db, session, path_text(socket)?, old)?;
        drop(db);
        let runtime = Runtime::prepare(config, LaunchMode::BackendOnly).await?;
        let units = Units::for_config(path, config)?;
        ensure!(runtime.state(&units.backend, &units.description).await?.is_none(), "Cannot restore the layout while the backend service is present");
        let receiver = runtime.primary();
        if !runtime.herdr_status(receiver).await?.running {
            ensure!(runtime.state(&units.herdr, &units.description).await?.is_none(), "Cannot restore the layout while the receiver service is present");
            let (file, bytes) = runtime.saved_layout(receiver).await?;
            ensure!(fs::metadata(&file)?.ino()!=fs::metadata(backup)?.ino()
                && serde_json::from_slice::<serde_json::Value>(&bytes)? == layout,
                "Saved layout differs from pre-restart backup");
            runtime.start(&units.herdr, &units.description, receiver.exe,
                &["--session".into(), session.into(), "server".into()], None, false).await?;
            runtime.wait_for_installation(&units, receiver).await?;
        }
        saved = Some(layout);
    }
    let source = running_single(path, config).await?;
    let runtime = Runtime::prepare(config, LaunchMode::BackendOnly).await?;
    runtime.reattest_receiver(&Units::for_config(path, config)?, &source, retired, saved.as_ref()).await
}

// An interrupted reboot can leave the client usable before Trackr starts.
// An OMP pane is not an owner grant. The executor checks live journal inodes
// again before resuming each retained conversation.
fn check_recovery_panes(panes: &serde_json::Value, reboot: bool) -> Result<()> {
    let rows = panes["panes"].as_array().filter(|rows| !rows.is_empty())
        .context("Missing Herdr pane inventory during cold recovery")?;
    for pane in rows {
        ensure!(pane["launch_pending"] != true, "A Herdr agent is still starting");
        if pane["agent"].is_null() { continue; }
        let session = &pane["agent_session"];
        ensure!(reboot && pane["agent"] == "omp"
            && pane["occupancy_id"].as_str().is_some_and(|s| uuid::Uuid::parse_str(s).is_ok_and(|id| !id.is_nil()))
            && session["source"] == "herdr:omp" && session["kind"] == "path"
            && session["value"].as_str().is_some_and(|s| Path::new(s).is_absolute()),
            "Cannot verify a live agent during cold recovery (pane {})", pane["pane_id"]);
    }
    Ok(())
}

impl Runtime {
    async fn reattest_receiver(&self, units: &Units, source: &NormalSource, retired: Option<&str>, saved: Option<&serde_json::Value>) -> Result<usize> {
        let peer = &source.normal;
        let installed = source.installation.as_ref().context("Missing installed receiver witness")?;
        let pinned = crate::herdr::Herdr::new(self.config.workdir.clone()).pinned(peer.endpoint.clone(), peer.incarnation.clone());
        let snapshot = pinned.binding_connection().await?.request("workspace.list", serde_json::json!({})).await?;
        let panes = pinned.binding_connection().await?.request("pane.list", serde_json::json!({})).await?;
        let reboot = saved.is_some() && retired.zip(peer.incarnation.split_once(':'))
            .is_some_and(|(old, (boot, _))| crate::native_sources::old_birth(old, boot).is_some());
        check_recovery_panes(&panes, reboot)?;
        let owned = self.state(&units.herdr, &units.description).await?
            .and_then(|s| s.identity()).and_then(|p| p.incarnation());
        ensure!(owned.as_ref() == Some(&peer.incarnation)
            && single_descriptor(&self.config, self.primary()).await?.normal.incarnation == peer.incarnation,
            "Installation receiver changed during workspace observation");
        Ok(crate::project_binding::reattest_cold_installation(
            &self.config.database, &installed.session, &peer.endpoint, &peer.incarnation, &snapshot, retired, saved)?)
    }
}

// Healthy HTTP plus a valid owner listener is not enough: a different process can
// occupy the configured TCP port while a stale unit is still alive.
fn verify_http_listener(pid: u32, address: SocketAddr) -> Result<()> {
    let SocketAddr::V4(addr) = address else { bail!("Expected loopback IPv4 listener") };
    let local = format!("{:08X}:{:04X}", u32::from_ne_bytes(addr.ip().octets()), addr.port());
    let sockets = fs::read_to_string(format!("/proc/{pid}/net/tcp"))?;
    let mut listening = sockets.lines().filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        (fields.nth(1)? == local && fields.nth(1)? == "0A").then(|| fields.nth(5)).flatten()
    });
    let inode = listening.next().context("Owned backend does not have the configured HTTP listener")?;
    ensure!(listening.next().is_none(), "Multiple processes share the configured HTTP listener");
    let target = PathBuf::from(format!("socket:[{inode}]"));
    let owned = fs::read_dir(format!("/proc/{pid}/fd"))?.filter_map(Result::ok)
        .any(|fd| fs::read_link(fd.path()).is_ok_and(|p| p == target));
    ensure!(owned, "Configured HTTP listener belongs to another process");
    Ok(())
}

fn guarded_editor_schema(schema: &serde_json::Value) -> bool {
    let params = |method: &str| {
        let variants = schema.pointer("/schemas/request/oneOf")?.as_array()?;
        let request = variants.iter().find(|r| r.pointer("/properties/method/const").and_then(|v| v.as_str()) == Some(method))?;
        let reference = request.pointer("/properties/params/$ref")?.as_str()?.strip_prefix('#')?;
        schema.pointer(reference)
    };
    let requires = |v: &serde_json::Value, names: &[&str]| v["required"].as_array().is_some_and(|fields|
        names.iter().all(|n| fields.iter().any(|f| f.as_str() == Some(*n))));
    params("pane.close_if_idle").is_some_and(|v| requires(v,
        &["pane_id", "expected_terminal_id", "expected_shell_pid", "expected_shell_start_ticks"]))
        && params("agent.compare_and_mutate").and_then(|v| v["oneOf"].as_array()).is_some_and(|variants|
            ["focus", "close", "rename"].iter().all(|action| variants.iter().any(|v|
                v.pointer("/properties/action/const").and_then(|v| v.as_str()) == Some(*action)
                    && requires(v, &["pane_id", "expected_name", "expected_occupancy_id"]))))
        && ["/schemas/success_response/$defs/PaneInfo/properties/occupancy_id",
            "/schemas/success_response/$defs/AgentInfo/properties/occupancy_id"].iter().all(|key| schema.pointer(key).is_some())
}

async fn check_guarded_schema(command: Command) -> Result<()> {
    let schema = checked_cli(command).await?;
    ensure!(guarded_editor_schema(&serde_json::from_slice(&schema)?),
        "Configured private Herdr lacks the guarded occupancy and idle-close protocol");
    Ok(())
}

// A saved session is not a vacant slot. Only restore the installation's own
// workspace identities; never infer a match from a label or socket alone.
fn saved_receiver(db: &rusqlite::Connection, endpoint: &str, bytes: &[u8]) -> Result<String> {
    let layout = std::str::from_utf8(bytes)?;
    let previous: Option<String> = db.query_row(
        "WITH saved AS (SELECT value AS w FROM json_each(?1,'$.workspaces'))
         SELECT min(incarnation) FROM project_workspace_bindings b
         WHERE endpoint=?2 AND binding->>'$.status' IN ('disconnected','ready')
           AND binding->>'$.server_incarnation'=incarnation AND binding->>'$.endpoint'=endpoint
           AND EXISTS(SELECT 1 FROM saved WHERE w->>'$.durable_id'=binding->>'$.durable_id'
               AND w->>'$.id'=workspace_id AND w->>'$.identity_cwd'=binding->>'$.cwd'
               AND w->>'$.custom_name'=binding->>'$.observed_name')
         HAVING count(DISTINCT incarnation)=1 AND count(*)=(SELECT count(*) FROM project_workspace_bindings)
            AND count(*)=json_array_length(?1,'$.workspaces')
            AND count(*)=(SELECT count(DISTINCT w->>'$.durable_id') FROM saved)
            AND NOT EXISTS(SELECT 1 FROM maintenance WHERE operation_id IS NOT NULL)
            AND NOT EXISTS(SELECT 1 FROM project_workspace_operations WHERE state!='completed')",
        [layout, endpoint], |row| row.get(0),
    ).map_err(|e| anyhow::Error::from(e).context("Cannot establish a complete saved workspace match; nothing started"))?;
    previous.context("Missing prior installation receiver")
}

enum SessionUse {
    Inspect,
    Start,
}

fn vacant_session(socket: &Path, usage: SessionUse) -> Result<()> {
    canonical_native_path(socket)?;
    let dir = socket.parent().context("Missing private session directory")?;
    match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(mut entries) => {
            let meta = fs::metadata(dir)?;
            ensure!(meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
                "The private session directory must be owned by you and not writable by others");
            let Some(entry) = entries.next().transpose()? else { return Ok(()); };
            ensure!(matches!(usage, SessionUse::Start) && entry.path() == socket && entries.next().transpose()?.is_none(),
                "The private session directory is not empty; Trackr won't replace it");
            prepare_socket(socket)
        }
        Err(e) => Err(e.into()),
    }
}

fn vacant(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => bail!("Configured path is already occupied; nothing was removed: {}", path.display()),
        Err(e) => Err(e.into()),
    }
}

fn prepare_socket(path: &Path) -> Result<()> {
    let inode = match crate::context_client::open_native_file(path, libc::O_PATH) {
        Ok(inode) => inode,
        Err(e) if e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => return Ok(()),
        Err(e) => return Err(e),
    };
    let meta = inode.metadata()?;
    ensure!(meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() },
        "Configured socket path is already occupied; nothing was removed: {}", path.display());

    // Linux rejects a datagram connect to a bound stream with EPROTOTYPE,
    // even before listen(). It never enters or waits on the accept queue.
    // Probe the pinned inode, not a possible replacement at the same path.
    let probe = std::os::unix::net::UnixDatagram::unbound()?;
    probe.set_nonblocking(true)?;
    match probe.connect(format!("/proc/self/fd/{}", inode.as_raw_fd())) {
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {}
        Err(e) if e.raw_os_error() != Some(libc::EPROTOTYPE) =>
            return Err(e).with_context(|| format!("Cannot verify configured socket is stale; nothing was removed: {}", path.display())),
        _ => bail!("Configured socket is still bound; nothing was removed: {}", path.display()),
    }
    let current = fs::symlink_metadata(path)?;
    ensure!(current.dev() == meta.dev() && current.ino() == meta.ino() && current.uid() == meta.uid(),
        "Configured socket changed during stale-socket check; nothing was removed: {}", path.display());
    fs::remove_file(path)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchMode {
    Desktop,
    BackendOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceStart<'a> {
    Normal,
    LegacyRollback { legacy: &'a str },
    Existing { legacy: &'a str, private: &'a str },
    EnrollVacant { legacy: &'a str, witness: &'a Path, rollback_history_from_selection: Option<&'a Path> },
}

/// Derive service identity from the canonical (or not-yet-created, normalized) config path.
pub(crate) fn service_identity(config_path: &Path) -> (String, String) {
    let identity = format!("{:x}", Sha256::digest(config_path.as_os_str().as_bytes()));
    let prefix = format!("herdr-trackr-{}", &identity[..16]);
    (identity, prefix)
}

struct WorkspaceOrigin<'a> {
    socket: &'a Path,
    workspace: &'a str,
    pane: &'a str,
}

pub async fn launch_desktop(path: &Path) -> Result<()> {
    let config = LaunchConfig::load(path)?;
    if config.installation_home().is_none() || env::var_os("HERDR_ENV").as_deref() != Some(OsStr::new("1")) {
        return launch(path, LaunchMode::Desktop, SourceStart::Normal).await;
    }
    let socket = env::var_os("HERDR_SOCKET_PATH").context("This Herdr pane has no source socket")?;
    let workspace = env::var_os("HERDR_WORKSPACE_ID").context("This Herdr pane has no workspace selector")?;
    let pane = env::var_os("HERDR_PANE_ID").context("This Herdr pane has no pane selector")?;
    // A receiver may be in a private user namespace. The local user manager
    // runs the ordinary launcher where it can authenticate the host backend.
    // Only selectors cross the boundary, not pane environment or credentials.
    let mut command = Command::new("systemd-run");
    command.args(["--user", "--quiet", "--collect", "--wait", "--pipe", "--service-type=exec",
        "--expand-environment=no", "--"])
        .arg(env::current_exe()?).arg("--config").arg(path).arg("open-workspace")
        .arg("--socket").arg(socket).arg("--workspace").arg(workspace).arg("--pane").arg(pane)
        .kill_on_drop(true);
    let status = timeout(Duration::from_secs(126), command.status()).await
        .context("The host Trackr launcher did not finish")??;
    ensure!(status.success(), "Could not open the originating Herdr workspace");
    Ok(())
}

pub async fn open_workspace(path: &Path, socket: &Path, workspace: &str, pane: &str) -> Result<()> {
    launch_inner_locked(path, LaunchMode::Desktop, SourceStart::Normal,
        Some(WorkspaceOrigin { socket, workspace, pane })).await
}

/// Start only missing, launcher-owned services. Reusing an HTTP backend performs
/// read-only identity checks; the launcher never changes tasks or queue playback.
pub async fn launch(config_path: &Path, mode: LaunchMode, sources: SourceStart<'_>) -> Result<()> {
    launch_inner_locked(config_path, mode, sources, None).await
}

async fn launch_inner_locked(
    config_path: &Path, mode: LaunchMode, sources: SourceStart<'_>, origin: Option<WorkspaceOrigin<'_>>,
) -> Result<()> {
    let config_path = config_path
        .canonicalize()
        .context("Cannot resolve launcher configuration")?;
    // A request queued during cutover must load the settings actually installed
    // when it wins the lock, not the profile from before the transition.
    let _lock = LaunchLock::acquire(&config_path).await?;
    let config = LaunchConfig::load(&config_path)?;
    if let Some(origin) = &origin {
        ensure!(config.installation_home().is_some() &&
            config.native_editor.as_ref().is_some_and(|e| e.herdr_socket == origin.socket),
            "This Herdr pane is not on the configured named installation");
    }
    match sources {
        SourceStart::Normal => {}
        SourceStart::LegacyRollback { .. } => ensure!(config.editor().is_none(),
            "Legacy rollback requires the original unprofiled launch configuration"),
        _ => ensure!(config.source_coexistence.is_some(), "Source incarnation witnesses require source_coexistence"),
    }
    validate_config(&config_path, &config, mode).await?;
    let units = Units::for_config(&config_path, &config)?;
    timeout(Duration::from_secs(120), launch_inner(&config_path, &config, &units, mode, sources, origin))
        .await
        .with_context(|| format!(
            "Trackr took longer than 120 seconds to launch. Services may still be starting. You can safely retry or check their status with systemctl --user status {} {} {}",
            units.backend, units.dashboard, units.herdr
        ))?
}

pub async fn validate_config(config_path: &Path, config: &LaunchConfig, mode: LaunchMode) -> Result<()> {
    ensure!(
        config_path.is_absolute() && config_path.is_file(),
        "The launcher config must be an absolute, existing file"
    );
    executable(&config.backend).context(
        "Invalid backend binary; reinstall Trackr or correct backend in the launch config",
    )?;
    if mode == LaunchMode::Desktop {
        executable(&config.dashboard).context("Invalid dashboard binary; reinstall Trackr or correct dashboard in the launch config")?;
    }
    ensure!(
        config.workdir.is_absolute() && config.workdir.is_dir(),
        "workdir must be an absolute, existing directory"
    );
    ensure!(
        config.database.is_absolute() && config.database.file_name().is_some(),
        "database must be an absolute SQLite file path"
    );
    ensure!(
        !config.database.exists() || config.database.is_file(),
        "database must point to a regular file, not a directory or another type of object"
    );
    ensure!(
        config.save_directory.is_absolute(),
        "save_directory must be an absolute directory; run herdr-trackr-launch install to migrate older configurations"
    );
    ensure!(
        config.listen.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST) && config.listen.port() != 0,
        "listen must use 127.0.0.1 and a nonzero port; the native dashboard currently supports only this loopback address"
    );
    if let Some(session) = &config.herdr_session {
        ensure!(
            session_name(session),
            "herdr_session must be a nonempty session name containing only letters, digits, '-' and '_', without a leading '-'"
        );
    }
    ensure!(config.native_editor.is_none() || config.source_coexistence.is_none(),
        "Specify only one of native_editor and source_coexistence");
    if let Some(coexistence) = &config.source_coexistence {
        coexistence.validate(config.herdr_session.as_deref())?;
    }
    if let Some(editor) = config.editor() {
        executable(Path::new(EDITOR_EXEC[0])).context("Editor launch requires util-linux setpriv")?;
        editor.validate(config_path)?;
    }
    if let Some(path) = &config.mcp_approvals {
        canonical_native_path(path)?;
        path_text(path)?;
    }
    if let Some(path) = &config.completion_checks {
        canonical_native_path(path)?;
        path_text(path)?;
        crate::completion_checks::manifest_sha256(path)?;
        let mut cmd = Command::new(&config.backend);
        cmd.arg("--completion-check-contract").env_clear();
        ensure!(checked_cli(cmd).await.context("Backend cannot enforce completion checks")?
            == b"trackr.completion_check/1\n", "Unexpected completion-check protocol");
    }
    if let Some(launch) = &config.native_launch {
        launch.validate(config)?;
        let mut cmd = Command::new(&config.backend);
        let (flag, protocol) = if launch.client.is_some() {
            ("--installation-client-contract", b"trackr.installation_client/1\n".as_slice())
        } else { ("--normal-native-contract", b"trackr.normal_native/1\n".as_slice()) };
        cmd.arg(flag).env_clear();
        ensure!(checked_cli(cmd).await.context("Backend does not support the configured single receiver")?
            == protocol, "Unexpected single-receiver launch protocol");
    }
    if config.source_coexistence.as_ref().is_some_and(|c| c.private_omp_sha256.is_some()) {
        let mut cmd = Command::new(&config.backend);
        cmd.arg("--paired-runtime-contract").env_clear();
        ensure!(checked_cli(cmd).await.context("Backend does not support a staged private pair")?
            == b"trackr.paired_runtime/1\n", "Unexpected paired runtime protocol");
    }
    ensure!(
        !config.title.trim().is_empty() && !config.title.chars().any(char::is_control),
        "title must be nonempty and contain no control characters"
    );
    for path in [
        &config.backend,
        &config.dashboard,
        &config.database,
        &config.workdir,
        &config.save_directory,
    ] {
        path_text(path)?;
    }
    if config.source_coexistence.is_some() {
        // First enrollment may still have a single-source DB. An older executable
        // ignoring the environment must not open it even once.
        let mut cmd = Command::new(&config.backend);
        cmd.arg("--native-source-contract").env_clear();
        ensure!(checked_cli(cmd).await.context("Backend does not implement the coexistence launch protocol")?
            == b"trackr.native_sources/1\n", "Unexpected backend native source contract");
    }
    Ok(())
}

fn executable(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute(),
        "Executable path must be absolute: {}",
        path.display()
    );
    let metadata =
        fs::metadata(path).with_context(|| format!("Executable not found: {}", path.display()))?;
    ensure!(
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        "Not an executable file: {}",
        path.display()
    );
    Ok(())
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str().context("Launcher paths must be valid UTF-8")
}

/// Create a private save directory without following a final-component symlink.
/// An existing non-private directory is rejected rather than changing permissions
/// on an arbitrary user-selected directory.
pub fn prepare_save_directory(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute(),
        "Save directory must be absolute: {}",
        path.display()
    );
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("Create save directory {}", path.display()))?;
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| {
            format!(
                "Open save directory {} without following symlinks",
                path.display()
            )
        })?;
    let metadata = directory.metadata()?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o077 == 0,
        "Save directory must be owned by this user and private (mode 0700): {}",
        path.display()
    );
    Ok(())
}

/// Both the DB inode and its stable sidecar are held for the duration of backend
/// ownership. A staged cold birth borrows this same exclusion (without creating
/// anything), until it has witnessed the receiver it started.
pub struct DatabaseLock {
    database: File,
    _sidecar: File,
}

impl DatabaseLock {
    pub fn acquire(database: &Path) -> Result<Self> {
        Self::open(database, true)
    }

    pub fn database_file(&self) -> &File { &self.database }

    fn open(path: &Path, create: bool) -> Result<Self> {
        let lock = |path: &Path| -> Result<File> {
            let file = OpenOptions::new().create(create).read(true).write(true).mode(0o600)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
                .with_context(|| format!("Open database ownership file without following symlinks: {}", path.display()))?;
            let meta = file.metadata()?;
            ensure!(meta.is_file() && meta.uid() == unsafe { libc::geteuid() }
                && meta.mode() & 0o077 == 0 && meta.nlink() == 1,
                "Database and .lock must be user-owned, singly linked regular files with no group/other permissions (use mode 0600): {}",
                path.display());
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::WouldBlock { bail!("Another Trackr backend owns this database"); }
                return Err(error).context("Lock backend database ownership");
            }
            Ok(file)
        };
        let database = lock(path)?;
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(".lock");
        Ok(Self { database, _sidecar: lock(Path::new(&sidecar))? })
    }
}

#[cfg(test)]
#[test]
fn staged_birth_neither_creates_a_database_nor_bypasses_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.sqlite");
    assert!(DatabaseLock::open(&path, false).is_err());
    assert!(!path.exists());
    let owner = DatabaseLock::acquire(&path).unwrap();
    assert!(DatabaseLock::open(&path, false).is_err());
    drop(owner);
    let birth = DatabaseLock::open(&path, false).unwrap();
    assert!(DatabaseLock::acquire(&path).is_err());
    drop(birth);
    DatabaseLock::acquire(&path).unwrap();
}

struct LaunchLock(File);

impl LaunchLock {
    async fn acquire(config_path: &Path) -> Result<Self> {
        let mut lock_path = config_path.as_os_str().to_owned();
        lock_path.push(".launch.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(&lock_path)
            .context("Cannot open the private per-config launch lock")?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0
                && metadata.nlink() == 1,
            "Launch lock must be a private, user-owned regular file (mode 0600), not a link"
        );
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self(file));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock {
                return Err(error).context("Cannot lock launcher configuration");
            }
            ensure!(
                Instant::now() < deadline,
                "Another launch is still using this configuration; wait for it to finish, then retry"
            );
            sleep(POLL).await;
        }
    }
}

impl Drop for LaunchLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
        // Keep the inode: unlinking a lock file would allow two concurrent owners.
    }
}

struct Units {
    backend: String,
    dashboard: String,
    herdr: String,
    private_herdr: String,
    description: String,
}

impl Units {
    fn for_config(path: &Path, config: &LaunchConfig) -> Result<Self> {
        let (identity, prefix) = service_identity(path);
        let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(config)?));
        Ok(Self {
            backend: format!("{prefix}-backend.service"),
            dashboard: format!("{prefix}-dashboard.service"),
            herdr: format!("{prefix}-herdr.service"),
            private_herdr: format!("{prefix}-private-herdr.service"),
            description: format!("Herdr Trackr launcher {identity} {fingerprint}"),
        })
    }
}

struct Runtime {
    config: LaunchConfig,
    path: String,
    home: PathBuf,
    herdr: PathBuf,
    omp: PathBuf,
    foot: Option<PathBuf>,
    systemctl: PathBuf,
    systemd_run: PathBuf,
    journalctl: PathBuf,
    unset: BTreeSet<String>,
    forwarded: Vec<String>,
    backend_sources: Option<String>,
}

#[derive(Clone, Copy)]
struct Receiver<'a> {
    exe: &'a Path,
    session: Option<&'a str>,
    socket: Option<&'a Path>,
}

const PRIVATE_OMP: &str = "TRACKR_PRIVATE_OMP_BIN";

fn identity_variable(name: &str) -> bool {
    (name.starts_with("HERDR_") && name != "HERDR_CONFIG_PATH")
        || name.starts_with("PI_TOOL_BRIDGE_")
        || matches!(name, SOURCES_ENV | PRIVATE_OMP | crate::native_launch::SOCKET | crate::native_launch::MODEL)
        || matches!(
            name,
            // A compiled OMP binary runs as the Bun interpreter under this flag.
            "BUN_BE_BUN" | "PI_SESSION_FILE" | "PI_ARTIFACTS_DIR" | "PI_EVAL_LOCAL_ROOTS"
        )
}

impl Runtime {
    async fn prepare(config: &LaunchConfig, mode: LaunchMode) -> Result<Self> {
        let home = env::home_dir()
            .context("HOME is unavailable; launch from your desktop user session")?;
        ensure!(
            home.is_absolute() && home.is_dir(),
            "HOME must be an existing absolute directory"
        );
        let inherited = env::var_os("PATH").unwrap_or_default();
        let editor = config.native_editor.as_ref();
        let mut paths = env::split_paths(&inherited)
            .map(|p| config.workdir.join(p))
            .collect::<Vec<_>>();
        if let Some(editor) = editor {
            // The native execution transport also invokes `herdr` by name.
            paths.insert(0, editor.herdr.parent().context("Missing Herdr directory")?.to_owned());
        }
        for extra in [
            ".local/bin",
            ".bun/bin",
            ".local/share/bun/bin",
            ".local/share/npm/bin",
        ] {
            let directory = home.join(extra);
            if !paths.contains(&directory) {
                paths.push(directory);
            }
        }
        for extra in ["/usr/local/bin", "/usr/bin", "/bin"] {
            let directory = PathBuf::from(extra);
            if !paths.contains(&directory) {
                paths.push(directory);
            }
        }
        let find = |name: &str| -> Result<PathBuf> {
            paths.iter().map(|p| p.join(name)).find(|p| executable(p).is_ok())
                .with_context(|| format!("Required executable '{name}' was not found. Install it for this desktop user and add its directory to PATH"))
        };
        let herdr = match (&config.source_coexistence, editor) {
            (Some(c), _) => c.legacy.herdr.clone(),
            (_, Some(e)) => e.herdr.clone(),
            _ => find("herdr")?,
        };
        let omp = if let Some(editor) = editor {
            editor.omp.clone()
        } else if let Some(explicit) = env::var_os("TRACKR_OMP_BIN") {
            let path = PathBuf::from(explicit);
            executable(&path)
                .context("TRACKR_OMP_BIN must name an absolute, executable Oh My Pi binary")?;
            path
        } else {
            find("omp")?
        };
        let foot = match mode {
            LaunchMode::Desktop => Some(find("foot")?),
            LaunchMode::BackendOnly => None,
        };
        let systemctl = find("systemctl")?;
        let systemd_run = find("systemd-run")?;
        let journalctl = find("journalctl")?;
        if let Some(c) = &config.source_coexistence {
            paths.insert(0, c.legacy.herdr.parent().context("Missing legacy Herdr directory")?.into());
        }
        if let Some(parent) = omp.parent() {
            if !paths.iter().any(|p| p == parent) {
                paths.push(parent.to_owned());
            }
        }
        let path = env::join_paths(paths)
            .context("Cannot construct the desktop PATH")?
            .into_string()
            .map_err(|_| anyhow::anyhow!("PATH must be valid UTF-8"))?;
        let mut manager = Command::new(&systemctl);
        manager.args(["--user", "show-environment"]);
        let manager = checked_cli(manager).await.context(
            "Cannot contact the systemd user manager; run this command in the logged-in desktop session and check systemctl --user status"
        )?;
        // Values stay in memory; do not put authentication values in argv, config or diagnostics.
        let manager =
            String::from_utf8(manager).context("The systemd user environment is not UTF-8")?;
        let manager_names = manager
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name));
        let mut unset = manager_names
            .filter(|name| identity_variable(name))
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        unset.extend(
            [
                "HERDR_ENV",
                "HERDR_SOCKET_PATH",
                "HERDR_SESSION",
                "HERDR_SESSION_NAME",
                "HERDR_WORKSPACE_ID",
                "HERDR_TAB_ID",
                "HERDR_PANE_ID",
            ]
            .map(str::to_owned),
        );
        // The CLI resolves its session from the caller's config, not a stale
        // override left in the user manager by another terminal session.
        for name in ["HERDR_CONFIG_PATH", "XDG_CONFIG_HOME"] {
            if config.installation_home().is_some() || env::var_os(name).is_none() {
                unset.insert(name.to_owned());
            }
        }
        // Profiled launches do not borrow another install's origin, owner authority,
        // project selection or private grants from the caller or user manager.
        const PROFILE_ENV: &[&str] = &[
            "TASK_TRACKER_API_URL", "TASK_TRACKER_PROJECT_ID", crate::context_client::TRUSTED_LOCAL_SOCKET,
            "TRACKR_CONTEXT_OPERATOR_SOCKET", "TRACKR_CONTEXT_OPERATOR_UID", "TRACKR_CONTEXT_BACKEND_UID",
            "TRACKR_CONTEXT_MCP_DRAFT_GRANT_FILE", "TRACKR_CONTEXT_MCP_GRANT_FILE", "TRACKR_CONTEXT_TUI_GRANT_FILE",
        ];
        unset.extend([SOURCES_ENV, PRIVATE_OMP, crate::native_launch::SOCKET, crate::native_launch::MODEL].map(str::to_owned));
        unset.extend([CHECKS_PATH_ENV, CHECKS_DIGEST_ENV, MCP_APPROVALS_ENV].map(str::to_owned));
        unset.extend(MCP_BINDING_ENV.map(str::to_owned));
        if config.editor().is_some() {
            unset.extend(PROFILE_ENV.iter().map(|name| (*name).to_owned()));
        }
        let mut forwarded = Vec::new();
        for (name, _) in env::vars_os() {
            let Some(name) = name.to_str() else { continue };
            if matches!(name, CHECKS_PATH_ENV | CHECKS_DIGEST_ENV | MCP_APPROVALS_ENV) || MCP_BINDING_ENV.contains(&name) || identity_variable(name) || (config.editor().is_some() && PROFILE_ENV.contains(&name))
                || (config.installation_home().is_some() && matches!(name, "HERDR_CONFIG_PATH" | "XDG_CONFIG_HOME")) {
                unset.insert(name.to_owned());
            } else if !matches!(
                name,
                "PATH"
                    | "HOME"
                    | "PWD"
                    | "OLDPWD"
                    | "SHLVL"
                    | "_"
                    | "TERM"
                    | "COLORTERM"
                    | "WINDOWID"
                    | "INVOCATION_ID"
                    | "JOURNAL_STREAM"
                    | "SYSTEMD_EXEC_PID"
                    | "NOTIFY_SOCKET"
                    | "LISTEN_PID"
                    | "LISTEN_FDS"
                    | "LISTEN_FDNAMES"
                    | "TRACKR_OMP_BIN"
            ) && valid_env_name(name)
            {
                forwarded.push(name.to_owned());
            }
        }
        let desktop_value = |name: &str| match env::var_os(name) {
            Some(value) => !value.is_empty(),
            None => manager.lines().any(|line| {
                line.strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with('=') && rest.len() > 1)
            }),
        };
        if mode == LaunchMode::Desktop {
            ensure!(
                desktop_value("WAYLAND_DISPLAY") && desktop_value("XDG_RUNTIME_DIR"),
                "Foot requires a Wayland desktop session. WAYLAND_DISPLAY and XDG_RUNTIME_DIR must be available to this process or the systemd user manager"
            );
        }
        Ok(Self {
            config: config.clone(),
            path,
            home,
            herdr,
            omp,
            foot,
            systemctl,
            systemd_run,
            journalctl,
            unset,
            forwarded,
            backend_sources: None,
        })
    }

    fn primary(&self) -> Receiver<'_> {
        Receiver {
            exe: &self.herdr, session: self.config.herdr_session.as_deref(),
            socket: self.config.source_coexistence.as_ref().map(|c| c.legacy.herdr_socket.as_path())
                .or_else(|| self.config.native_editor.as_ref().map(|e| e.herdr_socket.as_path())),
        }
    }

    fn herdr_command(&self, receiver: Receiver<'_>, args: &[&str], socket: Option<&Path>) -> Command {
        let mut command = Command::new(receiver.exe);
        command
            .current_dir(&self.config.workdir)
            .env("PATH", &self.path)
            .env("HOME", &self.home)
            .env("PWD", &self.config.workdir);
        for name in &self.unset {
            command.env_remove(name);
        }
        if let Some(home) = self.config.installation_home() { command.env("XDG_CONFIG_HOME", home); }
        if let Some(session) = receiver.session {
            command.args(["--session", session]);
        }
        if let Some(socket) = socket {
            command.env("HERDR_SOCKET_PATH", socket);
        }
        command.args(args);
        command
    }

    async fn state(&self, unit: &str, description: &str) -> Result<Option<UnitState>> {
        // list-units has a successful empty result for absent units, unlike show on
        // some systemd versions. A failed manager query must never mean "absent".
        let mut listed = Command::new(&self.systemctl);
        listed.args([
            "--user",
            "list-units",
            "--all",
            "--full",
            "--plain",
            "--no-legend",
            "--no-pager",
            unit,
        ]);
        let listed = checked_cli(listed)
            .await
            .context("Cannot query systemd user units")?;
        if !String::from_utf8_lossy(&listed)
            .lines()
            .any(|line| line.split_whitespace().next() == Some(unit))
        {
            return Ok(None);
        }
        let mut show = Command::new(&self.systemctl);
        show.args([
            "--user",
            "show",
            "--no-pager",
            "--property=LoadState,ActiveState,SubState,MainPID,Description,ControlGroup,Slice",
            unit,
        ]);
        let properties = checked_cli(show)
            .await
            .with_context(|| format!("Cannot inspect {unit}; retry after it finishes stopping"))?;
        let properties = String::from_utf8(properties)?;
        let values = properties
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect::<BTreeMap<_, _>>();
        if values.get("LoadState") == Some(&"not-found") {
            return Ok(None);
        }
        ensure!(
            values.get("Description") == Some(&description),
            "Refusing to reuse {unit}: it belongs to a different launcher configuration. Inspect it with systemctl --user status {unit}; stop it explicitly only if it is your old Trackr instance"
        );
        Ok(Some(UnitState {
            active: values
                .get("ActiveState")
                .copied()
                .unwrap_or_default()
                .to_owned(),
            sub: values
                .get("SubState")
                .copied()
                .unwrap_or_default()
                .to_owned(),
            pid: values
                .get("MainPID")
                .and_then(|pid| pid.parse().ok())
                .unwrap_or(0),
            cgroup: values
                .get("ControlGroup")
                .copied()
                .unwrap_or_default()
                .to_owned(),
            slice: values.get("Slice").copied().unwrap_or_default().to_owned(),
        }))
    }

    async fn reusable_state(&self, unit: &str, description: &str) -> Result<Option<UnitState>> {
        let deadline = Instant::now() + CLI_TIMEOUT;
        loop {
            let Some(state) = self.state(unit, description).await? else {
                return Ok(None);
            };
            if matches!(state.active.as_str(), "active" | "activating" | "reloading") {
                return Ok(Some(state));
            }
            if state.active == "failed" {
                // This is only the fingerprint-verified unit, never an arbitrary service.
                let mut reset = Command::new(&self.systemctl);
                reset.args(["--user", "reset-failed", unit]);
                checked_cli(reset)
                    .await
                    .with_context(|| format!("Cannot clear the failed state of this installation's unit {unit}"))?;
            }
            if Instant::now() >= deadline {
                return Err(self
                    .failure(unit, "Previous service is still stopping; wait and retry")
                    .await);
            }
            sleep(POLL).await;
        }
    }

    async fn start(
        &self,
        unit: &str,
        description: &str,
        executable: &Path,
        args: &[String],
        socket: Option<&Path>,
        persistent_children: bool,
    ) -> Result<()> {
        let mut command = Command::new(&self.systemd_run);
        command.args([
            "--user",
            "--quiet",
            "--collect",
            "--service-type=exec",
            "--expand-environment=no",
            "--unit",
            unit,
            "--description",
            description,
        ]);
        command.arg("--working-directory").arg(&self.config.workdir);
        command.args([
            "--property=Restart=no",
            "--property=UMask=0077",
            "--property=StandardOutput=journal",
            "--property=StandardError=journal",
        ]);
        if unit.ends_with("-backend.service") || unit.ends_with("-dashboard.service") {
            command.arg(format!("--slice={APPLICATION_SLICE}"));
        }
        if persistent_children {
            // Herdr's detached server remains in this cgroup after its Foot
            // client closes. Do not reap that session when the terminal exits.
            command.arg("--property=ExitType=cgroup");
        }
        // This dedicated graphical dashboard combines native ANSI colors with
        // SIXEL. A caller's CLI no-color preference must not disable half its theme.
        let dashboard = unit.ends_with("-dashboard.service");
        let backend = unit.ends_with("-backend.service");
        let private = self.config.source_coexistence.as_ref().filter(|_| unit.ends_with("-private-herdr.service"));
        let mut service_env = BTreeMap::new();
        if backend && let Some(path) = &self.config.completion_checks {
            service_env.insert(CHECKS_PATH_ENV, path_text(path)?.to_owned());
            service_env.insert(CHECKS_DIGEST_ENV, crate::completion_checks::manifest_sha256(path)?);
        }
        if backend && let Some(path) = &self.config.mcp_approvals {
            service_env.insert(MCP_APPROVALS_ENV, path_text(path)?.to_owned());
        }
        if let Some(home) = self.config.installation_home() {
            service_env.insert("XDG_CONFIG_HOME", path_text(home)?.to_owned());
        }
        if let Some(c) = private {
            let private_path = env::join_paths(
                [c.native_editor.omp.parent().unwrap(), c.native_editor.herdr.parent().unwrap()].into_iter()
                    .map(Path::to_owned).chain(env::split_paths(&self.path)),
            )?.into_string().map_err(|_| anyhow::anyhow!("Invalid private server PATH"))?;
            service_env.insert("PATH", private_path);
            service_env.insert("TRACKR_OMP_BIN", path_text(&c.native_editor.omp)?.to_owned());
            if let Some(launch) = &c.private_launch {
                service_env.insert(crate::native_launch::SOCKET, path_text(&launch.broker_socket)?.to_owned());
                service_env.insert(PRIVATE_OMP, path_text(&c.native_editor.omp)?.to_owned());
            }
        } else {
            service_env.insert("PATH", self.path.clone());
            service_env.insert("TRACKR_OMP_BIN", path_text(&self.omp)?.to_owned());
        }
        if let Some(socket) = socket {
            service_env.insert("HERDR_ENV", "1".to_owned());
            service_env.insert("HERDR_SOCKET_PATH", path_text(socket)?.to_owned());
            if let Some(editor) = self.config.editor() {
                service_env.insert("HERDR_BIN", path_text(&self.herdr)?.to_owned());
                service_env.insert("TASK_TRACKER_API_URL", format!("http://{}", self.config.listen));
                service_env.insert(crate::context_client::TRUSTED_LOCAL_SOCKET, path_text(&editor.owner_socket)?.to_owned());
            }
        }
        if let Some(launch) = &self.config.native_launch {
            if backend || unit.ends_with("-herdr.service") {
                service_env.insert(crate::native_launch::SOCKET, path_text(&launch.broker_socket)?.to_owned());
            }
            if backend {
                service_env.insert(crate::native_launch::MODEL, launch.model.clone());
                service_env.insert(SOURCES_ENV, self.backend_sources.clone().context("Missing normal receiver witness")?);
            } else if unit.ends_with("-herdr.service") {
                service_env.insert(PRIVATE_OMP, path_text(&self.omp)?.to_owned());
            }
        }
        if backend && let Some(c) = &self.config.source_coexistence {
            service_env.insert(SOURCES_ENV, self.backend_sources.clone().context("Missing verified source registry")?);
            service_env.insert(PRIVATE_OMP, path_text(&c.native_editor.omp)?.to_owned());
            if let Some(launch) = &c.private_launch {
                service_env.insert(crate::native_launch::SOCKET, path_text(&launch.broker_socket)?.to_owned());
                service_env.insert(crate::native_launch::MODEL, launch.model.clone());
            }
        }
        let mut unset = self.unset.iter().filter(|name| !service_env.contains_key(name.as_str())).cloned().collect::<Vec<_>>();
        if dashboard {
            unset.push("NO_COLOR".to_owned());
        }
        command.arg(format!("--property=UnsetEnvironment={}", unset.join(" ")));
        for name in &self.forwarded {
            if dashboard && name == "NO_COLOR" {
                continue;
            }
            // --setenv=NAME copies the value from systemd-run's environment via D-Bus.
            // Never serialize credential values into process arguments or files.
            command.arg(format!("--setenv={name}"));
        }
        for (name, value) in service_env {
            command.arg(format!("--setenv={name}={value}"));
        }
        command.arg(format!("--setenv=HOME={}", path_text(&self.home)?));
        command.arg(format!("--setenv=PWD={}", path_text(&self.config.workdir)?));
        if let Some(prefix) = unit.strip_suffix("-backend.service") {
            command.arg(format!(
                "--setenv=TRACKR_DASHBOARD_UNIT={prefix}-dashboard.service"
            ));
        }
        command.arg("--");
        if backend && self.config.editor().is_some() {
            // The user service manager can pass inheritable capabilities even
            // to an ordinary login. Drop them before the first backend thread.
            command.args(EDITOR_EXEC);
        }
        command.arg(executable).args(args);
        if let Err(error) = checked_cli(command).await {
            return Err(self
                .failure(unit, &format!("Could not start service: {error:#}"))
                .await);
        }
        Ok(())
    }

    async fn failure(&self, unit: &str, reason: &str) -> anyhow::Error {
        let mut command = Command::new(&self.journalctl);
        command.args([
            "--user",
            "--unit",
            unit,
            "--lines=20",
            "--no-pager",
            "--output=cat",
        ]);
        let log = match checked_cli(command).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes)
                .chars()
                .take(6000)
                .collect::<String>(),
            Err(_) => String::new(),
        };
        anyhow::anyhow!(
            "{reason}. Unit: {unit}. Inspect: journalctl --user -u {unit} -n 50 --no-pager{}",
            if log.trim().is_empty() {
                String::new()
            } else {
                format!("\nRecent journal:\n{}", log.trim())
            }
        )
    }

    async fn herdr_status(&self, receiver: Receiver<'_>) -> Result<HerdrStatus> {
        read_herdr_status(receiver, self.herdr_command(receiver, &["status", "server", "--json"], None)).await
    }

    async fn snapshot(&self, receiver: Receiver<'_>, socket: &Path) -> Result<()> {
        let bytes = checked_cli(self.herdr_command(receiver, &["api", "snapshot"], Some(socket)))
            .await
            .context("Herdr socket did not answer api snapshot")?;
        let _: SnapshotResponse =
            serde_json::from_slice(&bytes).context("Herdr socket returned an invalid snapshot")?;
        Ok(())
    }

    async fn coexistence_profile(&self, units: &Units, c: &SourceCoexistence, allow_start: bool,
                                 required: SourceStart<'_>, config_path: &Path) -> Result<String> {
        // An absent primary is a refusal, never permission to create a replacement.
        let primary = self.primary();
        let legacy = verified_descriptor(primary, &c.legacy.sha256, |_| Ok(())).await.context("Verify existing legacy Herdr")?;
        match required {
            SourceStart::Existing { legacy: expected, .. } | SourceStart::EnrollVacant { legacy: expected, .. } => {
                ensure!(legacy.incarnation == expected, "The original legacy receiver is no longer serving; refusing launch");
            }
            SourceStart::Normal => {}
            SourceStart::LegacyRollback { .. } => bail!("Legacy rollback cannot activate coexistence"),
        }
        ensure!(self.herdr_status(primary).await?.running, "Configured legacy Herdr must already be running");
        self.snapshot(primary, &c.legacy.herdr_socket).await?;
        let ed = &c.native_editor;
        let private = Receiver { exe: &ed.herdr, session: Some(&c.private_session), socket: Some(&ed.herdr_socket) };
        // The schema is embedded in the CLI; the serving process must separately
        // prove this exact executable. Neither test attests an individual agent.
        check_guarded_schema(self.herdr_command(private, &["api", "schema", "--json"], None)).await?;
        let status = self.herdr_status(private).await?;
        let record = if let SourceStart::EnrollVacant { witness, .. } = required {
            ensure!(allow_start && !status.running,
                "Cold enrollment requires an empty private receiver slot and a stopped backend. No existing service was adopted");
            let target = crate::context_client::trusted_local_target(witness)?;
            vacant(&target.1)?;
            Some(target)
        } else { None };
        let rollback_selection = match required {
            SourceStart::EnrollVacant { rollback_history_from_selection, .. } => rollback_history_from_selection,
            _ => None,
        };
        let _birth_lock = if !status.running && (c.private_launch.is_some() || rollback_selection.is_some()) {
            Some(DatabaseLock::open(&self.config.database, false)?)
        } else { None };
        if !status.running {
            ensure!(allow_start && !matches!(required, SourceStart::Existing { .. }),
                "Configured private Herdr is missing; refusing replacement");
            vacant_session(&ed.herdr_socket, SessionUse::Start)?;
            if let Some(selection) = rollback_selection {
                let proof = LegacyHistory::from_rollback_selection(config_path, &self.config, selection)?;
                let image = proof.open(&self.config.database, &legacy)?;
                crate::native_sources::check_pair_transition(&self.config.database, &legacy, path_text(&ed.herdr_socket)?,
                    None, true, Some(&image))?;
            } else {
                c.check_transition(&self.config.database, &legacy, None, c.private_omp_sha256.is_some())?;
            }
            ensure!(self.reusable_state(&units.private_herdr, &units.description).await?.is_none(),
                "Private Herdr has an existing unit without a ready socket; nothing was replaced");
            self.start(&units.private_herdr, &units.description, &ed.herdr,
                &["--session".into(), c.private_session.clone(), "server".into()], None, false).await?;
            let deadline = Instant::now() + READY_TIMEOUT;
            while !self.herdr_status(private).await?.running {
                ensure!(Instant::now() < deadline
                    && self.state(&units.private_herdr, &units.description).await?.is_some_and(|s| !s.stopped()),
                    "Private named Herdr did not become ready");
                sleep(POLL).await;
            }
        }
        let private_editor = verified_descriptor(private, &c.private_herdr_sha256, |pid| verify_paired_receiver(pid, c)).await?;
        self.snapshot(private, &ed.herdr_socket).await?;
        let profile = SourceProfile { version: 1, legacy, private_editor };
        profile.validate().map_err(anyhow::Error::msg)?;
        match required {
            SourceStart::Existing { private, .. } => ensure!(profile.private_editor.incarnation == private,
                "The original private receiver is no longer serving; refusing maintenance relaunch"),
            SourceStart::EnrollVacant { .. } | SourceStart::Normal => {
                if !status.running {
                    let birth = self.state(&units.private_herdr, &units.description).await?
                        .and_then(|s| s.identity()).and_then(|p| p.incarnation());
                    ensure!(birth.as_deref() == Some(profile.private_editor.incarnation.as_str()),
                        "Cold launch did not reach the private receiver started by this launcher");
                }
            }
            SourceStart::LegacyRollback { .. } => bail!("Legacy rollback cannot activate coexistence"),
        }
        let serialized = serde_json::to_string(&profile)?;
        if let Some((_pinned_parent, target)) = record {
            use std::io::Write;
            let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&target)?;
            f.write_all(serialized.as_bytes())?;
            f.sync_all()?;
            File::open(target.parent().context("Missing witness directory")?)?.sync_all()?;
        }
        Ok(serialized)
    }

    async fn verify_owner(&self, pid: u32, editor: &NativeEditor) -> Result<()> {
        verify_backend_socket(&editor.owner_socket, &self.config.backend, pid).await?;
        if let Some((socket, _)) = self.config.broker() {
            verify_backend_socket(socket, &self.config.backend, pid).await?;
        }
        Ok(())
    }


    async fn saved_layout(&self, receiver: Receiver<'_>) -> Result<(PathBuf, Vec<u8>)> {
        let home = self.config.installation_home().context("No installation config root")?;
        let settings = fs::read_to_string(home.join("herdr/config.toml"))?;
        ensure!(settings.trim_end().ends_with("\n[session]\nresume_agents_on_restore = false")
            && !settings.contains("\"\"\"") && !settings.contains("'''"),
            "To restore only the layout, end herdr/config.toml with a [session] section containing resume_agents_on_restore = false");
        checked_cli(self.herdr_command(receiver, &["config", "check"], None)).await?;
        let file = receiver.socket.context("Missing installation socket")?.with_file_name("session.json");
        canonical_native_path(&file)?;
        let meta = fs::symlink_metadata(&file)?;
        ensure!(meta.is_file() && meta.uid()==unsafe {libc::geteuid()} && meta.mode() & 0o077 == 0,
            "The saved session.json must be a private regular file owned by you");
        let bytes = fs::read(&file)?;
        Ok((file, bytes))
    }

    async fn wait_for_installation(&self, units: &Units, receiver: Receiver<'_>) -> Result<()> {
        // The API reports running while Herdr is still spawning the saved
        // terminals. It publishes the renderer socket after layout restoration.
        let renderer = receiver.socket.context("Missing installation socket")?.with_file_name("herdr-client.sock");
        let deadline = Instant::now() + READY_TIMEOUT;
        while !renderer.try_exists()? || !self.herdr_status(receiver).await?.running {
            ensure!(Instant::now() < deadline
                && self.state(&units.herdr, &units.description).await?.is_some_and(|s| !s.stopped()),
                "Installation Herdr did not become ready");
            sleep(POLL).await;
        }
        Ok(())
    }

    async fn installation_receiver(&self, units: &Units, start: ReceiverStart) -> Result<NormalSource> {
        let receiver = self.primary();
        let name = receiver.session.context("Missing private installation session")?;
        let socket = receiver.socket.context("Missing private installation socket")?;
        let status = self.herdr_status(receiver).await?;
        check_guarded_schema(self.herdr_command(receiver, &["api", "schema", "--json"], None)).await?;
        let _birth_lock;
        let mut reboot = None;
        if !status.running {
            ensure!(!matches!(start, ReceiverStart::Never), "Missing named receiver; refusing to start or replace a service");
            ensure!(self.state(&units.herdr, &units.description).await?.is_none(),
                "Installation Herdr unit exists without a ready receiver; nothing replaced");
            let database = &self.config.database;
            let layout_only = matches!(start, ReceiverStart::RestoreLayout);
            if layout_only || (database.try_exists()? && socket.with_file_name("session.json").try_exists()?) {
                ensure!(env::var_os(SOURCES_ENV).is_none() && unsafe { libc::geteuid() } != 0,
                    "Restore from a login shell outside any inherited source registry");
                ensure!(self.state(&units.backend, &units.description).await?.is_none(), "Cannot restore the layout while the backend service is present");
                _birth_lock = DatabaseLock::open(database, false)?;
                prepare_socket(socket)?;
                prepare_socket(&socket.with_file_name("herdr-client.sock"))?;
                prepare_socket(&self.config.native_editor.as_ref().context("Missing editor")?.owner_socket)?;
                prepare_socket(self.config.broker().context("Missing broker")?.0)?;
                let (file, bytes) = self.saved_layout(receiver).await?;
                let db = rusqlite::Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                let old = saved_receiver(&db, path_text(socket)?, &bytes)?;
                crate::native_sources::check_installation_history(&db, name, path_text(socket)?, Some(&old))?;
                crate::executor::require_retired_receiver(&old).map_err(anyhow::Error::msg)?;
                let mut backup = tempfile::NamedTempFile::new_in(file.parent().context("Missing session directory")?)?;
                if !layout_only {
                    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
                    ensure!(crate::native_sources::old_birth(&old, boot.trim()).is_some(),
                        "Same-boot receiver replacement requires explicit recovery");
                    crate::project_binding::check_idle_crash(&db, name, path_text(socket)?, &old)?;
                    reboot = Some((old, serde_json::from_slice(&bytes)?));
                }
                std::io::Write::write_all(&mut backup, &bytes)?;
                backup.as_file().sync_all()?;
                backup.persist(file.with_file_name("session.before-restore.json"))?;
                ensure!(fs::read(&file)? == bytes, "Session changed while preparing restoration");
                if layout_only {
                    eprintln!("Restoring Herdr terminals only. Trackr and managed agents remain stopped.");
                }
            } else {
                vacant_session(socket, SessionUse::Start)?;
                if database.try_exists()? {
                    _birth_lock = DatabaseLock::open(database, false)?;
                } else {
                    let mut sidecar = database.as_os_str().to_owned();
                    sidecar.push(".lock");
                    vacant(Path::new(&sidecar))?;
                    fs::create_dir_all(database.parent().context("Missing database directory")?)?;
                    _birth_lock = DatabaseLock::acquire(database)?;
                }
                if _birth_lock.database_file().metadata()?.len() != 0 {
                    crate::native_sources::check_installation_birth(database, name, path_text(socket)?)?;
                }
            }
            self.start(&units.herdr, &units.description, receiver.exe,
                &["--session".into(), name.into(), "server".into()], None, false).await?;
        }
        if !status.running || !socket.with_file_name("herdr-client.sock").try_exists()? {
            self.wait_for_installation(units, receiver).await?;
        }
        let witness = single_descriptor(&self.config, receiver).await?;
        let owned = self.state(&units.herdr, &units.description).await?
            .and_then(|s| s.identity()).and_then(|p| p.incarnation());
        ensure!(owned.as_deref() == Some(witness.normal.incarnation.as_str()),
            "Named receiver does not belong to this installation's service; refusing adoption");
        self.snapshot(receiver, socket).await?;
        // A launcher can exit after systemd started Herdr but before the DB
        // commit. Only a backend start can finish that interrupted reboot.
        // Never adopt another receiver, replay a same-boot start or overwrite
        // the pre-restore witness with the now-running terminal layout.
        let backup = socket.with_file_name("session.before-restore.json");
        let _recovery_lock;
        if status.running && matches!(start, ReceiverStart::Vacant) && backup.try_exists()? {
            _recovery_lock = DatabaseLock::open(&self.config.database, false)?;
            let db = rusqlite::Connection::open_with_flags(&self.config.database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let stale: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM project_workspace_bindings WHERE incarnation!=?1)",
                [&witness.normal.incarnation], |row| row.get(0))?;
            if stale {
                ensure!(env::var_os(SOURCES_ENV).is_none() && unsafe { libc::geteuid() } != 0,
                    "Restore from a login shell outside any inherited source registry");
                prepare_socket(&self.config.native_editor.as_ref().context("Missing editor")?.owner_socket)?;
                prepare_socket(self.config.broker().context("Missing broker")?.0)?;
                let mut bytes = Vec::new();
                io::Read::read_to_end(&mut open_layout_backup(&backup)?, &mut bytes)?;
                let old = saved_receiver(&db, path_text(socket)?, &bytes)?;
                let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
                ensure!(crate::native_sources::old_birth(&old, boot.trim()).is_some(),
                    "Same-boot receiver replacement requires explicit recovery");
                reboot = Some((old, serde_json::from_slice(&bytes)?));
            }
        }
        if let Some((old, layout)) = reboot {
            self.reattest_receiver(units, &witness, Some(&old), Some(&layout)).await?;
        }
        Ok(witness)
    }

    async fn ensure_herdr(&self, units: &Units) -> Result<PathBuf> {
        let status = self.herdr_status(self.primary()).await?;
        if status.running {
            self.snapshot(self.primary(), &status.socket)
                .await
                .context("Herdr is running but not ready; refusing to open a duplicate client")?;
            return Ok(status.socket);
        }
        let foot = self.foot.as_deref().context(
            "Start the selected Herdr session before retrying --backend-only",
        )?;
        if self
            .reusable_state(&units.herdr, &units.description)
            .await?
            .is_none()
        {
            let mut args = foot_arguments("Herdr - Trackr");
            args.push(path_text(&self.herdr)?.to_owned());
            if let Some(session) = &self.config.herdr_session {
                args.extend(["--session".to_owned(), session.clone()]);
            }
            self.start(&units.herdr, &units.description, foot, &args, None, true)
                .await?;
        }
        let deadline = Instant::now() + READY_TIMEOUT;
        let mut last_error = String::from("Herdr server has not started");
        loop {
            let state = self.state(&units.herdr, &units.description).await?;
            if state.as_ref().is_none_or(UnitState::stopped) {
                return Err(self
                    .failure(
                        &units.herdr,
                        "Herdr's Foot client exited before its server became ready",
                    )
                    .await);
            }
            match self.herdr_status(self.primary()).await {
                Ok(status) if status.running => match self.snapshot(self.primary(), &status.socket).await {
                    Ok(()) => return Ok(status.socket),
                    Err(error) => last_error = format!("{error:#}"),
                },
                Ok(_) => {}
                Err(error) => last_error = format!("{error:#}"),
            }
            if Instant::now() >= deadline {
                return Err(self
                    .failure(
                        &units.herdr,
                        &format!("Herdr was not ready within 25 seconds: {last_error}"),
                    )
                    .await);
            }
            sleep(POLL).await;
        }
    }

    async fn ensure_dashboard(&self, units: &Units, socket: &Path) -> Result<bool> {
        // Receiver/backend qualification can outlive the dashboard sampled by
        // preflight. Decide reuse only now, after any old owned unit is collected.
        if self.reusable_state(&units.dashboard, &units.description).await?.is_some() {
            return Ok(true);
        }
        let mut args = foot_arguments(&self.config.title);
        // The dashboard draws its browser-style tab crown against the first
        // terminal pixel row. Do not inherit the user's general Foot padding;
        // that padding would reintroduce an empty band above the tab strip.
        args.push("--override=main.pad=0x0".to_owned());
        args.push("--override=colors-dark.alpha=1".to_owned());
        args.push("--override=colors-dark.background=101014".to_owned());
        args.push(format!("--app-id={}", crate::window_control::APP_ID));
        args.extend([
            path_text(&self.config.dashboard)?.to_owned(),
            "--api-url".to_owned(),
            format!("http://{}", self.config.listen),
        ]);
        self.start(
            &units.dashboard,
            &units.description,
            self.foot.as_deref().context("Desktop launch requires Foot")?,
            &args,
            Some(socket),
            false,
        ).await?;
        Ok(false)
    }

    async fn dashboard_ready(&self, units: &Units) -> Result<u32> {
        let expected = self.config.dashboard.canonicalize()?;
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut stable: Option<(ProcessIdentity, ProcessIdentity, Instant)> = None;
        loop {
            let state = self.state(&units.dashboard, &units.description).await?;
            let Some(state) = state.filter(|state| !state.stopped()) else {
                return Err(self
                    .failure(
                        &units.dashboard,
                        "The native dashboard exited during startup",
                    )
                    .await);
            };
            if let (Some(foot), Some(dashboard)) =
                (state.identity(), state.executable_process(&expected))
            {
                match &stable {
                    Some((old_foot, old_dashboard, since))
                        if *old_foot == foot && *old_dashboard == dashboard =>
                    {
                        if since.elapsed() >= Duration::from_secs(2) {
                            return Ok(foot.pid);
                        }
                    }
                    _ => stable = Some((foot, dashboard, Instant::now())),
                }
            } else {
                stable = None;
            }
            if Instant::now() >= deadline {
                return Err(self.failure(&units.dashboard, "Foot did not keep the configured native dashboard process alive; check its journal and terminal configuration").await);
            }
            sleep(POLL).await;
        }
    }

    async fn focus_dashboard(&self, pid: u32) -> Result<()> {
        tokio::task::spawn_blocking(move || crate::window_control::restore_dashboard(pid))
            .await
            .context("Dashboard restore worker stopped")?
    }
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn foot_arguments(title: &str) -> Vec<String> {
    vec![
        r"--override=text-bindings.\x03=none".to_owned(),
        "--override=key-bindings.clipboard-copy=Control+Shift+c".to_owned(),
        "--title".to_owned(),
        title.to_owned(),
    ]
}

struct UnitState {
    active: String,
    sub: String,
    pid: u32,
    cgroup: String,
    slice: String,
}

impl UnitState {
    fn identity(&self) -> Option<ProcessIdentity> {
        if self.active == "active" && self.sub == "running" && self.pid != 0 {
            ProcessIdentity::read(self.pid)
        } else {
            None
        }
    }

    fn stopped(&self) -> bool {
        matches!(self.active.as_str(), "inactive" | "failed" | "deactivating")
            || (self.active == "active" && self.identity().is_none())
    }

    fn executable_process(&self, expected: &Path) -> Option<ProcessIdentity> {
        let relative = self.cgroup.strip_prefix('/')?;
        if relative.is_empty()
            || Path::new(relative)
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return None;
        }
        let members = fs::read_to_string(
            Path::new("/sys/fs/cgroup")
                .join(relative)
                .join("cgroup.procs"),
        )
        .ok()?;
        let mut replaced = expected.as_os_str().to_owned();
        replaced.push(" (deleted)");
        members
            .lines()
            .filter_map(|pid| pid.parse::<u32>().ok())
            .find_map(|pid| {
                let identity = ProcessIdentity::read(pid)?;
                let executable = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
                // Atomic reinstall unlinks the old inode without changing this
                // fingerprint-verified unit's live process or intended executable.
                ((executable.as_path() == expected
                    || executable.as_os_str() == replaced.as_os_str())
                    && identity.alive())
                .then_some(identity)
            })
    }
}

async fn read_herdr_status(receiver: Receiver<'_>, command: Command) -> Result<HerdrStatus> {
    let output = cli(command).await?;
    let status: HerdrStatus = serde_json::from_slice(&output.stdout)
        .context("Herdr status server --json did not return the expected server status; check the installed Herdr version")?;
    ensure!(output.success || (!status.running && status.status.as_deref() == Some("not_running")),
        "Herdr rejected its server status check: {}", diagnostic(&output.stderr));
    ensure!(status.socket.is_absolute() && status.session.as_deref() == receiver.session,
        "Herdr returned a different session or a non-absolute socket; check HERDR_CONFIG_PATH");
    if let Some(socket) = receiver.socket {
        ensure!(status.socket.as_os_str() == socket.as_os_str(), "Herdr resolved a different socket than the configured herdr_socket");
        if status.running { peer_executable(socket, receiver.exe, None).await.context("Verify configured Herdr server")?; }
    }
    if status.running {
        ensure!(status.compatible == Some(true), "The selected Herdr server is incompatible with the installed CLI; Trackr will not replace it");
    } else {
        ensure!(status.status.as_deref() == Some("not_running"), "Herdr reported a problem, not a stopped server. Check herdr status server --json");
    }
    Ok(status)
}

#[derive(Deserialize)]
struct HerdrStatus {
    running: bool,
    compatible: Option<bool>,
    socket: PathBuf,
    session: Option<String>,
    status: Option<String>,
}

#[derive(Deserialize)]
struct SnapshotResponse {
    #[serde(rename = "result")]
    _result: SnapshotResult,
}

#[derive(Deserialize)]
struct SnapshotResult {
    #[serde(rename = "snapshot")]
    _snapshot: Snapshot,
}

#[derive(Deserialize)]
struct Snapshot {
    #[serde(rename = "workspaces")]
    _workspaces: Vec<serde_json::Value>,
    #[serde(rename = "tabs")]
    _tabs: Vec<serde_json::Value>,
    #[serde(rename = "panes")]
    _panes: Vec<serde_json::Value>,
}

#[derive(Debug, PartialEq, Eq)]
enum Endpoint {
    Absent,
    Trackr,
}

async fn endpoint(client: &reqwest::Client, address: SocketAddr, expected_pid: Option<u32>) -> Result<Endpoint> {
    match timeout(Duration::from_secs(2), TcpStream::connect(address)).await {
        Ok(Ok(stream)) => drop(stream),
        Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
            // A refusal alone is insufficient: a bound, non-listening socket is occupied too.
            let probe = std::net::TcpListener::bind(address).with_context(|| {
                format!("{address} is occupied or unavailable; Trackr will not replace its owner")
            })?;
            drop(probe);
            return Ok(Endpoint::Absent);
        }
        Ok(Err(error)) => {
            return Err(error).with_context(|| {
                format!("Cannot establish whether {address} is free; refusing to start a backend")
            });
        }
        Err(_) => bail!(
            "Connection to {address} timed out. The backend may still be running. Check the listener and firewall before retrying"
        ),
    }
    if let Some(pid) = expected_pid {
        ensure!(pid != 0, "Editor profile refuses an HTTP listener outside this config's owned unit");
        verify_http_listener(pid, address)?;
    }
    let base = format!("http://{address}");
    let identity = async {
        let spaces: ProjectList = read_api(client, &format!("{base}/api/projects")).await?;
        if let Some(selected) = spaces.selected_project_id {
            ensure!(
                spaces.projects.iter().any(|space| space.id == selected),
                "The selected Trackr workspace is missing"
            );
            let _: QueueState =
                read_api(client, &format!("{base}/api/queue?project_id={selected}")).await?;
        } else {
            ensure!(
                spaces.projects.is_empty(),
                "Trackr has workspaces but no selection"
            );
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    identity.with_context(|| format!("{address} is occupied but is not a healthy Trackr API. Nothing was stopped or replaced; use a free port or repair that service"))?;
    Ok(Endpoint::Trackr)
}

async fn read_api<T: DeserializeOwned>(client: &reqwest::Client, url: &str) -> Result<T> {
    client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json::<T>()
        .await
        .with_context(|| format!("Invalid Trackr response from {url}"))
}

async fn select_origin_project(
    client: &reqwest::Client, config: &LaunchConfig, source: &NormalSource, origin: &WorkspaceOrigin<'_>,
) -> Result<()> {
    use crate::types::{ProjectList, SelectProject, WorkspaceBindingStatus};
    let peer = &source.normal;
    let herdr = crate::herdr::Herdr::new(config.workdir.clone()).pinned(peer.endpoint.clone(), peer.incarnation.clone());
    let panes = herdr.binding_connection().await?.request("pane.list", serde_json::json!({})).await?;
    ensure!(panes["panes"].as_array().is_some_and(|panes| panes.iter()
        .any(|pane| pane["pane_id"] == origin.pane && pane["workspace_id"] == origin.workspace)),
        "The originating pane no longer belongs to this Herdr workspace");
    let snapshot = herdr.binding_connection().await?.request("workspace.list", serde_json::json!({})).await?;
    ensure!(snapshot["identity_version"] == 1, "Herdr did not return durable workspace identities");
    let workspace = snapshot["workspaces"].as_array().into_iter().flatten()
        .find(|entry| entry["workspace_id"] == origin.workspace && entry["identity_persisted"] == true)
        .context("The originating Herdr workspace has no durable identity")?;
    let durable: uuid::Uuid = workspace["durable_id"].as_str().context("Missing durable workspace ID")?.parse()?;
    ensure!(!durable.is_nil(), "Invalid durable workspace ID");
    let projects_url = format!("http://{}/api/projects", config.listen);
    let deadline = Instant::now() + READY_TIMEOUT;
    let project_id = loop {
        // The backend's authenticated Herdr subscription imports new workspaces.
        // Wait for the exact binding, never create a second workspace or match by name.
        let listing: ProjectList = read_api(client, &projects_url).await?;
        if let Some(project) = listing.projects.into_iter().find(|project| {
            let binding = &project.workspace_binding;
            binding.status == WorkspaceBindingStatus::Ready && binding.durable_id == Some(durable)
                && binding.endpoint.as_deref() == Some(peer.endpoint.as_str())
                && binding.server_incarnation.as_deref() == Some(peer.incarnation.as_str())
                && binding.workspace_id.as_deref() == Some(origin.workspace)
        }) {
            break project.id;
        }
        ensure!(Instant::now() < deadline, "Trackr did not import the originating Herdr workspace");
        sleep(POLL).await;
    };
    let listing: ProjectList = client.put(format!("{projects_url}/selected")).json(&SelectProject { project_id })
        .send().await?.error_for_status()?.json().await?;
    ensure!(listing.selected_project_id == Some(project_id), "Trackr did not select the originating project");
    Ok(())
}

async fn launch_inner(
    config_path: &Path,
    config: &LaunchConfig,
    units: &Units,
    mode: LaunchMode,
    required: SourceStart<'_>,
    origin: Option<WorkspaceOrigin<'_>>,
) -> Result<()> {
    prepare_save_directory(&config.save_directory)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(3))
        .build()?;
    // Diagnose foreign or unhealthy listeners before creating any desktop/backend service.
    let rollback = matches!(required, SourceStart::LegacyRollback { .. });
    let unprofiled = if config.editor().is_none() && config.completion_checks.is_none() && config.mcp_approvals.is_none() && !rollback {
        Some(endpoint(&client, config.listen, None).await? == Endpoint::Trackr)
    } else {
        None
    };
    let mut runtime = Runtime::prepare(config, mode).await?;
    let backend = runtime
        .reusable_state(&units.backend, &units.description)
        .await?;
    if let Some(state) = &backend {
        verify_completion_profile(config, state.pid)?;
    }
    let authenticated_http = config.editor().is_some() || config.completion_checks.is_some() || config.mcp_approvals.is_some() || rollback;
    let expected_pid = |state: Option<&UnitState>| authenticated_http.then(|| state.map_or(0, |s| s.pid));
    // First prove the port is unoccupied or owned; do not query project/queue
    // data on a foreign listener or one whose source registry is stale.
    if authenticated_http && backend.is_none() {
        drop(std::net::TcpListener::bind(config.listen).context("Configured port is already occupied; no owned backend")?);
    }
    let dashboard_preflight = if mode == LaunchMode::Desktop {
        runtime
            .reusable_state(&units.dashboard, &units.description)
            .await?
    } else {
        None
    };
    for (unit, state) in [
        (&units.backend, backend.as_ref()),
        (&units.dashboard, dashboard_preflight.as_ref()),
    ] {
        if let Some(state) = state.filter(|state| state.slice != APPLICATION_SLICE) {
            eprintln!(
                "Trackr will keep {unit} running in slice {:?}. To group it under KDE Applications, wait until it's safe to stop, then stop only this unit and relaunch Trackr to recreate it in {APPLICATION_SLICE}. Restarting the old unit keeps it in its old slice. KDE Processes will still show separate PIDs.",
                state.slice
            );
        }
    }
    if let Some(editor) = config.editor().filter(|_| backend.is_none()) {
        prepare_socket(&editor.owner_socket)?;
        if let Some((socket, _)) = config.broker() { prepare_socket(socket)?; }
    }
    let socket = if let Some(c) = &config.source_coexistence {
        runtime.backend_sources = Some(runtime.coexistence_profile(units, c, backend.is_none(), required, config_path).await?);
        c.legacy.herdr_socket.clone()
    } else if let SourceStart::LegacyRollback { legacy } = required {
        let receiver = runtime.primary();
        let status = runtime.herdr_status(receiver).await?;
        ensure!(status.running, "Rollback will not start or replace the original legacy receiver");
        canonical_native_path(&status.socket)?;
        let peer = peer_executable(&status.socket, receiver.exe, None).await?;
        ensure!(peer.incarnation().as_deref() == Some(legacy), "Original rollback receiver is no longer serving");
        runtime.snapshot(receiver, &status.socket).await?;
        status.socket
    } else if config.native_launch.as_ref().is_some_and(|l| l.client.is_some()) {
        let start = if backend.is_none() { ReceiverStart::Vacant } else { ReceiverStart::Never };
        let witness = runtime.installation_receiver(units, start).await?;
        let socket = PathBuf::from(&witness.normal.endpoint);
        runtime.backend_sources = Some(serde_json::to_string(&witness)?);
        socket
    } else {
        let socket = runtime.ensure_herdr(units).await?;
        if config.native_launch.is_some() {
            runtime.backend_sources = Some(serde_json::to_string(&single_witness(config).await?)?);
        }
        socket
    };
    if let (Some(editor), Some(state)) = (config.editor(), &backend) {
        verify_backend_env(config_path, config, runtime.backend_sources.as_deref(), &runtime.omp, state.pid)?;
        if state.identity().is_some() {
            runtime.verify_owner(state.pid, editor).await?;
        }
    }
    let reused_backend = match unprofiled {
        Some(reused) => reused,
        None => endpoint(&client, config.listen, expected_pid(backend.as_ref())).await? == Endpoint::Trackr,
    };
    if !reused_backend {
        // Recheck after Herdr startup: a listener may have appeared while we waited.
        let now = endpoint(&client, config.listen, expected_pid(backend.as_ref())).await?;
        if now == Endpoint::Absent && backend.is_none() {
            if let Some(editor) = config.editor() {
                prepare_socket(&editor.owner_socket)?;
                if let Some((socket, _)) = config.broker() { prepare_socket(socket)?; }
            }
            let args = vec![
                "--database".to_owned(),
                path_text(&config.database)?.to_owned(),
                "--workdir".to_owned(),
                path_text(&config.workdir)?.to_owned(),
                "--save-directory".to_owned(),
                path_text(&config.save_directory)?.to_owned(),
                "--listen".to_owned(),
                config.listen.to_string(),
                "--extension-state".to_owned(),
                path_text(&crate::install::extension_state_path(config_path))?.to_owned(),
            ];
            runtime
                .start(
                    &units.backend,
                    &units.description,
                    &config.backend,
                    &args,
                    Some(&socket),
                    false,
                )
                .await?;
        }
        let deadline = Instant::now() + READY_TIMEOUT;
        let mut last_error = String::from("No listener yet");
        loop {
            let state = runtime.state(&units.backend, &units.description).await?;
            match endpoint(&client, config.listen, expected_pid(state.as_ref())).await {
                Ok(Endpoint::Trackr) => break,
                Ok(Endpoint::Absent) => {}
                Err(error) => last_error = format!("{error:#}"),
            }
            if state.as_ref().is_none_or(UnitState::stopped) {
                return Err(runtime
                    .failure(
                        &units.backend,
                        &format!("Backend exited before becoming ready: {last_error}"),
                    )
                    .await);
            }
            if Instant::now() >= deadline {
                return Err(runtime
                    .failure(
                        &units.backend,
                        &format!("Backend was not ready within 25 seconds: {last_error}"),
                    )
                    .await);
            }
            sleep(POLL).await;
        }
    }
    if config.completion_checks.is_some() || config.mcp_approvals.is_some() {
        let state = runtime.state(&units.backend, &units.description).await?
            .context("No owned backend for the configured installation capabilities")?;
        verify_http_listener(state.pid, config.listen)?;
        verify_completion_profile(config, state.pid)?;
    }
    if let Some(editor) = config.editor() {
        let state = runtime.state(&units.backend, &units.description).await?
            .context("No owned backend for the configured editor")?;
        runtime.verify_owner(state.pid, editor).await?;
        verify_http_listener(state.pid, config.listen)?;
        verify_backend_env(config_path, config, runtime.backend_sources.as_deref(), &runtime.omp, state.pid)?;
    }
    if let SourceStart::LegacyRollback { legacy } = required {
        let peer = peer_executable(&socket, runtime.primary().exe, None).await?;
        ensure!(peer.incarnation().as_deref() == Some(legacy), "Legacy receiver changed during rollback");
        let state = runtime.state(&units.backend, &units.description).await?.context("No owned rollback backend")?;
        verify_http_listener(state.pid, config.listen)?;
    }
    if mode == LaunchMode::BackendOnly {
        println!(
            "Trackr backend {} at http://{} (no dashboard opened).",
            if reused_backend { "reused" } else { "ready" },
            config.listen,
        );
        return Ok(());
    }
    if let Some(origin) = origin.as_ref() {
        let source = serde_json::from_str(runtime.backend_sources.as_deref()
            .context("Missing authenticated installation receiver")?)?;
        select_origin_project(&client, config, &source, origin).await?;
    }
    let reused_dashboard = runtime.ensure_dashboard(units, &socket).await?;
    let pid = runtime.dashboard_ready(units).await?;
    ensure!(
        endpoint(&client, config.listen, expected_pid(runtime.state(&units.backend, &units.description).await?.as_ref())).await? == Endpoint::Trackr,
        "Backend disappeared while opening the dashboard; inspect journalctl --user -u {}",
        units.backend
    );
    if reused_dashboard {
        runtime.focus_dashboard(pid).await.context(
            "Trackr couldn't restore or focus the running dashboard. No second window was opened",
        )?;
    }
    println!(
        "Trackr dashboard {} at http://{} (backend {}).",
        if reused_dashboard { "reused" } else { "opened" },
        config.listen,
        if reused_backend { "reused" } else { "ready" }
    );
    Ok(())
}

struct CliOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn diagnostic(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .take(3000)
        .collect::<String>()
        .trim()
        .to_owned()
}

async fn checked_cli(command: Command) -> Result<Vec<u8>> {
    let output = cli(command).await?;
    ensure!(
        output.success,
        "Command rejected: {}",
        diagnostic(&output.stderr)
    );
    Ok(output.stdout)
}

// process::command intentionally discards stderr and has no environment controls.
// Lifecycle commands need both; retain its detached owner, output bounds and reaping.
async fn cli(mut command: Command) -> Result<CliOutput> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tokio::spawn(async move {
        let mut child = CommandChild::spawn(&mut command)
            .context("Could not execute desktop lifecycle command")?;
        let stdout = child.take_stdout().context("Missing command stdout")?;
        let stderr = child.take_stderr().context("Missing command stderr")?;
        let mut stdout = tokio::spawn(async move {
            let mut bytes = Vec::new();
            stdout.take(MAX_OUTPUT + 1).read_to_end(&mut bytes).await?;
            Ok::<_, io::Error>(bytes)
        });
        let mut stderr = tokio::spawn(async move {
            let mut bytes = Vec::new();
            stderr.take(MAX_OUTPUT + 1).read_to_end(&mut bytes).await?;
            Ok::<_, io::Error>(bytes)
        });
        let deadline = Instant::now() + CLI_TIMEOUT;
        let completed = loop {
            match child.exited() {
                Ok(true) => break Ok(()),
                Err(error) => break Err(anyhow::Error::from(error)),
                Ok(false) => {}
            }
            if Instant::now() >= deadline {
                break Err(anyhow::anyhow!(
                    "Desktop lifecycle command timed out after 5 seconds"
                ));
            }
            sleep(Duration::from_millis(20)).await;
        };
        let cleanup = child.finish().await;
        let output = timeout(Duration::from_secs(1), async {
            Ok::<_, anyhow::Error>(((&mut stdout).await??, (&mut stderr).await??))
        })
        .await;
        stdout.abort();
        stderr.abort();
        let status = cleanup.context("Could not clean up desktop lifecycle command")?;
        completed?;
        let (stdout, stderr) = output.context("Lifecycle command output did not close")??;
        ensure!(
            stdout.len() <= MAX_OUTPUT as usize && stderr.len() <= MAX_OUTPUT as usize,
            "Lifecycle command output exceeded 4 MiB"
        );
        Ok(CliOutput {
            success: status.success(),
            stdout,
            stderr,
        })
    })
    .await
    .context("Lifecycle command owner stopped unexpectedly")?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dashboard_fixture() -> (tempfile::TempDir, Runtime, Units) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let config = LaunchConfig {
            backend: env::current_exe().unwrap(), dashboard: env::current_exe().unwrap(),
            database: root.join("tasks.sqlite"), workdir: root.clone(),
            save_directory: root.join("saves"), listen: "127.0.0.1:12345".parse().unwrap(),
            herdr_session: None, title: "Dashboard lifecycle fixture".into(),
            native_editor: None, source_coexistence: None, native_launch: None,
            completion_checks: None, mcp_approvals: None,
        };
        let units = Units::for_config(&root.join("launch.json"), &config).unwrap();
        fs::write(root.join("description"), &units.description).unwrap();
        fs::write(root.join("pid"), std::process::id().to_string()).unwrap();
        let systemctl = root.join("systemctl");
        // This disposable manager never contacts systemd, Foot or a compositor.
        // Inactive/deactivating units are collected after their next observation.
        fs::write(&systemctl, r#"#!/bin/sh
set -eu
root=${0%/*}
case "$2" in
    list-units)
        if [ -f "$root/state" ]; then
            for unit do :; done
            printf '%s loaded\n' "$unit"
        fi
        ;;
    show)
        if [ ! -f "$root/state" ]; then
            printf 'LoadState=not-found\n'
            exit
        fi
        state=$(cat "$root/state")
        printf 'LoadState=loaded\nActiveState=%s\nSubState=running\nMainPID=%s\nDescription=%s\nSlice=%s\n' \
            "$state" "$(cat "$root/pid")" "$(cat "$root/description")" 'app-herdr\x2dtrackr.slice'
        case "$state" in inactive|deactivating) rm "$root/state";; esac
        ;;
    reset-failed) rm "$root/state" ;;
    *) exit 1 ;;
esac
"#).unwrap();
        let systemd_run = root.join("systemd-run");
        fs::write(&systemd_run, r#"#!/bin/sh
set -eu
root=${0%/*}
printf 'start\n' >> "$root/starts"
printf 'active\n' > "$root/state"
"#).unwrap();
        for path in [&systemctl, &systemd_run] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let runtime = Runtime {
            config, path: "/usr/bin".into(), home: root.clone(), herdr: root.join("herdr"),
            omp: root.join("omp"), foot: Some(root.join("unused-foot")),
            systemctl, systemd_run, journalctl: "/bin/true".into(),
            unset: BTreeSet::new(), forwarded: Vec::new(), backend_sources: None,
        };
        (directory, runtime, units)
    }

    #[tokio::test]
    async fn dashboard_launch_rechecks_state_after_backend_qualification() {
        for terminal_state in ["absent", "deactivating", "inactive", "failed"] {
            let (directory, runtime, units) = dashboard_fixture();
            let root = directory.path();
            fs::write(root.join("state"), "active").unwrap();
            // The old preflight decision would keep this Some until readiness,
            // even if backend/receiver qualification outlived the old dashboard.
            assert!(runtime.reusable_state(&units.dashboard, &units.description).await.unwrap().is_some());
            if terminal_state == "absent" {
                fs::remove_file(root.join("state")).unwrap();
            } else {
                fs::write(root.join("state"), terminal_state).unwrap();
            }
            assert!(!runtime.ensure_dashboard(&units, &root.join("herdr.sock")).await.unwrap());
            assert_eq!(fs::read_to_string(root.join("starts")).unwrap(), "start\n");
            // A live unit appearing during qualification is reused, not duplicated.
            assert!(runtime.ensure_dashboard(&units, &root.join("herdr.sock")).await.unwrap());
            assert_eq!(fs::read_to_string(root.join("starts")).unwrap(), "start\n");
        }
    }

    #[tokio::test]
    async fn dashboard_launch_rechecks_ownership_before_reuse_or_start() {
        let (directory, runtime, units) = dashboard_fixture();
        let root = directory.path();
        fs::write(root.join("state"), "active").unwrap();
        assert!(runtime.reusable_state(&units.dashboard, &units.description).await.unwrap().is_some());
        fs::write(root.join("description"), "another launch configuration").unwrap();
        let error = runtime.ensure_dashboard(&units, &root.join("herdr.sock")).await.unwrap_err();
        assert!(error.to_string().contains("belongs to a different launcher configuration"));
        assert!(!root.join("starts").exists());
    }

    #[tokio::test]
    async fn dashboard_startup_crash_is_reported_without_relaunch() {
        for terminal_state in ["absent", "failed", "deactivating"] {
            let (directory, runtime, units) = dashboard_fixture();
            let root = directory.path();
            assert!(!runtime.ensure_dashboard(&units, &root.join("herdr.sock")).await.unwrap());
            if terminal_state == "absent" {
                fs::remove_file(root.join("state")).unwrap();
            } else {
                fs::write(root.join("state"), terminal_state).unwrap();
            }
            let error = runtime.dashboard_ready(&units).await.unwrap_err();
            assert!(error.to_string().contains("The native dashboard exited during startup"));
            assert_eq!(fs::read_to_string(root.join("starts")).unwrap(), "start\n");
        }
    }

    #[tokio::test]
    async fn current_project_api_is_recognized_as_trackr() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (paths, mut requested) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let paths = paths.clone();
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    let mut request = [0; 2048];
                    let size = stream.read(&mut request).await.unwrap_or(0);
                    if size == 0 {
                        return;
                    }
                    let request = String::from_utf8_lossy(&request[..size]);
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or_default();
                    let _ = paths.send(path.to_owned());
                    let body = match path {
                        "/api/projects" => {
                            r#"{"projects":[{"id":"00000000-0000-0000-0000-000000000000","name":"Project 1","max_parallel_tasks":1,"max_agents":16,"workspace_binding":{"status":"unbound","revision":0,"endpoint":null,"server_incarnation":null,"workspace_id":null,"cwd":null,"observed_name":null,"error":null,"candidates":[],"operation":null}}],"selected_project_id":"00000000-0000-0000-0000-000000000000"}"#
                        }
                        "/api/queue?project_id=00000000-0000-0000-0000-000000000000" => {
                            r#"{"playing":false,"active_task_ids":[],"error":null,"ask_user_prompt":null,"user_presence":{"mode":"active"},"maintenance":{"operation_id":null},"usage":{"policy":{"enabled":false,"five_hour_percent":95,"weekly_percent":95},"paused":false,"checked_at_ms":null,"next_check_at_ms":null,"resume_at_ms":null,"windows":[],"error":null}}"#
                        }
                        _ => {
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                )
                                .await;
                            return;
                        }
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();

        assert_eq!(endpoint(&client, address, None).await.unwrap(), Endpoint::Trackr);
        assert_eq!(requested.recv().await.unwrap(), "/api/projects");
        assert_eq!(
            requested.recv().await.unwrap(),
            "/api/queue?project_id=00000000-0000-0000-0000-000000000000"
        );
        server.abort();
    }

    #[tokio::test]
    async fn foreign_http_listener_is_not_treated_as_absent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    let mut request = [0; 1024];
                    let _ = stream.read(&mut request).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        )
                        .await;
                });
            }
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        assert!(endpoint(&client, address, None).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn unresponsive_http_listener_is_not_treated_as_absent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut connections = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                connections.push(stream);
            }
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        assert!(endpoint(&client, address, None).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn launch_lock_never_follows_a_symlink() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("launch.json");
        let target = directory.path().join("unrelated");
        fs::write(&target, b"preserve me").unwrap();
        std::os::unix::fs::symlink(&target, directory.path().join("launch.json.launch.lock"))
            .unwrap();
        assert!(LaunchLock::acquire(&config).await.is_err());
        assert_eq!(fs::read(target).unwrap(), b"preserve me");
    }
}

#[cfg(test)]
mod native_editor_tests {
    use super::*;

    #[test]
    fn backend_reuse_cannot_silently_switch_or_drop_goal_checker() {
        let manifest = Path::new("/private/goals");
        let old = "a".repeat(64);
        let new = "b".repeat(64);
        let proc_env = format!("{CHECKS_PATH_ENV}=/private/goals\0{CHECKS_DIGEST_ENV}={old}\0");
        assert!(verify_completion_binding(proc_env.as_bytes(), Some(manifest), Some(&old)).is_ok());
        assert!(verify_completion_binding(proc_env.as_bytes(), Some(manifest), Some(&new)).is_err());
        assert!(verify_completion_binding(proc_env.as_bytes(), None, None).is_err());
        assert!(verify_completion_binding(b"", Some(manifest), Some(&old)).is_err());
        assert!(verify_completion_binding(b"", None, None).is_ok());
    }

    #[test]
    fn installed_selector_is_explicit_and_pins_both_executables() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let ed = NativeEditor { herdr: root.join("herdr"), omp: root.join("omp"),
            owner_socket: root.join("owner.sock"), herdr_socket: root.join("cfg/herdr/sessions/private/herdr.sock") };
        fs::write(&ed.herdr, b"guarded Herdr").unwrap();
        fs::write(&ed.omp, b"real OMP").unwrap();
        fs::create_dir(root.join("trackr-pane-bin")).unwrap();
        fs::hard_link(&ed.herdr, root.join("trackr-pane-bin/omp")).unwrap();
        let ordinary = serde_json::json!({"broker_socket":root.join("broker.sock"), "model":"fixture/model",
            "herdr_sha256":format!("{:x}", Sha256::digest(b"guarded Herdr"))});
        let original: NativeLaunch = serde_json::from_value(ordinary.clone()).unwrap();
        assert_eq!(serde_json::to_value(&original).unwrap(), ordinary);
        assert!(original.selection(None).unwrap().is_none());
        assert!(original.selection(Some("private")).is_err());
        let mut installed = original.clone();
        installed.client = Some(NativeClient::Installation);
        assert!(installed.selection(Some("private")).is_err());
        installed.omp_sha256 = Some(format!("{:x}", Sha256::digest(b"real OMP")));
        for invalid in [None, Some(""), Some("default"), Some("../private"), Some("-private")] {
            assert!(installed.selection(invalid).is_err());
        }
        assert!(installed.selection(Some("private")).unwrap().is_some());
        let mut value = serde_json::to_value(&installed).unwrap();
        for invalid in [serde_json::Value::Null, "ordinary".into(), "private".into()] {
            value["client"] = invalid;
            assert!(serde_json::from_value::<NativeLaunch>(value.clone()).is_err());
        }
        let mut omitted = installed.clone();
        omitted.client = None;
        assert!(omitted.selection(None).is_err());
        let config = LaunchConfig {
            backend: root.join("backend"), dashboard: root.join("tui"), database: root.join("db"),
            workdir: root.clone(), save_directory: root.join("saves"), listen:"127.0.0.1:12345".parse().unwrap(),
            herdr_session: Some("private".into()), title: "test".into(), native_editor: Some(ed.clone()),
            source_coexistence: None, native_launch: Some(installed.clone()),
            completion_checks: None,
            mcp_approvals: None,
        };
        // No PATH mutation: this private file is not installed as the login's `herdr`.
        assert_eq!(installed.validate(&config).is_ok(), unsafe { libc::geteuid() } != 0);
        installed.omp_sha256 = Some(installed.herdr_sha256.clone());
        assert!(installed.selection(Some("private")).is_err());
        installed.omp_sha256 = Some("0".repeat(64));
        assert!(installed.validate(&config).is_err());
    }

    #[tokio::test]
    async fn installed_render_client_cannot_follow_a_rebound_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("herdr-client.sock");
        let original = tokio::net::UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let exe = env::current_exe().unwrap();
        let birth = ProcessIdentity::read(std::process::id()).unwrap().incarnation().unwrap();
        assert!(pinned_renderer(&path, &exe, "different").await.is_err());
        let (_inode, target, _peer) = pinned_renderer(&path, &exe, &birth).await.unwrap();
        fs::remove_file(&path).unwrap();
        let _replacement = tokio::net::UnixListener::bind(&path).unwrap();
        drop(original);
        assert!(tokio::net::UnixStream::connect(&target).await.is_err());
        assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
    }

    #[tokio::test]
    async fn editor_backend_service_enforces_owner_credentials_before_readiness() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let probe = env::current_exe().unwrap();
        let editor = NativeEditor {
            herdr: root.join("herdr"), omp: root.join("omp"),
            herdr_socket: root.join("native.sock"), owner_socket: root.join("owner.sock"),
        };
        // Stand in only for systemd-run: apply the two explicit authority settings
        // to an empty environment, then exec the entire service command unmodified.
        // In particular the manager does NOT set no_new_privs or clear any caps.
        let manager = root.join("systemd-run");
        fs::write(&manager, r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "${0%/*}/service-args"
while [ "$#" -gt 0 ]; do
    case "$1" in
        --setenv=TRACKR_CONTEXT_TRUSTED_LOCAL_SOCKET=*) socket=${1#*=TRACKR_CONTEXT_TRUSTED_LOCAL_SOCKET=} ;;
        --setenv=TASK_TRACKER_API_URL=*) origin=${1#*=TASK_TRACKER_API_URL=} ;;
        --) shift; break ;;
    esac
    shift
done
fixture=${0%/*}
printf '%s' "$1" > "$fixture/service-entry"
exec /usr/bin/env -i TRACKR_TEST_EDITOR_DIR="$fixture" TRACKR_CONTEXT_TRUSTED_LOCAL_SOCKET="${socket-}" TASK_TRACKER_API_URL="${origin-}" "$@"
"#).unwrap();
        fs::set_permissions(&manager, fs::Permissions::from_mode(0o700)).unwrap();
        let mut runtime = Runtime {
            config: LaunchConfig {
                backend: probe.clone(), dashboard: root.join("dashboard"), database: root.join("tasks.sqlite"),
                workdir: root.clone(), save_directory: root.join("saves"), listen: "127.0.0.1:12345".parse().unwrap(),
                herdr_session: None, title: "Disposable editor".into(), native_editor: Some(editor.clone()),
                source_coexistence: None,
                native_launch: None,
                completion_checks: None,
                mcp_approvals: None,
            },
            path: "/usr/bin".into(), home: root.clone(), herdr: editor.herdr, omp: editor.omp, foot: None,
            systemctl: root.join("unused-systemctl"), systemd_run: manager, journalctl: "/bin/true".into(),
            unset: BTreeSet::new(), forwarded: Vec::new(), backend_sources: None,
        };
        let args = ["--ignored", "--exact", "launcher::native_editor_tests::editor_service_owner_probe", "--nocapture"]
            .map(str::to_owned);
        runtime.start("fixture-backend.service", "Disposable editor", &probe, &args, Some(&editor.herdr_socket), false)
            .await.unwrap();
        assert!(root.join("probe-finished").is_file(), "the disposable service probe did not run");
        // A fully hardened CI parent may already have the desired credentials.
        // Even there, a bare exec that relies on the manager's defaults is not a boundary.
        assert_ne!(fs::read(root.join("service-entry")).unwrap(), probe.as_os_str().as_bytes());

        // Inspect the exact transient-unit inputs, independently of the invoking
        // shell's environment. Only the backend gets the witness/model; only the
        // receiver gets the real executable for agent.start.
        let broker = root.join("launch.sock");
        runtime.config.native_launch = Some(NativeLaunch {
            broker_socket: broker.clone(), model: "fixture/model".into(), herdr_sha256: "0".repeat(64),
            client: None, omp_sha256: None,
        });
        runtime.backend_sources = Some("witness".into());
        for (name, backend, receiver) in [("backend", true, false), ("herdr", false, true), ("dashboard", false, false)] {
            runtime.start(&format!("fixture-{name}.service"), "Disposable service", Path::new("/usr/bin/true"), &[],
                (!receiver).then_some(editor.herdr_socket.as_path()), false).await.unwrap();
            let args = fs::read_to_string(root.join("service-args")).unwrap();
            let contains = |key, value: &str| args.lines().any(|l| l == format!("--setenv={key}={value}"));
            assert_eq!(contains(crate::native_launch::SOCKET, broker.to_str().unwrap()), backend || receiver);
            assert_eq!(contains(crate::native_launch::MODEL, "fixture/model"), backend);
            assert_eq!(contains(SOURCES_ENV, "witness"), backend);
            assert_eq!(contains(PRIVATE_OMP, runtime.omp.to_str().unwrap()), receiver);
            assert_eq!(contains("HERDR_SOCKET_PATH", editor.herdr_socket.to_str().unwrap()), !receiver);
        }

        // Only the private receiver's bare pane path goes to the broker. The
        // backend keeps the original OMP for the legacy role and a separate
        // exact private OMP; dashboard and legacy receiver get no broker.
        let ed = NativeEditor { herdr: root.join("staged/herdr"), omp: root.join("staged/omp"),
            herdr_socket: root.join("private.sock"), owner_socket: root.join("owner.sock") };
        runtime.config.native_editor = None;
        runtime.config.native_launch = None;
        runtime.config.source_coexistence = Some(SourceCoexistence {
            legacy: LegacySource { herdr: runtime.herdr.clone(), herdr_socket: editor.herdr_socket.clone(), sha256: "a".repeat(64) },
            private_session: "private".into(), private_herdr_sha256: "b".repeat(64),
            private_omp_sha256: Some("c".repeat(64)),
            private_launch: Some(PrivateLaunch { broker_socket: broker.clone(), model: "private/model".into() }),
            legacy_history: None,
            native_editor: ed.clone(),
        });
        for name in ["private-herdr", "backend", "herdr", "dashboard"] {
            let private = name == "private-herdr";
            let backend = name == "backend";
            runtime.start(&format!("fixture-{name}.service"), "Paired service", Path::new("/usr/bin/true"), &[],
                backend.then_some(editor.herdr_socket.as_path()), false).await.unwrap();
            let args = fs::read_to_string(root.join("service-args")).unwrap();
            let key = |key: &str| args.lines().find_map(|l| l.strip_prefix("--setenv=")?.split_once('=')
                .filter(|(k, _)| *k == key).map(|(_, value)| value));
            assert_eq!(key(crate::native_launch::SOCKET), (private || backend).then(|| broker.to_str().unwrap()));
            assert_eq!(key(crate::native_launch::MODEL), backend.then_some("private/model"));
            assert_eq!(key(SOURCES_ENV), backend.then_some("witness"));
            assert_eq!(key(PRIVATE_OMP), (private || backend).then(|| ed.omp.to_str().unwrap()));
            assert_eq!(key("TRACKR_OMP_BIN"), (if private { &ed.omp } else { &runtime.omp }).to_str());
            if private {
                assert_eq!(env::split_paths(key("PATH").unwrap()).next().as_deref(), ed.omp.parent());
            }
        }
    }

    #[tokio::test]
    #[ignore = "Disposable service entry point for editor_backend_service_enforces_owner_credentials_before_readiness"]
    async fn editor_service_owner_probe() {
        use tokio::io::AsyncWriteExt;
        let fixture = env::var_os("TRACKR_TEST_EDITOR_DIR").expect("requires the disposable manager");
        let root = Path::new(&fixture);
        let socket = PathBuf::from(env::var_os(crate::context_client::TRUSTED_LOCAL_SOCKET).unwrap());
        assert_eq!(socket, root.join("owner.sock"), "refusing non-fixture socket");
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let field = |name: &str| status.lines().find_map(|line| line.strip_prefix(name)).unwrap().trim();
        assert_eq!(field("NoNewPrivs:"), "1", "backend could acquire new privileges on exec");
        let uid = unsafe { libc::geteuid() };
        for name in ["CapInh:", "CapAmb:", "CapPrm:", "CapEff:"] {
            if uid != 0 || matches!(name, "CapInh:" | "CapAmb:") {
                assert_eq!(u64::from_str_radix(field(name), 16).unwrap(), 0, "{name} survived service exec");
            }
        }
        let origin = env::var("TASK_TRACKER_API_URL").unwrap();
        crate::inspection::start_operator_listener(&root.join("tasks.sqlite"), root, &origin);
        if uid == 0 {
            assert!(!socket.exists(), "root must never acquire owner authority");
        } else {
            let meta = fs::symlink_metadata(&socket).unwrap();
            assert!(meta.file_type().is_socket() && meta.uid() == uid && meta.mode() & 0o7777 == 0o600);
            let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
            assert_eq!(stream.peer_cred().unwrap().pid(), Some(std::process::id() as i32));
            let request = serde_json::json!({
                "v":"trackr.owner/1","api_url":"http://127.0.0.1:54321",
                "request":{"project_id":uuid::Uuid::new_v4(),"owner":{"kind":"managed","agent_id":uuid::Uuid::new_v4()},
                    "op":"add","expected_revision":0,"text":"must not be stored"}
            });
            stream.write_all(format!("{request}\n").as_bytes()).await.unwrap();
            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).await.unwrap();
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&reply).unwrap(),
                serde_json::json!({"v":"trackr.owner/1","error":"denied"}));
        }
        fs::write(root.join("probe-finished"), b"").unwrap();
    }

    #[tokio::test]
    async fn listener_from_same_login_still_requires_exact_process_and_executable() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("owner.sock");
        let _listener = tokio::net::UnixListener::bind(&path).unwrap();
        let pid = std::process::id();
        let exe = std::env::current_exe().unwrap();
        peer_executable(&path, &exe, Some(pid)).await.unwrap();
        assert!(peer_executable(&path, &exe, Some(0)).await.is_err());
        assert!(peer_executable(&path, Path::new("/bin/sh"), Some(pid)).await.is_err());
    }

    #[test]
    fn omitted_editor_preserves_legacy_fingerprint_but_null_is_not_an_opt_out() {
        let legacy = r#"{"backend":"/b","dashboard":"/d","database":"/db","workdir":"/w","save_directory":"/s","listen":"127.0.0.1:8000","herdr_session":null,"title":"test"}"#;
        let config: LaunchConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(serde_json::to_string(&config).unwrap(), legacy);
        let mut json = serde_json::to_value(config).unwrap();
        for field in ["native_editor", "native_launch"] {
            json[field] = serde_json::Value::Null;
            assert!(serde_json::from_value::<LaunchConfig>(json.clone()).is_err());
            json.as_object_mut().unwrap().remove(field);
        }
    }

    #[test]
    fn normal_launch_never_masks_an_earlier_stock_client_with_private_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let stock = path.join("stock");
        let selected = path.join("selected");
        for d in [&stock, &selected] {
            fs::create_dir(d).unwrap();
            fs::write(d.join("herdr"), b"").unwrap();
            fs::set_permissions(d.join("herdr"), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let herdr = selected.join("herdr");
        assert!(normal_client_on_path(&env::join_paths([&stock, &selected]).unwrap(), &herdr).is_err());
        assert!(normal_client_on_path(std::ffi::OsStr::new("."), &herdr).is_err());
        normal_client_on_path(&env::join_paths([&selected, &stock]).unwrap(), &herdr).unwrap();
    }

    #[test]
    fn reboot_accepts_a_witnessed_omp_neighbor_but_not_an_unknown_launch() {
        use serde_json::json;
        let mut inventory = json!({"panes":[{"pane_id":"w1:p1"},{"pane_id":"w1:p2","agent":"omp",
            "occupancy_id":uuid::Uuid::new_v4(),"agent_session":{"source":"herdr:omp","kind":"path","value":"/work/session.jsonl"}}]});
        check_recovery_panes(&inventory, true).unwrap();
        assert!(check_recovery_panes(&inventory, false).is_err());
        inventory["panes"][0]["launch_pending"] = json!(true);
        assert!(check_recovery_panes(&inventory, true).is_err());
        inventory["panes"][0]["launch_pending"] = json!(false);
        inventory["panes"][1]["agent_session"] = json!(null);
        assert!(check_recovery_panes(&inventory, true).is_err());
    }

    #[test]
    fn terminal_restore_requires_the_enrolled_workspace_set() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(r#"
            CREATE TABLE project_workspace_bindings(endpoint, incarnation, workspace_id, binding);
            CREATE TABLE maintenance(operation_id);
            CREATE TABLE project_workspace_operations(state);
            INSERT INTO project_workspace_bindings VALUES('/s','old','w1',
                '{"status":"disconnected","server_incarnation":"old","endpoint":"/s","durable_id":"a","cwd":"/home","observed_name":"Main"}');
        "#).unwrap();
        let saved = serde_json::json!({"id":"w1","durable_id":"a","identity_cwd":"/home","custom_name":"Main"});
        let restore = |rows| saved_receiver(&db, "/s", &serde_json::to_vec(&serde_json::json!({"workspaces":rows})).unwrap());
        assert_eq!(restore(vec![saved.clone()]).unwrap(), "old");
        assert!(restore(vec![saved.clone(),saved.clone()]).is_err());
        let mut foreign = saved.clone();
        foreign["durable_id"] = "other".into();
        assert!(restore(vec![foreign]).is_err());
        db.execute("INSERT INTO maintenance VALUES('in progress')", []).unwrap();
        assert!(restore(vec![saved]).is_err());
    }

    #[test]
    fn private_start_reclaims_only_proven_stale_socket_files() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("named");
        let socket = session.join("herdr.sock");
        let start = || vacant_session(&socket, SessionUse::Start);
        let inspect = || vacant_session(&socket, SessionUse::Inspect);
        start().unwrap();
        inspect().unwrap();
        fs::create_dir(&session).unwrap();
        start().unwrap();
        inspect().unwrap();

        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(start().is_err());
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(listener);
        let stale = fs::symlink_metadata(&socket).unwrap().ino();
        assert!(inspect().is_err());
        assert!(vacant(&socket).is_err());
        assert_eq!(fs::symlink_metadata(&socket).unwrap().ino(), stale);

        fs::write(session.join("session.json"), b"preserve").unwrap();
        assert!(start().is_err());
        assert_eq!(fs::read(session.join("session.json")).unwrap(), b"preserve");
        assert_eq!(fs::symlink_metadata(&socket).unwrap().ino(), stale);
        fs::remove_file(session.join("session.json")).unwrap();
        start().unwrap();
        assert!(!socket.exists());

        fs::write(&socket, b"not a socket").unwrap();
        assert!(start().is_err());
        assert_eq!(fs::read(&socket).unwrap(), b"not a socket");
        std::os::unix::fs::symlink(&session, dir.path().join("alias")).unwrap();
        assert!(vacant_session(&dir.path().join("alias/herdr.sock"), SessionUse::Start).is_err());
    }

    #[test]
    fn private_start_preserves_bound_and_backlogged_sockets_without_waiting() {
        use socket2::{Domain, SockAddr, Socket, Type};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("herdr.sock");
        let address = SockAddr::unix(&path).unwrap();
        let server = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        server.bind(&address).unwrap();
        let original = fs::symlink_metadata(&path).unwrap().ino();
        assert!(prepare_socket(&path).is_err());
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), original);

        server.listen(0).unwrap();
        let _queued = std::os::unix::net::UnixStream::connect(&path).unwrap();
        let extra = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        extra.set_nonblocking(true).unwrap();
        assert_eq!(extra.connect(&address).unwrap_err().kind(), io::ErrorKind::WouldBlock);

        let (tx, rx) = std::sync::mpsc::channel();
        let target = path.clone();
        let worker = std::thread::spawn(move || tx.send(prepare_socket(&target)));
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(server);
        worker.join().unwrap().unwrap();
        assert!(result.expect("probe waited for an accept slot").is_err());
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), original);
    }

    #[test]
    fn private_start_never_removes_a_live_datagram_or_follows_a_socket_alias() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owner.sock");
        let alias = dir.path().join("alias.sock");
        prepare_socket(&path).unwrap();
        prepare_socket(&dir.path().join("missing/owner.sock")).unwrap();
        let bound = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        assert!(prepare_socket(&path).is_err());
        drop(bound);
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        assert!(prepare_socket(&alias).is_err());
        assert!(alias.is_symlink() && path.exists());
    }

    #[test]
    fn backend_registry_and_private_omp_are_never_forwarded() {
        assert!([SOURCES_ENV, PRIVATE_OMP, crate::native_launch::SOCKET, crate::native_launch::MODEL,
            "BUN_BE_BUN"].into_iter().all(identity_variable));
        assert!(process_env(b"OTHER=1\0TRACKR_NATIVE_SOURCES_V1=x\0TRACKR_NATIVE_SOURCES_V1=y\0", SOURCES_ENV).is_err());
        assert_eq!(process_env(b"TRACKR_NATIVE_SOURCES_V1_OTHER=x\0", SOURCES_ENV).unwrap(), None);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        verify_http_listener(std::process::id(), listener.local_addr().unwrap()).unwrap();
        assert!(verify_http_listener(0, listener.local_addr().unwrap()).is_err());
    }

    #[test]
    fn legacy_history_reads_only_the_pinned_image_for_the_original_database_and_peer() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("main.db");
        File::create(&primary).unwrap();
        let meta = fs::metadata(&primary).unwrap();
        let directory = dir.path().join("runtime-history");
        fs::DirBuilder::new().mode(0o700).create(&directory).unwrap();
        let seed = directory.join("seed");
        rusqlite::Connection::open(&seed).unwrap().execute_batch("CREATE TABLE witness(v); INSERT INTO witness VALUES(7)").unwrap();
        let sha256 = format!("{:x}", Sha256::digest(fs::read(&seed).unwrap()));
        let backup = directory.join(format!("{sha256}.sqlite3"));
        fs::rename(seed, &backup).unwrap();
        fs::set_permissions(&backup, fs::Permissions::from_mode(0o400)).unwrap();
        let peer = SourceDescriptor { herdr: dir.path().join("herdr"), sha256: "a".repeat(64),
            endpoint: "legacy".into(), incarnation: format!("{}:1:1", uuid::Uuid::new_v4()) };
        let proof = LegacyHistory { backup: backup.clone(), sha256, legacy_incarnation: peer.incarnation.clone(),
            database_dev: meta.dev(), database_ino: meta.ino() };
        let pinned = proof.open(&primary, &peer).unwrap();
        let other = SourceDescriptor { incarnation: format!("{}:1:1", uuid::Uuid::new_v4()), ..peer.clone() };
        assert!(proof.open(&primary, &other).is_err());
        let other_db = dir.path().join("other.db");
        File::create(&other_db).unwrap();
        assert!(proof.open(&other_db, &peer).is_err());
        fs::remove_file(&backup).unwrap();
        fs::write(&backup, b"replacement").unwrap();
        fs::set_permissions(&backup, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(proof.open(&primary, &peer).is_err());
        assert_eq!(pinned.query_row("SELECT v FROM witness", [], |r| r.get::<_, i64>(0)).unwrap(), 7);
    }

    #[test]
    fn coexistence_requires_a_named_private_slot_and_explicit_pins() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = dir.path().join("herdr");
        fs::write(&herdr, b"test").unwrap();
        fs::set_permissions(&herdr, fs::Permissions::from_mode(0o700)).unwrap();
        let digest = format!("{:x}", Sha256::digest(b"test"));
        let mut c = SourceCoexistence {
            legacy: LegacySource { herdr: herdr.clone(), herdr_socket: dir.path().join("old.sock"), sha256: digest.clone() },
            private_session: "guarded".into(), private_herdr_sha256: digest,
            private_omp_sha256: None, private_launch: None,
            legacy_history: None,
            native_editor: NativeEditor { herdr, omp: dir.path().join("omp"),
                herdr_socket: dir.path().join("private.sock"), owner_socket: dir.path().join("owner.sock") },
        };
        c.validate(None).unwrap();
        let old = serde_json::to_value(&c).unwrap();
        assert!(old.get("private_omp_sha256").is_none() && old.get("private_launch").is_none());
        let omp = &c.native_editor.omp;
        fs::write(omp, b"selected OMP").unwrap();
        fs::set_permissions(omp, fs::Permissions::from_mode(0o500)).unwrap();
        let pin = format!("{:x}", Sha256::digest(b"selected OMP"));
        let mut staged = c.clone();
        staged.private_omp_sha256 = Some(pin);
        assert!(staged.validate(None).is_err());
        staged.private_launch = Some(PrivateLaunch { broker_socket: dir.path().join("broker.sock"), model: "fixture/model".into() });
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(staged.validate(None).is_err()); // absent required pane launcher
        fs::create_dir(dir.path().join("trackr-pane-bin")).unwrap();
        fs::hard_link(&c.native_editor.herdr, dir.path().join("trackr-pane-bin/omp")).unwrap();
        // Root has no trusted-local owner authority even with the right files.
        assert_eq!(staged.validate(None).is_ok(), unsafe { libc::geteuid() } != 0);
        staged.private_omp_sha256 = Some("0".repeat(64));
        assert!(staged.validate(None).is_err());
        assert_eq!(fs::read(&c.legacy.herdr).unwrap(), b"test");
        assert_eq!(fs::read(omp).unwrap(), b"selected OMP");
        assert!(c.validate(Some("guarded")).is_err());
        c.private_session = "default".into();
        assert!(c.validate(None).is_err());
        c.private_session = "guarded".into();
        c.private_herdr_sha256.make_ascii_uppercase();
        assert!(c.validate(None).is_err());
        c.private_herdr_sha256.make_ascii_lowercase();
        c.legacy.herdr_socket = c.native_editor.herdr_socket.clone();
        assert!(c.validate(None).is_err());
    }
}
