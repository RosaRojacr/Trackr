//! Runtime leases over the existing Trackr Lua callbacks; never a second bind set.
use super::*;
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    fs::{File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    },
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Instant,
};

const TRACE_APP_ID: &str = "trace-helper";
const GATEWAY_VERSION: u32 = 1;

#[derive(Clone, Serialize, Deserialize)]
struct Binding {
    key: String,
    description: String,
    argument: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Owner {
    lease: String,
    helper: bool,
    process: ProcessIdentity,
    incarnation: String,
    socket: PathBuf,
    commands: Vec<String>,
    foot: Option<ProcessIdentity>,
    address: Option<String>,
    app_id: String,
}

impl Owner {
    fn live(&self) -> bool {
        self.process.alive()
            && self.process.incarnation().as_deref() == Some(self.incarnation.as_str())
            && self.foot.as_ref().is_none_or(ProcessIdentity::alive)
            && private_socket(&self.socket).is_ok()
            && process_has_socket(&self.process, &self.socket).unwrap_or(false)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Gateway {
    version: u32,
    token: String,
    bindings: Vec<Binding>,
    original: Option<Owner>,
    owners: Vec<Owner>,
}

impl Gateway {
    fn prune(&mut self) {
        self.owners.retain(Owner::live);
        // Retain the verified legacy incarnation even after death. It is the
        // proof required before recovering chords naturally removed on exit.
    }
}

struct GatewayFiles {
    directory: PathBuf,
    _lock: File,
}

impl GatewayFiles {
    fn lock(compositor: &Compositor) -> Result<Self> {
        // Compositor::connect already validated the signature and runtime root.
        let directory = compositor
            .socket
            .parent()
            .context("Missing Hyprland runtime")?
            .join("herdr-screenshot-gateway");
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        private_directory(&directory)?;
        let path = directory.join("lock");
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)?;
        let metadata = lock.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0,
            "Screenshot gateway lock is not private"
        );
        let deadline = Instant::now() + IPC_TIMEOUT;
        loop {
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                let current = fs::symlink_metadata(&path)?;
                ensure!(
                    current.dev() == metadata.dev() && current.ino() == metadata.ino(),
                    "Screenshot gateway lock changed"
                );
                break;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::WouldBlock {
                return Err(error.into());
            }
            ensure!(Instant::now() < deadline, "Screenshot gateway is busy");
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    fn load(&self) -> Result<Option<Gateway>> {
        let path = self.directory.join("leases.json");
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(
            metadata.is_file()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0
                && metadata.len() <= MAX_RESPONSE,
            "Screenshot gateway lease file is not private or is too large"
        );
        let gateway: Gateway = serde_json::from_slice(&fs::read(path)?)?;
        ensure!(
            gateway.version == GATEWAY_VERSION,
            "Unsupported screenshot gateway version"
        );
        Ok(Some(gateway))
    }

    fn save(&self, gateway: &Gateway) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        serde_json::to_writer(&mut file, gateway)?;
        file.flush()?;
        file.persist(self.directory.join("leases.json"))
            .map_err(|error| error.error)?;
        Ok(())
    }

    fn remove(&self) -> Result<()> {
        match fs::remove_file(self.directory.join("leases.json")) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

impl Drop for GatewayFiles {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self._lock.as_raw_fd(), libc::LOCK_UN);
        }
        // The lock inode is deliberately retained across all owners.
    }
}

/// One verified lease, not ownership of every binding on these keys.
/// Helpers form a last-registered-live-owner stack; Trackr leases are below it.
/// Closing any non-top window leaves the top untouched. Closing the top restores
/// the preceding live helper, then Trackr, including the exact legacy callback.
pub struct GlobalScreenshotHotkeys {
    compositor: Compositor,
    receiver: ScreenshotHotkeySocket,
    token: String,
    lease: String,
    health: mpsc::Receiver<std::result::Result<String, String>>,
    cached_health: RefCell<std::result::Result<String, String>>,
    stop: Arc<AtomicBool>,
    monitor: Option<std::thread::Thread>,
}

impl GlobalScreenshotHotkeys {
    pub fn receive(&self) -> Result<Option<ScreenshotHotkeyAction>> {
        self.poll_health()?;
        if self.cached_health.borrow().is_err() {
            return Ok(None);
        }
        self.receiver.receive()
    }

    fn poll_health(&self) -> Result<()> {
        let mut updated = false;
        while let Ok(health) = self.health.try_recv() {
            *self.cached_health.borrow_mut() = health;
            updated = true;
        }
        if updated && let Err(error) = &*self.cached_health.borrow() {
            bail!("{error}");
        }
        Ok(())
    }

    /// Cached registration/ownership status, updated off-thread once per second.
    /// Neither this method nor receive() performs compositor IPC on the UI thread.
    pub fn status(&self) -> Result<String> {
        self.poll_health()?;
        self.cached_health
            .borrow()
            .clone()
            .map_err(anyhow::Error::msg)
    }

    fn release(&self) -> Result<()> {
        let files = GatewayFiles::lock(&self.compositor)?;
        let Some(mut gateway) = files.load()? else {
            return Ok(());
        };
        ensure!(
            gateway.token == self.token,
            "Screenshot gateway ownership changed"
        );
        gateway.owners.retain(|owner| owner.lease != self.lease);
        gateway.prune();
        // Remove our filesystem lease even when a user replaced a binding. Never
        // rewrite a reused Lua registry index or unbind a replacement in that case.
        if let Err(error) = verify_or_recover(&self.compositor, &files, &mut gateway) {
            files.save(&gateway)?;
            return Err(error);
        }
        let mode = if gateway.owners.is_empty() {
            "release"
        } else {
            "update"
        };
        apply(&self.compositor, &gateway, mode)?;
        if mode == "release" {
            files.remove()
        } else {
            files.save(&gateway)
        }
    }
}

impl Drop for GlobalScreenshotHotkeys {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(monitor) = &self.monitor {
            monitor.unpark();
        }
        if let Err(error) = self.release() {
            eprintln!(
                "Screenshot gateway lease release failed (unrelated bindings left untouched): {error:#}"
            );
        }
    }
}

pub fn install_screenshot_hotkeys() -> Result<Option<GlobalScreenshotHotkeys>> {
    install(false)
}

pub fn install_trace_helper_screenshot_hotkeys() -> Result<Option<GlobalScreenshotHotkeys>> {
    install(true)
}

fn install(helper: bool) -> Result<Option<GlobalScreenshotHotkeys>> {
    if env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() {
        return Ok(None);
    }
    let foot = own_foot()?;
    let compositor = Compositor::connect()?;
    let app_id = if helper { TRACE_APP_ID } else { APP_ID };
    let window = wait_for_app_window(&compositor, &foot, app_id)?;
    let runtime = env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is unavailable")?;
    let receiver = ScreenshotHotkeySocket::bind(Path::new(&runtime))?;
    let process =
        ProcessIdentity::read(std::process::id()).context("Screenshot owner disappeared")?;
    let incarnation = process
        .incarnation()
        .context("Screenshot owner incarnation is unavailable")?;
    let lease = uuid::Uuid::new_v4().to_string();
    let owner = Owner {
        lease: lease.clone(),
        helper,
        process,
        incarnation,
        socket: receiver.path(),
        commands: screenshot_commands(&env::current_exe()?, &receiver.path())?,
        foot: Some(foot),
        address: Some(window.address),
        app_id: app_id.into(),
    };
    ensure!(
        owner.live(),
        "Screenshot receiver ownership changed during registration"
    );
    let files = GatewayFiles::lock(&compositor)?;
    let (mut gateway, orphan) = match files.load()? {
        Some(mut gateway) => {
            gateway.prune();
            verify_or_recover(&compositor, &files, &mut gateway)?;
            (gateway, None)
        }
        None => discover_gateway(&compositor)?,
    };
    gateway.owners.push(owner);
    apply_with_proof(&compositor, &gateway, "update", orphan.as_ref())?;
    // A new set obtains its exact returned registry identities, not guessed refs.
    if gateway.bindings.is_empty() {
        gateway.bindings = read_bindings(&compositor)?;
        let expected = &gateway.owners[0].incarnation;
        for (binding, (_, action)) in gateway.bindings.iter().zip(SCREENSHOT_HOTKEYS) {
            ensure!(
                binding.description
                    == format!("{SCREENSHOT_HOTKEY_PREFIX} {} {expected}", action.label()),
                "Installed screenshot gateway description changed"
            );
        }
    }
    if let Err(error) = files.save(&gateway) {
        gateway.owners.pop();
        let mode = if gateway.owners.is_empty() {
            "release"
        } else {
            "update"
        };
        let _ = apply(&compositor, &gateway, mode);
        return Err(error);
    }
    let initial_health = Ok(registration_status(&gateway, &lease, helper));
    let token = gateway.token;
    drop(files);
    let (sender, health) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let mut guard = GlobalScreenshotHotkeys {
        compositor,
        receiver,
        token: token.clone(),
        lease: lease.clone(),
        health,
        cached_health: RefCell::new(initial_health.clone()),
        stop: stop.clone(),
        monitor: None,
    };
    let monitor_compositor = Compositor {
        socket: guard.compositor.socket.clone(),
    };
    let monitor = std::thread::Builder::new()
        .name("screenshot-key-health".into())
        .spawn(move || {
            let mut previous = initial_health;
            loop {
                std::thread::park_timeout(Duration::from_secs(1));
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let current = gateway_status(&monitor_compositor, &token, &lease, helper)
                    .map_err(|error| format!("{error:#}"));
                if current != previous {
                    previous = current.clone();
                    if sender.send(current).is_err() {
                        break;
                    }
                }
            }
        })?;
    guard.monitor = Some(monitor.thread().clone());
    Ok(Some(guard))
}

/// The local Trackr keyboard path uses the same exact live-helper priority.
/// False means no helper lease; an error must not fall through to Trackr mutation.
pub fn forward_trace_helper_screenshot_hotkey(action: ScreenshotHotkeyAction) -> Result<bool> {
    let Some(signature) = env::var_os("HYPRLAND_INSTANCE_SIGNATURE") else {
        return Ok(false);
    };
    let Some(runtime) = env::var_os("XDG_RUNTIME_DIR") else {
        return Ok(false);
    };
    let Some(signature) = signature.to_str().filter(|signature| {
        !signature.is_empty()
            && signature
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    }) else {
        return Ok(false);
    };
    let lease_file = Path::new(&runtime)
        .join("hypr")
        .join(signature)
        .join("herdr-screenshot-gateway/leases.json");
    match fs::symlink_metadata(lease_file) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    let compositor = Compositor::connect()?;
    let files = GatewayFiles::lock(&compositor)?;
    let Some(mut gateway) = files.load()? else {
        return Ok(false);
    };
    gateway.prune();
    // Registration verified the mapped Foot window. A global shortcut must
    // still reach that same live process/socket while its window is unmapped.
    let Some(owner) = gateway.owners.iter().rev().find(|owner| owner.helper) else {
        return Ok(false);
    };
    send_screenshot_hotkey(&owner.socket, action)?;
    Ok(true)
}

fn gateway_status(
    compositor: &Compositor,
    token: &str,
    lease: &str,
    helper: bool,
) -> Result<String> {
    let files = GatewayFiles::lock(compositor)?;
    let mut gateway = files
        .load()?
        .context("Screenshot gateway lease disappeared")?;
    ensure!(
        gateway.token == token,
        "Screenshot gateway ownership changed"
    );
    gateway.prune();
    verify_or_recover(compositor, &files, &mut gateway)?;
    ensure!(
        gateway.owners.iter().any(|owner| owner.lease == lease),
        "This screenshot gateway lease is no longer live"
    );
    apply(compositor, &gateway, "check")?;
    Ok(registration_status(&gateway, lease, helper))
}

fn legacy_recovery_allowed(gateway: &Gateway, binds: &[serde_json::Value]) -> Result<()> {
    let legacy = gateway
        .original
        .as_ref()
        .context("Screenshot bindings changed without a verified legacy owner")?;
    let gone = match ProcessIdentity::read(legacy.process.pid) {
        Some(current) => current
            .incarnation()
            .is_some_and(|incarnation| incarnation != legacy.incarnation),
        None => legacy.process.confirmed_gone(),
    };
    ensure!(
        gone,
        "Legacy Trackr still lives or its death cannot be proved; screenshot bindings were left untouched"
    );
    ensure!(
        gateway
            .owners
            .iter()
            .any(|owner| owner.helper && owner.live()),
        "No live Trace Helper lease remains to recover screenshot shortcuts"
    );
    ensure!(
        !binds.iter().any(|bind| SCREENSHOT_HOTKEYS
            .iter()
            .any(|(key, _)| screenshot_hotkey_matches(bind, key))),
        "A screenshot chord is still bound; surviving/user bindings were left untouched"
    );
    Ok(())
}

fn verify_or_recover(
    compositor: &Compositor,
    files: &GatewayFiles,
    gateway: &mut Gateway,
) -> Result<()> {
    if verify_bindings(compositor, &gateway.bindings).is_ok() {
        return Ok(());
    }
    let binds = compositor.screenshot_binds()?;
    legacy_recovery_allowed(gateway, &binds)?;
    // The old UI's natural Drop can remove all three unchanged legacy binds.
    // Only proven death plus total chord absence allows a fresh owned set.
    apply(compositor, gateway, "recover")?;
    gateway.bindings = read_bindings(compositor)?;
    gateway.original = None;
    verify_bindings(compositor, &gateway.bindings)?;
    files.save(gateway)
}

fn registration_status(gateway: &Gateway, lease: &str, helper: bool) -> String {
    if active_owner(gateway).is_some_and(|owner| owner.lease == lease) {
        "registered: active screenshot owner".into()
    } else if helper {
        "registered: a newer Trace Helper window has screenshot priority".into()
    } else {
        "registered: Trace Helper temporarily has screenshot priority".into()
    }
}

fn active_owner(gateway: &Gateway) -> Option<&Owner> {
    gateway
        .owners
        .iter()
        .rev()
        .find(|owner| owner.helper)
        .or_else(|| gateway.owners.last())
        .or(gateway.original.as_ref())
}

pub(super) fn wait_for_app_window(
    compositor: &Compositor,
    foot: &ProcessIdentity,
    app_id: &str,
) -> Result<Window> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ensure!(foot.alive(), "Screenshot owner terminal disappeared");
        let windows: Vec<Window> = serde_json::from_slice(&compositor.request("j/clients")?)?;
        let mut matching = windows
            .into_iter()
            .filter(|window| window.pid == foot.pid && window.class == app_id);
        if let Some(window) = matching.next() {
            ensure!(
                matching.next().is_none(),
                "Screenshot owner terminal has ambiguous windows"
            );
            let address = window
                .address
                .strip_prefix("0x")
                .context("Invalid screenshot owner window address")?;
            ensure!(
                !address.is_empty()
                    && address.len() <= 16
                    && address.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "Invalid screenshot owner window address"
            );
            if window.mapped {
                return Ok(window);
            }
        }
        ensure!(
            Instant::now() < deadline,
            "Dedicated {app_id} window did not map before screenshot registration"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn private_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o077 == 0,
        "Screenshot gateway directory is not private and user-owned"
    );
    Ok(())
}

fn private_socket(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute(),
        "Screenshot receiver path is not absolute"
    );
    private_directory(path.parent().context("Screenshot receiver has no parent")?)?;
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() },
        "Screenshot receiver is not a user-owned socket"
    );
    Ok(())
}

fn process_has_socket(process: &ProcessIdentity, path: &Path) -> Result<bool> {
    if !process.alive() {
        return Ok(false);
    }
    let inode = fs::read_to_string("/proc/net/unix")?
        .lines()
        .skip(1)
        .find_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            (fields
                .get(7)
                .is_some_and(|socket| Path::new(socket) == path))
            .then(|| fields.get(6).map(|inode| format!("socket:[{inode}]")))
            .flatten()
        });
    let Some(inode) = inode else { return Ok(false) };
    for entry in fs::read_dir(format!("/proc/{}/fd", process.pid))? {
        let entry = entry?;
        if fs::read_link(entry.path()).ok().as_deref() == Some(Path::new(&inode)) {
            return Ok(process.alive());
        }
    }
    Ok(false)
}

fn legacy_socket(process: &ProcessIdentity) -> Result<PathBuf> {
    let mut candidates = Vec::new();
    for line in fs::read_to_string("/proc/net/unix")?.lines().skip(1) {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        let Some(path) = fields.get(7).map(PathBuf::from) else {
            continue;
        };
        if path.file_name().is_some_and(|name| name == "events")
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b"trackr-keys-"))
            && private_socket(&path).is_ok()
            && process_has_socket(process, &path)?
        {
            candidates.push(path);
        }
    }
    ensure!(
        candidates.len() == 1,
        "Existing Trackr does not own exactly one verified private screenshot socket"
    );
    Ok(candidates.remove(0))
}

fn screenshot_commands(executable: &Path, socket: &Path) -> Result<Vec<String>> {
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    let executable = quote(
        executable
            .to_str()
            .context("Screenshot executable is not UTF-8")?,
    );
    let socket = quote(socket.to_str().context("Screenshot socket is not UTF-8")?);
    Ok(SCREENSHOT_HOTKEYS
        .iter()
        .map(|(_, action)| {
            format!(
                "{executable} --screenshot-hotkey-socket {socket} --screenshot-hotkey-action {}",
                action.token()
            )
        })
        .collect())
}

fn read_bindings(compositor: &Compositor) -> Result<Vec<Binding>> {
    let binds = compositor.screenshot_binds()?;
    SCREENSHOT_HOTKEYS.iter().map(|(key, _)| {
        let matching = binds.iter().filter(|bind| screenshot_hotkey_matches(bind, key)).collect::<Vec<_>>();
        ensure!(matching.len() == 1 && matching[0]["dispatcher"].as_str() == Some("__lua")
            && matching[0]["submap"].as_str().unwrap_or("").is_empty(),
            "Alt+Shift+{key} is not one exact owned Lua screenshot binding; unrelated bindings were left untouched");
        let argument = matching[0]["arg"].as_str().context("Screenshot binding has no registry identity")?;
        ensure!(argument.parse::<u32>().is_ok_and(|reference| reference > 0), "Invalid screenshot Lua registry identity");
        Ok(Binding { key: (*key).into(), argument: argument.into(),
            description: matching[0]["description"].as_str().context("Screenshot binding has no description")?.into() })
    }).collect()
}

fn verify_bindings(compositor: &Compositor, expected: &[Binding]) -> Result<()> {
    let actual = read_bindings(compositor)?;
    ensure!(
        actual.len() == expected.len()
            && actual
                .iter()
                .zip(expected)
                .all(|(actual, expected)| actual.key == expected.key
                    && actual.argument == expected.argument
                    && actual.description == expected.description),
        "Screenshot gateway binding ownership changed; user replacements were left untouched"
    );
    Ok(())
}

/// One-shot proof for registration when the disk lease is missing. Never used
/// to execute an old command or carried into subsequent health checks.
#[derive(Serialize)]
struct OrphanProof {
    pid: u32,
    incarnation: String,
    runtime: PathBuf,
    command_templates: Vec<Vec<String>>,
}

impl OrphanProof {
    fn new(pid: u32, incarnation: String) -> Result<Self> {
        let (boot, tail) = incarnation.split_once(':').context("Invalid screenshot incarnation")?;
        let (part, start) = tail.split_once(':').context("Invalid screenshot process identity")?;
        let start: u64 = start.parse()?;
        ensure!(pid > 0 && part == pid.to_string() && incarnation == format!("{}:{pid}:{start}", uuid::Uuid::parse_str(boot)?),
            "Invalid screenshot process identity");
        let runtime = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").context("Missing screenshot runtime directory")?);
        private_directory(&runtime)?;
        let socket = runtime.join("trackr-keys-@LEASE@/events");
        let mut executables = vec![env::current_exe()?.with_file_name("herdr-trackr-tui")];
        if let Some(path) = env::var_os("PATH") {
            executables.extend(env::split_paths(&path).filter(|p| p.is_absolute()).map(|p| p.join("herdr-trackr-tui")));
        }
        let mut templates = Vec::new();
        for path in executables {
            if let Ok(exe) = fs::canonicalize(path) && exe.is_file() {
                let commands = screenshot_commands(&exe, &socket)?;
                if !templates.contains(&commands) {
                    templates.push(commands);
                }
            }
        }
        Ok(Self { pid, incarnation, runtime, command_templates: templates })
    }
}

fn discover_gateway(compositor: &Compositor) -> Result<(Gateway, Option<OrphanProof>)> {
    let binds = compositor.screenshot_binds()?;
    let occupied = binds.iter().any(|bind| {
        SCREENSHOT_HOTKEYS
            .iter()
            .any(|(key, _)| screenshot_hotkey_matches(bind, key))
    });
    let mut gateway = Gateway {
        version: GATEWAY_VERSION,
        token: uuid::Uuid::new_v4().to_string(),
        bindings: Vec::new(),
        original: None,
        owners: Vec::new(),
    };
    if !occupied {
        return Ok((gateway, None));
    }
    gateway.bindings = read_bindings(compositor)?;
    let (pid, incarnation) = stale_screenshot_hotkey_owner(&gateway.bindings[0].description)
        .context("Existing screenshot keys are not verified Trackr-owned bindings")?;
    for (binding, (_, action)) in gateway.bindings.iter().zip(SCREENSHOT_HOTKEYS) {
        ensure!(
            binding.description
                == format!(
                    "{SCREENSHOT_HOTKEY_PREFIX} {} {incarnation}",
                    action.label()
                ),
            "Existing screenshot keys do not belong to one exact Trackr owner"
        );
    }
    let process = ProcessIdentity::read(pid);
    if !process.as_ref().is_some_and(|p| p.incarnation().as_deref() == Some(&incarnation)) {
        // Absence from ProcessIdentity::read alone is not proof of death. The
        // Lua transaction checks procfs again before validating all three slots.
        return Ok((gateway, Some(OrphanProof::new(pid, incarnation)?)));
    }
    let process = process.context("Screenshot owner disappeared")?;
    ensure!(
        fs::metadata(format!("/proc/{pid}"))?.uid() == unsafe { libc::geteuid() },
        "Existing screenshot owner belongs to another user"
    );
    let executable = fs::read_link(format!("/proc/{pid}/exe"))?;
    // Atomic deployment can unlink the old executable while its UI stays alive.
    // /proc appends this marker; the original callback used the unmarked path.
    let executable = executable
        .to_str()
        .context("Existing Trackr executable is not UTF-8")?;
    let executable = PathBuf::from(executable.strip_suffix(" (deleted)").unwrap_or(executable));
    ensure!(
        executable
            .file_name()
            .is_some_and(|name| name == "herdr-trackr-tui"),
        "Existing screenshot owner is not the Trackr dashboard"
    );
    let socket = legacy_socket(&process)?;
    gateway.original = Some(Owner {
        lease: "legacy-trackr".into(),
        helper: false,
        process,
        incarnation,
        commands: screenshot_commands(&executable, &socket)?,
        socket,
        foot: None,
        address: None,
        app_id: APP_ID.into(),
    });
    Ok((gateway, None))
}

fn lua_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "nil".into(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::String(value) => {
            let mut equals = String::new();
            while value.contains(&format!("]{equals}]")) {
                equals.push('=');
            }
            // A Lua long string discards an initial newline; prefix and strip it.
            format!("([{equals}[!{value}]{equals}]):sub(2)")
        }
        serde_json::Value::Array(values) => format!(
            "{{{}}}",
            values.iter().map(lua_value).collect::<Vec<_>>().join(",")
        ),
        serde_json::Value::Object(values) => format!(
            "{{{}}}",
            values
                .iter()
                .map(|(key, value)| format!(
                    "[{}]={}",
                    lua_value(&serde_json::Value::String(key.clone())),
                    lua_value(value)
                ))
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}

fn apply(compositor: &Compositor, gateway: &Gateway, mode: &str) -> Result<()> {
    apply_with_proof(compositor, gateway, mode, None)
}

fn apply_with_proof(compositor: &Compositor, gateway: &Gateway, mode: &str, orphan: Option<&OrphanProof>) -> Result<()> {
    let preflight = if orphan.is_some() { ORPHAN_PREFLIGHT } else { "" };
    let command = format!(
        "/eval {preflight}\n{GATEWAY_LUA}\nreconcile({},'{}',{})",
        lua_value(&serde_json::to_value(gateway)?),
        mode,
        lua_value(&serde_json::to_value(orphan)?)
    );
    let response = compositor.request(&command)?;
    ensure!(
        response.trim_ascii() == b"ok",
        "Hyprland screenshot gateway rejected {mode}: {}",
        String::from_utf8_lossy(&response)
            .chars()
            .take(1200)
            .collect::<String>()
    );
    Ok(())
}

// Sent only on recovery, never on the periodic health check.
const ORPHAN_PREFLIGHT: &str = r#"
local function validate_orphan(s,mode,orphan,g,registry,incarnation)
  local function confirmed_gone(owner)
    local current,absent=incarnation(owner.process.pid)
    return absent or (current~=nil and current~=owner.incarnation)
  end
  assert(mode=='update' and #s.bindings==3 and not s.original and
    confirmed_gone({process={pid=orphan.pid},incarnation=orphan.incarnation}),
    'Previous screenshot owner is live or its death is unconfirmed')
  local seen={}
  for i,b in ipairs(s.bindings) do
    local ref=tonumber(b.argument)
    assert(ref and not seen[ref], 'Duplicate screenshot callback reference')
    seen[ref]=true
    if g then
      assert(g.entries[i].description==b.description and g.entries[i].ref==ref,
        'Existing screenshot gateway has different bindings')
    end
  end
  if g then
    -- A crash can leave wrappers but no receipt. Never evict a surviving peer.
    assert(#g.entries==3 and (not g.original or confirmed_gone(g.original)), 'Existing screenshot gateway is live')
    for _,owner in ipairs(g.owners) do assert(confirmed_gone(owner), 'Existing screenshot gateway has a live owner') end
    return -- reconcile still checks the exact wrapper identities before updating the token
  end
  -- Without a live PID/socket witness, accept only the native legacy
  -- exec_raw command triple for one dead receiver in this user's runtime.
  local commands={}
  for i,b in ipairs(s.bindings) do
    local fn=rawget(registry,tonumber(b.argument))
    assert(type(fn)=='function' and debug.getinfo(fn,'S').what=='C', 'Stale binding is not a native screenshot dispatcher')
    local _,cmd=debug.getupvalue(fn,1)
    assert(type(cmd)=='string', 'Stale screenshot callback has no native command')
    commands[i]=cmd
  end
  local suffix=commands[1]:match("trackr%-keys%-([A-Za-z0-9]+)/events' %-%-screenshot%-hotkey%-action take$")
  assert(suffix and #suffix==6, 'Unrecognized stale screenshot socket path')
  local matched=false
  for _,template in ipairs(orphan.command_templates) do
    local exact=true
    for i=1,3 do if commands[i]~=template[i]:gsub('@LEASE@',suffix) then exact=false end end
    if exact then matched=true; break end
  end
  assert(matched, 'Stale screenshot commands do not match one installed dashboard and receiver')
  local socket=orphan.runtime..'/trackr-keys-'..suffix..'/events'
  local sockets=assert(io.open('/proc/net/unix','r'), 'Cannot verify stale screenshot socket')
  local listening=false
  for line in sockets:lines() do
    if line:sub(-#socket-1)==' '..socket then listening=true; break end
  end
  sockets:close()
  assert(not listening, 'Stale screenshot callback still targets a live socket')
end
"#;

// Hyprland v0.55.2 primary sources:
// LuaBindingsToplevel.cpp: hlBind stores luaL_ref as __lua arg.
// LuaBindingsRegistration.cpp: the __lua dispatcher reads that slot on every trigger.
// LuaBindingsDispatchers.cpp: hlExecRaw captures the command as upvalue 1.
// We compare that exact command before migrating, save the exact function value,
// and write only the unchanged slot. No registered binding identity is replaced.
const GATEWAY_LUA: &str = r#"
local function reconcile(s,mode,orphan)
  assert(type(debug)=='table' and type(debug.getregistry)=='function' and type(debug.getupvalue)=='function', 'Lua registry API unavailable')
  assert(type(hl.bind)=='function' and type(hl.dispatch)=='function' and hl.dsp and type(hl.dsp.exec_raw)=='function', 'Lua screenshot gateway API unavailable')
  local registry=debug.getregistry()
  local global='__herdr_trackr_screenshot_gateway_v1'
  local g=rawget(_G,global)
  -- Build dispatchers before any callback mutation; factory errors are atomic.
  if mode=='update' or mode=='recover' then
    for _,owner in ipairs(s.owners) do
      owner.dispatchers={}
      for i,command in ipairs(owner.commands) do owner.dispatchers[i]=hl.dsp.exec_raw(command) end
    end
  end
  local function incarnation(pid)
    local f,_,errno=io.open('/proc/'..pid..'/stat','r')
    if not f then return nil,errno==2 end
    local stat=f:read('*a'); f:close()
    local fields={}
    for value in (stat:match('^.*%)%s+(.*)$') or ''):gmatch('%S+') do fields[#fields+1]=value end
    if fields[1]=='Z' or fields[1]=='X' then return nil,true end
    if not fields[20] then return nil,false end
    local boot=io.open('/proc/sys/kernel/random/boot_id','r')
    if not boot then return nil end
    local id=boot:read('*l'); boot:close()
    return id..':'..pid..':'..fields[20]
  end
  local function alive(owner)
    if not owner or incarnation(owner.process.pid)~=owner.incarnation then return false end
    if owner.foot then
      local boot=owner.incarnation:match('^(.-):')
      if incarnation(owner.foot.pid)~=boot..':'..owner.foot.pid..':'..owner.foot.start then return false end
    end
    return true
  end
  -- The mapped-window check belongs to registration. After that, lease
  -- priority follows the captured UI and terminal incarnations, not visibility.
  local function wrapper(gateway,entry,i)
    return function(...)
      for pass=1,2 do
        for j=#gateway.owners,1,-1 do
          local owner=gateway.owners[j]
          if owner.helper==(pass==1) and alive(owner) then
            return hl.dispatch(owner.dispatchers[i])
          end
        end
      end
      if entry.original and alive(gateway.original) then return entry.original(...) end
      return {ok=false,error='No live screenshot shortcut owner'}
    end
  end
  if orphan then validate_orphan(s,mode,orphan,g,registry,incarnation) end
  if g then
    assert(g.token==s.token or orphan, 'Another screenshot gateway owns the Lua state')
    for _,entry in ipairs(g.entries) do
      assert(rawget(registry,entry.ref)==entry.wrapper, 'Screenshot callback was replaced; refusing mutation')
      if entry.binding then
        assert(entry.binding.arg==tostring(entry.ref) and entry.binding.description==entry.description, 'Screenshot binding was replaced')
      end
    end
  end
  local abandoned=nil
  if mode=='recover' then
    assert(g and g.original and s.original and g.original.incarnation==s.original.incarnation, 'Verified legacy gateway unavailable for recovery')
    assert(incarnation(g.original.process.pid)~=g.original.incarnation, 'Legacy Trackr is still alive; refusing recovery')
    local helper=false
    for _,owner in ipairs(s.owners) do if owner.helper and alive(owner) then helper=true; break end end
    assert(helper, 'No live Helper window remains for recovery')
    abandoned=g
    g=nil
    s.bindings={}
    s.original=nil
    mode='update'
  end
  if not g then
    assert(mode=='update', 'Screenshot Lua gateway disappeared')
    local originals={}
    for i,binding in ipairs(s.bindings) do
      local ref=assert(tonumber(binding.argument), 'Invalid Lua callback reference')
      local fn=rawget(registry,ref)
      assert(type(fn)=='function' and (s.original or orphan), 'Original Trackr callback unavailable')
      if s.original then
        local _,command=debug.getupvalue(fn,1)
        assert(command==s.original.commands[i], 'Original Trackr callback command did not match its verified process/socket')
      end
      originals[i]=fn
    end
    g={token=s.token,entries={},owners={},original=s.original,route_version=2}
    local keys={'Z','X','C'}
    local labels={'Take','Prompt','Clear'}
    local installed,install_error=pcall(function()
    for i,key in ipairs(keys) do
      local entry={original=originals[i]}
      entry.wrapper=wrapper(g,entry,i)
      g.entries[i]=entry
      if s.bindings[i] then
        entry.ref=tonumber(s.bindings[i].argument)
        entry.description=s.bindings[i].description
      else
        entry.description='Trackr Screenshot '..labels[i]..' '..s.owners[1].incarnation
        entry.binding=assert(hl.bind('ALT + SHIFT + '..key,entry.wrapper,{description=entry.description}), 'Lua binding registration failed')
        entry.ref=assert(tonumber(entry.binding.arg), 'Lua binding reference unavailable')
        assert(rawget(registry,entry.ref)==entry.wrapper, 'Lua binding registry layout changed')
      end
    end
    end)
    if not installed then
      for _,entry in ipairs(g.entries) do
        if entry.binding then entry.binding:remove() end
      end
      error(install_error)
    end
    -- All existing callbacks have been verified before changing any of them.
    for _,entry in ipairs(g.entries) do rawset(registry,entry.ref,entry.wrapper) end
    if abandoned then
      for _,entry in ipairs(abandoned.entries) do
        if entry.original then rawset(registry,entry.ref,entry.original) end
      end
    end
    rawset(_G,global,g)
  elseif mode=='update' and g.route_version~=2 then
    -- Upgrade preexisting wrappers only after verifying all three identities.
    -- Preserve their exact binding refs and original Trackr callbacks.
    for i,entry in ipairs(g.entries) do
      entry.wrapper=wrapper(g,entry,i)
      rawset(registry,entry.ref,entry.wrapper)
    end
    g.route_version=2
  end
  if mode=='check' then return end
  if mode=='release' then
    for _,entry in ipairs(g.entries) do
      if entry.original then rawset(registry,entry.ref,entry.original)
      elseif entry.binding then entry.binding:remove() end
    end
    rawset(_G,global,nil)
    return
  end
  g.token=s.token
  g.owners=s.owners
  g.original=s.original
end
"#;

#[cfg(test)]
mod lua_gateway_tests {
    use super::*;

    fn owner(name: &str, helper: bool) -> Owner {
        let process = ProcessIdentity::read(std::process::id()).unwrap();
        Owner {
            lease: name.into(),
            helper,
            incarnation: process.incarnation().unwrap(),
            process,
            socket: PathBuf::from("/fixture/no-socket"),
            foot: None,
            address: None,
            app_id: APP_ID.into(),
            commands: ["take", "prompt", "clear"]
                .iter()
                .map(|action| format!("{name}:{action}"))
                .collect(),
        }
    }

    fn gateway(owners: Vec<Owner>) -> Gateway {
        Gateway {
            version: 1,
            token: "fixture-gateway".into(),
            owners,
            original: Some(owner("trackr", false)),
            bindings: SCREENSHOT_HOTKEYS
                .iter()
                .enumerate()
                .map(|(index, (key, action))| Binding {
                    key: (*key).into(),
                    argument: (10001 + index).to_string(),
                    description: format!("fixture {}", action.label()),
                })
                .collect(),
        }
    }

    fn spec(gateway: &Gateway) -> String {
        lua_value(&serde_json::to_value(gateway).unwrap())
    }

    fn fixture(gateway: &Gateway, scenario: &str) {
        // Only a CPU Lua VM and synthetic hl callbacks are used. There are no
        // compositor socket calls, desktop dispatches or screenshot captures.
        let script = format!(
            r#"
local calls={{}}
local binds=0
local removed=0
local registry=debug.getregistry()
local next_ref=20001
hl={{dsp={{exec_raw=function(command) return command end}},
  dispatch=function(command) calls[#calls+1]=command; return {{ok=true}} end,
  bind=function(key,fn,opts)
    binds=binds+1
    local ref=next_ref; next_ref=next_ref+1
    registry[ref]=fn
    return {{arg=tostring(ref),description=opts.description,remove=function(self)
      removed=removed+1; registry[ref]=nil
    end}}
  end}}
local s={}
local originals={{}}
for i,b in ipairs(s.bindings) do
  local command=s.original.commands[i]
  local fn=function() local delivered=command; calls[#calls+1]=delivered end
  originals[i]=fn
  registry[tonumber(b.argument)]=fn
end
{ORPHAN_PREFLIGHT}
{}
{}
"#,
            spec(gateway),
            GATEWAY_LUA,
            scenario
        );
        let mut child = std::process::Command::new("luajit")
            .args(["-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("CPU gateway fixtures require luajit");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "Lua gateway fixture failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn orphaned_callbacks_route_all_chords_only_after_process_socket_and_command_checks() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("trackr-keys-test01/events");
        fs::create_dir(path.parent().unwrap()).unwrap();
        let receiver = UnixDatagram::bind(&path).unwrap();
        let commands = screenshot_commands(Path::new("/fixture/herdr-trackr-tui"), &path).unwrap();
        let templates = screenshot_commands(Path::new("/fixture/herdr-trackr-tui"),
            &root.path().join("trackr-keys-@LEASE@/events")).unwrap();
        let proof = OrphanProof {
            pid: u32::MAX, incarnation: format!("{}:{}:1", uuid::Uuid::nil(), u32::MAX),
            runtime: root.path().into(), command_templates: vec![templates],
        };
        let mut state = gateway(vec![owner("helper", true)]);
        state.original.as_mut().unwrap().commands = commands;
        let setup = format!(r#"
local proof={}
local legacy=s.original
s.original=nil
for i,command in ipairs(legacy.commands) do
  -- gmatch yields a native C closure with the exact first string upvalue.
  originals[i]=string.gmatch(command,'.')
  registry[10000+i]=originals[i]
end
"#, lua_value(&serde_json::to_value(proof).unwrap()));
        fixture(&state, &(setup.clone() + r#"
local ok,err=pcall(reconcile,s,'update',proof)
assert(not ok and tostring(err):find('live socket',1,true))
for i=1,3 do assert(registry[10000+i]==originals[i]) end
"#));
        drop(receiver);
        fixture(&state, &(setup + r#"
local wanted=proof.incarnation
proof.pid=legacy.process.pid; proof.incarnation=legacy.incarnation
assert(not pcall(reconcile,s,'update',proof)) -- original process is alive
proof.pid=4294967295; proof.incarnation=wanted
local replacement=string.gmatch('unrelated command','.')
registry[10003]=replacement
assert(not pcall(reconcile,s,'update',proof))
assert(registry[10001]==originals[1] and registry[10002]==originals[2] and registry[10003]==replacement)
registry[10003]=originals[3]
reconcile(s,'update',proof)
for i=1,3 do registry[10000+i]() end
assert(table.concat(calls,',')=='helper:take,helper:prompt,helper:clear')
s.token='new-receipt'
assert(not pcall(reconcile,s,'update',proof)) -- lost receipt does not evict the live helper
local abandoned=s.owners[1]
s.owners={{lease='new',helper=true,process=legacy.process,incarnation=legacy.incarnation,
  commands={'new:take','new:prompt','new:clear'}}}
abandoned.process={pid=proof.pid}; abandoned.incarnation=proof.incarnation
reconcile(s,'update',proof) -- orphaned gateway wrappers, not raw legacy callbacks
registry[10002](); assert(calls[#calls]=='new:prompt')
s.owners={}; reconcile(s,'release')
for i=1,3 do assert(registry[10000+i]==originals[i]) end
assert(binds==0 and removed==0)
"#));
    }

    #[test]
    fn existing_trackr_callbacks_keep_their_identities_and_restore_exactly() {
        fixture(
            &gateway(vec![owner("helper", true)]),
            r#"
reconcile(s,'update')
for i,b in ipairs(s.bindings) do registry[tonumber(b.argument)]() end
assert(table.concat(calls,',')=='helper:take,helper:prompt,helper:clear')
assert(binds==0)
s.owners={}
reconcile(s,'release')
for i,b in ipairs(s.bindings) do
  assert(registry[tonumber(b.argument)]==originals[i])
  registry[tonumber(b.argument)]()
end
assert(calls[4]=='trackr:take' and calls[6]=='trackr:clear' and binds==0 and removed==0)
"#,
        );
    }

    #[test]
    fn unmapped_helper_receives_all_chords_until_its_terminal_incarnation_changes() {
        let mut helper = owner("helper", true);
        helper.foot = Some(helper.process.clone());
        helper.address = Some("0x123".into());
        helper.app_id = TRACE_APP_ID.into();
        fixture(
            &gateway(vec![helper]),
            r#"
-- The window was verified at registration, but is now off screen.
hl.get_window=function() return nil end
reconcile(s,'update')
for _,b in ipairs(s.bindings) do registry[tonumber(b.argument)]() end
assert(table.concat(calls,',')=='helper:take,helper:prompt,helper:clear')
s.owners[1].foot.start='different-incarnation'
for _,b in ipairs(s.bindings) do registry[tonumber(b.argument)]() end
assert(table.concat(calls,',',4)=='trackr:take,trackr:prompt,trackr:clear')
"#,
        );
    }

    #[test]
    fn helper_stack_restores_previous_owner_and_non_top_close_does_not_steal_priority() {
        let first = gateway(vec![
            owner("first", true),
            owner("second", true),
            owner("third", true),
        ]);
        fixture(
            &first,
            r#"
reconcile(s,'update')
registry[10001]()
assert(calls[#calls]=='third:take')
table.remove(s.owners,2)
reconcile(s,'update')
registry[10002]()
assert(calls[#calls]=='third:prompt')
table.remove(s.owners,2)
reconcile(s,'update')
registry[10003]()
assert(calls[#calls]=='first:clear' and binds==0)
"#,
        );
    }

    #[test]
    fn stale_process_incarnation_does_not_receive_or_block_restoration() {
        let mut state = gateway(vec![owner("live", true), owner("stale", true)]);
        state.owners[1].incarnation.push_str("-reused-pid");
        fixture(
            &state,
            r#"
reconcile(s,'update')
registry[10001]()
assert(calls[#calls]=='live:take')
s.owners[1].incarnation='also-stale'
reconcile(s,'update')
registry[10002]()
assert(calls[#calls]=='trackr:prompt')
"#,
        );
    }

    #[test]
    fn mismatched_original_command_is_a_conflict_without_partial_takeover() {
        fixture(
            &gateway(vec![owner("helper", true)]),
            r#"
s.original.commands[2]='user-owned-command'
local ok=pcall(reconcile,s,'update')
assert(not ok and binds==0 and removed==0)
for i,b in ipairs(s.bindings) do assert(registry[tonumber(b.argument)]==originals[i]) end
assert(rawget(_G,'__herdr_trackr_screenshot_gateway_v1')==nil)
"#,
        );
    }

    #[test]
    fn user_callback_replacement_is_never_overwritten_during_release() {
        fixture(
            &gateway(vec![owner("helper", true)]),
            r#"
reconcile(s,'update')
local replacement=function() calls[#calls+1]='user' end
registry[10002]=replacement
s.owners={}
assert(not pcall(reconcile,s,'release'))
assert(registry[10002]==replacement and removed==0 and binds==0)
registry[10002]()
assert(calls[#calls]=='user')
"#,
        );
    }

    #[test]
    fn standalone_gateway_registers_once_and_preserves_bindings_across_owner_closes() {
        let mut state = gateway(vec![owner("trackr", false), owner("helper", true)]);
        state.original = None;
        state.bindings.clear();
        fixture(
            &state,
            r#"
reconcile(s,'update')
assert(binds==3)
registry[20001]()
assert(calls[#calls]=='helper:take')
table.remove(s.owners,1)
reconcile(s,'update')
registry[20002]()
assert(calls[#calls]=='helper:prompt' and binds==3 and removed==0)
s.owners={}
reconcile(s,'release')
assert(binds==3 and removed==3)
assert(registry[20001]==nil and registry[20002]==nil and registry[20003]==nil)
"#,
        );
    }

    #[test]
    fn natural_legacy_exit_recovers_only_new_helper_owned_bindings() {
        fixture(
            &gateway(vec![owner("helper", true)]),
            r#"
reconcile(s,'update')
-- hl.unbind removes legacy registrations but retains these registry refs.
-- The prior exact process incarnation is now gone.
s.original.incarnation='previous-process-incarnation'
reconcile(s,'recover')
assert(binds==3 and removed==0 and s.original==nil)
for i=1,3 do assert(registry[10000+i]==originals[i]) end
registry[20001]()
registry[20002]()
registry[20003]()
assert(table.concat(calls,',')=='helper:take,helper:prompt,helper:clear')
s.owners={}
reconcile(s,'release')
assert(removed==3)
for i=1,3 do
  assert(registry[20000+i]==nil)
  assert(registry[10000+i]==originals[i])
end
"#,
        );
    }

    #[test]
    fn legacy_recovery_refuses_a_still_live_original_in_lua() {
        fixture(
            &gateway(vec![owner("helper", true)]),
            r#"
reconcile(s,'update')
assert(not pcall(reconcile,s,'recover'))
assert(binds==0 and removed==0)
registry[10001]()
assert(calls[#calls]=='helper:take')
"#,
        );
    }

    #[test]
    fn legacy_recovery_requires_proven_death_total_chord_absence_and_live_helper_socket() {
        let runtime = tempfile::tempdir().unwrap();
        let receiver = ScreenshotHotkeySocket::bind(runtime.path()).unwrap();
        let mut helper = owner("helper", true);
        helper.socket = receiver.path();
        let mut state = gateway(vec![helper]);
        assert!(legacy_recovery_allowed(&state, &[]).is_err());
        state
            .original
            .as_mut()
            .unwrap()
            .incarnation
            .push_str("-previous-incarnation");
        assert!(legacy_recovery_allowed(&state, &[]).is_ok());
        let user =
            serde_json::json!({"key":"X","modmask":9,"dispatcher":"exec","arg":"user-screenshot"});
        assert!(legacy_recovery_allowed(&state, &[user]).is_err());
        let survivor =
            serde_json::json!({"key":"Z","modmask":9,"dispatcher":"__lua","arg":"10001"});
        assert!(legacy_recovery_allowed(&state, &[survivor]).is_err());
        drop(receiver);
        assert!(legacy_recovery_allowed(&state, &[]).is_err());
    }
}
