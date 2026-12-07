use std::{
    collections::{BTreeMap, BTreeSet},
    env,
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
    native_sources::{ENV as SOURCES_ENV, SourceDescriptor, SourceProfile},
    process::{CommandChild, ProcessIdentity},
    types::{ProjectList, QueueState},
};

const CLI_TIMEOUT: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(25);
const POLL: Duration = Duration::from_millis(200);
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;
const EDITOR_EXEC: [&str; 5] = ["/usr/bin/setpriv", "--inh-caps=-all", "--ambient-caps=-all", "--no-new-privs", "--"];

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
pub struct LegacySource {
    pub herdr: PathBuf,
    pub herdr_socket: PathBuf,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceCoexistence {
    pub legacy: LegacySource,
    pub private_session: String,
    pub private_herdr_sha256: String,
    pub native_editor: NativeEditor,
}

fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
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
        if config.editor().is_some() {
            // Validate the inode that supplied the bytes, not a later path lookup.
            trusted_profile_config(&meta)?;
        }
        Ok(config)
    }

    fn editor(&self) -> Option<&NativeEditor> {
        self.native_editor.as_ref().or_else(|| self.source_coexistence.as_ref().map(|s| &s.native_editor))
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
    let cfg = LaunchConfig::load(&path).context("Read installation profile under database ownership")?;
    let current = Authority::installation();
    let (pair, registry) = match (cfg.source_coexistence.as_ref(), current) {
        (None, Authority::Single) => return Ok(()),
        (Some(c), Authority::Pair(registry)) => (c, registry),
        _ => bail!("Launcher source selection differs from the installed profile; no database writes admitted"),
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
        && env::var_os(crate::context_client::TRUSTED_LOCAL_SOCKET).as_deref() == Some(ed.owner_socket.as_os_str()),
        "Launcher source selection differs from the installed profile; no database writes admitted");
    Ok(())
}

fn session_name(session: &str) -> bool {
    !session.is_empty() && !session.starts_with('-')
        && session.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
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
    ensure!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "Herdr SHA-256 pin must be 64 lowercase hexadecimal characters");
    let mut hasher = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hasher)?;
    ensure!(format!("{:x}", hasher.finalize()) == digest, "Configured Herdr SHA-256 mismatch: {}", path.display());
    Ok(())
}

impl SourceCoexistence {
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
        executable(&self.legacy.herdr)?;
        require_digest(&self.legacy.herdr, &self.legacy.sha256)?;
        require_digest(&ed.herdr, &self.private_herdr_sha256)
    }
}

fn trusted_profile_config(meta: &fs::Metadata) -> Result<()> {
    ensure!(meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
        "Editor profile requires a login-owned launch configuration not writable by others");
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
        "Configured native socket is served by a different executable; refusing reuse without replacing it");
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

async fn verified_descriptor(receiver: Receiver<'_>, digest: &str, omp: Option<&Path>) -> Result<SourceDescriptor> {
    let socket = receiver.socket.context("Missing configured socket")?;
    canonical_native_path(socket)?;
    let meta = fs::symlink_metadata(socket)?;
    ensure!(meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() }, "Native socket is not login-owned");
    let peer = peer_executable(socket, receiver.exe, None).await?;
    require_digest(&PathBuf::from(format!("/proc/{}/exe", peer.pid)), digest)?;
    if let Some(omp) = omp {
        verify_private_omp(peer.pid, omp)?;
    }
    ensure!(peer.alive(), "Native peer changed during attestation");
    Ok(SourceDescriptor {
        endpoint: path_text(socket)?.to_owned(), herdr: receiver.exe.to_owned(), sha256: digest.to_owned(),
        incarnation: peer.incarnation().context("No native peer birth identity")?,
    })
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
    let peer = verified_descriptor(receiver, &pair.legacy.sha256, None).await?;
    let pinned = crate::herdr::Herdr::new(config.workdir.clone()).pinned(peer.endpoint.clone(), peer.incarnation.clone());
    let mut connection = pinned.binding_connection().await?;
    let snapshot = connection.request("workspace.list", serde_json::json!({})).await?;
    // A changed path/ELF must not inherit the login/process witness of that socket.
    ensure!(verified_descriptor(receiver, &pair.legacy.sha256, None).await?.incarnation == peer.incarnation,
        "Stock receiver changed during workspace observation");
    Ok(crate::project_binding::reattest_cold(&config.database, &peer.endpoint, &peer.incarnation, &snapshot)?)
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

fn vacant_session(socket: &Path) -> Result<()> {
    canonical_native_path(socket)?;
    let dir = socket.parent().context("Missing private session directory")?;
    match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(mut entries) => {
            let meta = fs::metadata(dir)?;
            ensure!(meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0
                && entries.next().transpose()?.is_none(),
                "Private named session directory is not vacant and login-owned; refusing to reclaim sockets or replay saved native state");
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

fn vacant(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => bail!("Configured socket path is already occupied; nothing was removed: {}", path.display()),
        Err(e) => Err(e.into()),
    }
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
    EnrollVacant { legacy: &'a str, witness: &'a Path },
}

/// Derive service identity from the canonical (or not-yet-created, normalized) config path.
pub(crate) fn service_identity(config_path: &Path) -> (String, String) {
    let identity = format!("{:x}", Sha256::digest(config_path.as_os_str().as_bytes()));
    let prefix = format!("herdr-trackr-{}", &identity[..16]);
    (identity, prefix)
}

/// Start only missing, launcher-owned services. Reusing an HTTP backend performs
/// read-only identity checks; the launcher never changes tasks or queue playback.
pub async fn launch(config_path: &Path, mode: LaunchMode, sources: SourceStart<'_>) -> Result<()> {
    let config_path = config_path
        .canonicalize()
        .context("Cannot resolve launcher configuration")?;
    // A request queued during cutover must load the settings actually installed
    // when it wins the lock, not the profile from before the transition.
    let _lock = LaunchLock::acquire(&config_path).await?;
    let config = LaunchConfig::load(&config_path)?;
    match sources {
        SourceStart::Normal => {}
        SourceStart::LegacyRollback { .. } => ensure!(config.editor().is_none(),
            "Legacy rollback requires the original unprofiled launch configuration"),
        _ => ensure!(config.source_coexistence.is_some(), "Source incarnation witnesses require source_coexistence"),
    }
    validate_config(&config_path, &config, mode).await?;
    let (identity, prefix) = service_identity(&config_path);
    let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(&config)?));
    let units = Units {
        backend: format!("{prefix}-backend.service"),
        dashboard: format!("{prefix}-dashboard.service"),
        herdr: format!("{prefix}-herdr.service"),
        private_herdr: format!("{prefix}-private-herdr.service"),
        // Persisted ownership protocol, not UI branding; the updater verifies these exact bytes.
        description: format!("Herdr Trackr launcher {identity} {fingerprint}"),
    };
    timeout(Duration::from_secs(120), launch_inner(&config_path, &config, &units, mode, sources))
        .await
        .with_context(|| format!(
            "Trackr launch exceeded 120 seconds. Services may still be starting; rerunning is safe. Inspect systemctl --user status {} {} {}",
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
        "database names a directory or another non-file object"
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
        || matches!(name, SOURCES_ENV | PRIVATE_OMP)
        || matches!(
            name,
            "PI_SESSION_FILE" | "PI_ARTIFACTS_DIR" | "PI_EVAL_LOCAL_ROOTS"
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
            if env::var_os(name).is_none() {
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
        unset.extend([SOURCES_ENV.to_owned(), PRIVATE_OMP.to_owned()]);
        if config.editor().is_some() {
            unset.extend(PROFILE_ENV.iter().map(|name| (*name).to_owned()));
        }
        let mut forwarded = Vec::new();
        for (name, _) in env::vars_os() {
            let Some(name) = name.to_str() else { continue };
            if identity_variable(name) || (config.editor().is_some() && PROFILE_ENV.contains(&name)) {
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
                    .with_context(|| format!("Cannot clear the failed, owned unit {unit}"))?;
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
        if let Some(c) = private {
            let private_path = env::join_paths(
                [c.native_editor.omp.parent().unwrap(), c.native_editor.herdr.parent().unwrap()].into_iter()
                    .map(Path::to_owned).chain(env::split_paths(&self.path)),
            )?.into_string().map_err(|_| anyhow::anyhow!("Invalid private server PATH"))?;
            service_env.insert("PATH", private_path);
            service_env.insert("TRACKR_OMP_BIN", path_text(&c.native_editor.omp)?.to_owned());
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
        if backend && let Some(c) = &self.config.source_coexistence {
            service_env.insert(SOURCES_ENV, self.backend_sources.clone().context("Missing verified source registry")?);
            service_env.insert(PRIVATE_OMP, path_text(&c.native_editor.omp)?.to_owned());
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
        let output = cli(self.herdr_command(receiver, &["status", "server", "--json"], None)).await?;
        let status: HerdrStatus = serde_json::from_slice(&output.stdout)
            .context("Herdr status server --json did not return the expected server status; check the installed Herdr version")?;
        ensure!(
            output.success || (!status.running && status.status.as_deref() == Some("not_running")),
            "Herdr rejected its server status check: {}",
            diagnostic(&output.stderr)
        );
        ensure!(
            status.socket.is_absolute(),
            "Herdr reported a non-absolute server socket"
        );
        ensure!(
            status.session.as_deref() == receiver.session,
            "Herdr returned a different session than configured; check HERDR_CONFIG_PATH and the installed Herdr version"
        );
        if let Some(socket) = receiver.socket {
            ensure!(status.socket.as_os_str() == socket.as_os_str(), "Herdr resolved a different socket than the configured herdr_socket");
            if status.running {
                peer_executable(socket, receiver.exe, None).await.context("Verify configured Herdr server")?;
            }
        }
        if status.running {
            ensure!(
                status.compatible == Some(true),
                "The selected Herdr server is incompatible with the installed CLI. Upgrade/restart that Herdr session yourself; Trackr will not replace it"
            );
        } else {
            ensure!(
                status.status.as_deref() == Some("not_running"),
                "Herdr is unhealthy, not absent; inspect herdr status server --json before retrying"
            );
        }
        Ok(status)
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
                                 required: SourceStart<'_>) -> Result<String> {
        // An absent primary is a refusal, never permission to create a replacement.
        let primary = self.primary();
        let legacy = verified_descriptor(primary, &c.legacy.sha256, None).await.context("Verify existing legacy Herdr")?;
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
        let schema = checked_cli(self.herdr_command(private, &["api", "schema", "--json"], None)).await?;
        ensure!(guarded_editor_schema(&serde_json::from_slice(&schema)?),
            "Configured private Herdr lacks the guarded occupancy and idle-close protocol");
        let status = self.herdr_status(private).await?;
        let record = if let SourceStart::EnrollVacant { witness, .. } = required {
            ensure!(allow_start && !status.running,
                "First enrollment requires a vacant private receiver slot and no running backend; nothing was adopted");
            let target = crate::context_client::trusted_local_target(witness)?;
            vacant(&target.1)?;
            Some(target)
        } else { None };
        if !status.running {
            ensure!(allow_start && !matches!(required, SourceStart::Existing { .. }),
                "Configured private Herdr is missing; refusing replacement");
            vacant_session(&ed.herdr_socket)?;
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
        let private_editor = verified_descriptor(private, &c.private_herdr_sha256, Some(&ed.omp)).await?;
        self.snapshot(private, &ed.herdr_socket).await?;
        let profile = SourceProfile { version: 1, legacy, private_editor };
        profile.validate().map_err(anyhow::Error::msg)?;
        match required {
            SourceStart::Existing { private, .. } => ensure!(profile.private_editor.incarnation == private,
                "The original private receiver is no longer serving; refusing maintenance relaunch"),
            SourceStart::EnrollVacant { .. } => {
                let birth = self.state(&units.private_herdr, &units.description).await?
                    .and_then(|s| s.identity()).and_then(|p| p.incarnation());
                ensure!(birth.as_deref() == Some(profile.private_editor.incarnation.as_str()),
                    "First enrollment did not reach the private receiver started by this launcher");
            }
            SourceStart::Normal => {}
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
        let (_dir, target) = crate::context_client::trusted_local_target(&editor.owner_socket)?;
        let info = fs::symlink_metadata(&target)?;
        ensure!(info.file_type().is_socket() && info.uid() == unsafe { libc::geteuid() } && info.mode() & 0o777 == 0o600,
            "Configured owner listener is not a private login-owned socket");
        peer_executable(&target, &self.config.backend, Some(pid)).await.context("Verify configured owner listener")?;
        Ok(())
    }

    fn verify_backend_env(&self, pid: u32, socket: &Path, editor: &NativeEditor) -> Result<()> {
        let command = fs::read(format!("/proc/{pid}/cmdline"))?;
        let listen = self.config.listen.to_string();
        for (flag, expected) in [
            ("--database", path_text(&self.config.database)?), ("--listen", &listen),
            ("--workdir", path_text(&self.config.workdir)?), ("--save-directory", path_text(&self.config.save_directory)?),
        ] {
            let mut args = command.split(|&b| b == 0);
            ensure!(args.any(|a| a == flag.as_bytes()) && args.next() == Some(expected.as_bytes())
                && !args.any(|a| a == flag.as_bytes()), "Owned backend arguments disagree with launch config: {flag}");
        }
        let bytes = fs::read(format!("/proc/{pid}/environ"))?;
        let origin = format!("http://{}", self.config.listen);
        for (key, expected) in [
            ("HERDR_ENV", Some("1")), ("HERDR_SOCKET_PATH", Some(path_text(socket)?)),
            ("HERDR_BIN", Some(path_text(&self.herdr)?)), ("TRACKR_OMP_BIN", Some(path_text(&self.omp)?)),
            (crate::context_client::TRUSTED_LOCAL_SOCKET, Some(path_text(&editor.owner_socket)?)),
            ("TASK_TRACKER_API_URL", Some(origin.as_str())), ("TASK_TRACKER_PROJECT_ID", None),
            (SOURCES_ENV, self.backend_sources.as_deref()),
            (PRIVATE_OMP, self.config.source_coexistence.as_ref().map(|c| path_text(&c.native_editor.omp)).transpose()?),
        ] {
            ensure!(process_env(&bytes, key)? == expected.map(str::as_bytes),
                "Owned backend environment disagrees with the launch configuration: {key}; refusing reuse");
        }
        Ok(())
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
            "--backend-only requires the selected Herdr session to be already running; start that session explicitly before retrying",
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
            "Connection to {address} timed out; this is not evidence of an absent backend. Check the listener/firewall before retrying"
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

async fn launch_inner(
    config_path: &Path,
    config: &LaunchConfig,
    units: &Units,
    mode: LaunchMode,
    required: SourceStart<'_>,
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
    let unprofiled = if config.editor().is_none() && !rollback {
        Some(endpoint(&client, config.listen, None).await? == Endpoint::Trackr)
    } else {
        None
    };
    let mut runtime = Runtime::prepare(config, mode).await?;
    let backend = runtime
        .reusable_state(&units.backend, &units.description)
        .await?;
    let authenticated_http = config.editor().is_some() || rollback;
    let expected_pid = |state: Option<&UnitState>| authenticated_http.then(|| state.map_or(0, |s| s.pid));
    // First prove the port is unoccupied or owned; do not query project/queue
    // data on a foreign listener or one whose source registry is stale.
    if authenticated_http && backend.is_none() {
        drop(std::net::TcpListener::bind(config.listen).context("Configured port is already occupied; no owned backend")?);
    }
    let dashboard = if mode == LaunchMode::Desktop {
        runtime
            .reusable_state(&units.dashboard, &units.description)
            .await?
    } else {
        None
    };
    for (unit, state) in [
        (&units.backend, backend.as_ref()),
        (&units.dashboard, dashboard.as_ref()),
    ] {
        if let Some(state) = state.filter(|state| state.slice != APPLICATION_SLICE) {
            eprintln!(
                "Application grouping pending for {unit}: running in slice {:?}, expected {APPLICATION_SLICE}. Reusing it without interruption; after its work is safe to stop, explicitly stop only this owned unit and relaunch to recreate it in the application slice. Restarting the old unit alone retains its old slice. KDE's Processes page will still show separate PIDs; grouping is on Applications.",
                state.slice
            );
        }
    }
    if let Some(editor) = config.editor().filter(|_| backend.is_none()) {
        vacant(&editor.owner_socket)?;
    }
    let socket = if let Some(c) = &config.source_coexistence {
        runtime.backend_sources = Some(runtime.coexistence_profile(units, c, backend.is_none(), required).await?);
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
    } else {
        runtime.ensure_herdr(units).await?
    };
    if let (Some(editor), Some(state)) = (config.editor(), &backend) {
        runtime.verify_backend_env(state.pid, &socket, editor)?;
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
                vacant(&editor.owner_socket)?;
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
    if let Some(editor) = config.editor() {
        let state = runtime.state(&units.backend, &units.description).await?
            .context("No owned backend for the configured editor")?;
        runtime.verify_owner(state.pid, editor).await?;
        verify_http_listener(state.pid, config.listen)?;
        runtime.verify_backend_env(state.pid, &socket, editor)?;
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
    let reused_dashboard = dashboard.is_some();
    if !reused_dashboard {
        let mut args = foot_arguments(&config.title);
        // The dashboard draws its browser-style tab crown against the first
        // terminal pixel row. Do not inherit the user's general Foot padding;
        // that padding would reintroduce an empty band above the tab strip.
        args.push("--override=main.pad=0x0".to_owned());
        args.push("--override=colors-dark.alpha=1".to_owned());
        args.push("--override=colors-dark.background=101014".to_owned());
        args.push(format!("--app-id={}", crate::window_control::APP_ID));
        args.extend([
            path_text(&config.dashboard)?.to_owned(),
            "--api-url".to_owned(),
            format!("http://{}", config.listen),
        ]);
        runtime
            .start(
                &units.dashboard,
                &units.description,
                runtime
                    .foot
                    .as_deref()
                    .context("Desktop launch requires Foot")?,
                &args,
                Some(&socket),
                false,
            )
            .await?;
    }
    let pid = runtime.dashboard_ready(units).await?;
    ensure!(
        endpoint(&client, config.listen, expected_pid(runtime.state(&units.backend, &units.description).await?.as_ref())).await? == Endpoint::Trackr,
        "Backend disappeared while opening the dashboard; inspect journalctl --user -u {}",
        units.backend
    );
    if reused_dashboard {
        runtime.focus_dashboard(pid).await.context(
            "The existing dashboard is running but could not be restored/focused; no duplicate was opened",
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
exec /usr/bin/env -i TRACKR_TEST_EDITOR_DIR="$fixture" TRACKR_CONTEXT_TRUSTED_LOCAL_SOCKET="$socket" TASK_TRACKER_API_URL="$origin" "$@"
"#).unwrap();
        fs::set_permissions(&manager, fs::Permissions::from_mode(0o700)).unwrap();
        let runtime = Runtime {
            config: LaunchConfig {
                backend: probe.clone(), dashboard: root.join("dashboard"), database: root.join("tasks.sqlite"),
                workdir: root.clone(), save_directory: root.join("saves"), listen: "127.0.0.1:12345".parse().unwrap(),
                herdr_session: None, title: "Disposable editor".into(), native_editor: Some(editor.clone()),
                source_coexistence: None,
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
        json["native_editor"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<LaunchConfig>(json).is_err());
    }

    #[test]
    fn private_start_never_reclaims_stale_native_state() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("named");
        let socket = session.join("herdr.sock");
        vacant_session(&socket).unwrap();
        fs::create_dir(&session).unwrap();
        vacant_session(&socket).unwrap();
        for file in ["session.json", "herdr-client.sock", "herdr.sock"] {
            let file = session.join(file);
            fs::write(&file, b"preserve").unwrap();
            assert!(vacant_session(&socket).is_err());
            assert_eq!(fs::read(&file).unwrap(), b"preserve");
            fs::remove_file(file).unwrap();
        }
        std::os::unix::fs::symlink(&session, dir.path().join("alias")).unwrap();
        assert!(vacant_session(&dir.path().join("alias/herdr.sock")).is_err());
    }

    #[test]
    fn backend_registry_and_private_omp_are_never_forwarded() {
        assert!(identity_variable(SOURCES_ENV) && identity_variable(PRIVATE_OMP));
        assert!(process_env(b"OTHER=1\0TRACKR_NATIVE_SOURCES_V1=x\0TRACKR_NATIVE_SOURCES_V1=y\0", SOURCES_ENV).is_err());
        assert_eq!(process_env(b"TRACKR_NATIVE_SOURCES_V1_OTHER=x\0", SOURCES_ENV).unwrap(), None);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        verify_http_listener(std::process::id(), listener.local_addr().unwrap()).unwrap();
        assert!(verify_http_listener(0, listener.local_addr().unwrap()).is_err());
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
            native_editor: NativeEditor { herdr, omp: dir.path().join("omp"),
                herdr_socket: dir.path().join("private.sock"), owner_socket: dir.path().join("owner.sock") },
        };
        c.validate(None).unwrap();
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
