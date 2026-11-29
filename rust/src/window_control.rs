use std::{
    env, fs,
    io::{Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixDatagram, UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::process::ProcessIdentity;

pub const APP_ID: &str = "herdr-trackr";
const IPC_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RESPONSE: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction {
    Minimize,
    Maximize,
    Close,
}

/// Read-only capability probe for deciding whether to show native controls.
/// It validates this dashboard's window and the required Lua API without
/// dispatching an action. Call off the UI thread and cache the result.
pub fn capability() -> Result<()> {
    let foot = own_foot()?;
    let compositor = Compositor::connect()?;
    let window = compositor.window(&foot)?;
    compositor.act(
        &foot,
        &window,
        "assert(type(hl.dispatch)=='function' and type(hl.get_workspace)=='function' \
         and type(hl.get_active_workspace)=='function' and hl.dsp and hl.dsp.window \
         and type(hl.dsp.focus)=='function' and type(hl.dsp.window.move)=='function' \
         and type(hl.dsp.window.fullscreen)=='function' and type(hl.dsp.window.close)=='function', \
         'Required Hyprland Lua window controls are unavailable')",
    )
}

/// Control only the dedicated Foot window containing this dashboard.
/// Hyprland has no native minimize operation: Minimize parks the still-running
/// window on a private special workspace; the launcher brings it back.
pub fn perform(action: WindowAction) -> Result<()> {
    let foot = own_foot()?;
    let compositor = Compositor::connect()?;
    let window = compositor.window(&foot)?;
    let parking = parking_workspace(foot.pid);
    let body = match action {
        WindowAction::Minimize => format!(
            "assert(not w.group, 'Ungroup the dashboard before minimizing'); \
             assert(not w.pinned, 'Unpin the dashboard before minimizing'); \
             local p=hl.get_workspace('{parking}'); \
             assert(not p or (not p.visible and p.windows==0), 'Dashboard parking workspace is occupied or visible'); \
             run(hl.dsp.window.move({{window=w,workspace='{parking}',follow=false}})); \
             assert(w.workspace and w.workspace.config_name=='{parking}' and not w.workspace.visible, 'Dashboard did not park')"
        ),
        WindowAction::Maximize => String::from(
            "local before=w.fullscreen; \
             run(hl.dsp.window.fullscreen({window=w,mode='maximized',action='toggle'})); \
             assert(w.fullscreen~=before, 'Dashboard maximize state did not change')",
        ),
        WindowAction::Close => String::from("run(hl.dsp.window.close({window=w}))"),
    };
    compositor.act(&foot, &window, &body)
}

/// Called only after the launcher verifies the dashboard's systemd unit and
/// executable process. A parked window is moved to the current normal workspace,
/// not replaced with a second dashboard or a new backend.
pub(crate) fn restore_dashboard(pid: u32) -> Result<()> {
    let foot = foot_identity(pid)?;
    let compositor = Compositor::connect()?;
    let window = compositor.window(&foot)?;
    let parking = parking_workspace(pid);
    compositor.act(
        &foot,
        &window,
        &format!(
            "if w.workspace and w.workspace.config_name=='{parking}' then \
             assert(not w.group and not w.pinned, 'Cannot restore a grouped or pinned dashboard'); \
             local destination=hl.get_active_workspace(); \
             assert(destination and not destination.special, 'No normal workspace is available for the dashboard'); \
             run(hl.dsp.window.move({{window=w,workspace=destination,follow=false}})); \
             assert(w.workspace and w.workspace.id==destination.id, 'Dashboard did not leave its parking workspace'); \
             end; run(hl.dsp.focus({{window=w}})); \
             assert(w.active, 'Dashboard was not focused')"
        ),
    )
}

fn parking_workspace(pid: u32) -> String {
    format!("special:herdr-trackr-parked-{pid}")
}

fn foot_identity(pid: u32) -> Result<ProcessIdentity> {
    let identity =
        ProcessIdentity::read(pid).context("Dashboard terminal process is no longer alive")?;
    let process = PathBuf::from(format!("/proc/{pid}"));
    ensure!(
        fs::metadata(&process)?.uid() == unsafe { libc::geteuid() },
        "Dashboard terminal is not owned by this user"
    );
    let executable = fs::read_link(process.join("exe"))?;
    ensure!(
        executable.file_name().is_some_and(|name| name == "foot"),
        "Window controls require the launcher's dedicated Foot terminal"
    );
    ensure!(identity.alive(), "Dashboard terminal identity changed");
    Ok(identity)
}

fn own_foot() -> Result<ProcessIdentity> {
    let mut pid = std::process::id();
    for _ in 0..64 {
        let identity =
            ProcessIdentity::read(pid).context("Dashboard process ancestry disappeared")?;
        let process = PathBuf::from(format!("/proc/{pid}"));
        let executable = fs::read_link(process.join("exe"))?;
        if executable.file_name().is_some_and(|name| name == "foot") {
            let foot = foot_identity(pid)?;
            ensure!(foot == identity, "Dashboard terminal identity changed");
            return Ok(foot);
        }
        let stat = fs::read_to_string(process.join("stat"))?;
        let parent: u32 = stat
            .rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().nth(1))
            .context("Cannot determine dashboard terminal ancestry")?
            .parse()?;
        ensure!(identity.alive(), "Dashboard process ancestry changed");
        if parent <= 1 || parent == pid {
            break;
        }
        pid = parent;
    }
    bail!("Window controls require a dedicated Foot dashboard; open it with /trackr")
}

#[derive(Deserialize)]
struct Window {
    pid: u32,
    address: String,
    class: String,
    mapped: bool,
}

struct Compositor {
    socket: PathBuf,
}

impl Compositor {
    fn connect() -> Result<Self> {
        let signature = env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .context("Window controls require a Hyprland Lua desktop session")?;
        ensure!(
            !signature.is_empty()
                && signature
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
            "Invalid Hyprland instance signature"
        );
        let runtime = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .context("XDG_RUNTIME_DIR is unavailable for window controls")?;
        ensure!(runtime.is_absolute(), "XDG_RUNTIME_DIR must be absolute");
        let metadata = fs::symlink_metadata(&runtime)?;
        ensure!(
            metadata.is_dir()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0,
            "Window controls require a private, user-owned runtime directory"
        );
        let socket = runtime.join("hypr").join(signature).join(".socket.sock");
        let metadata =
            fs::symlink_metadata(&socket).context("Hyprland command socket is unavailable")?;
        ensure!(
            metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() },
            "Hyprland command socket is not owned by this user"
        );
        Ok(Self { socket })
    }

    fn request(&self, request: &str) -> Result<Vec<u8>> {
        let mut stream = UnixStream::connect(&self.socket).context("Connect to Hyprland")?;
        stream.set_read_timeout(Some(IPC_TIMEOUT))?;
        stream.set_write_timeout(Some(IPC_TIMEOUT))?;
        stream
            .write_all(request.as_bytes())
            .context("Send Hyprland command")?;
        // HyprCtl reads 1023-byte chunks until a short read or EOF. Signal EOF
        // even when this (potentially large Lua) request is an exact multiple.
        stream
            .shutdown(std::net::Shutdown::Write)
            .context("Finish Hyprland command")?;
        let mut response = Vec::new();
        stream
            .take(MAX_RESPONSE + 1)
            .read_to_end(&mut response)
            .context(
                "Read Hyprland response (the requested action may already have been applied)",
            )?;
        ensure!(
            response.len() as u64 <= MAX_RESPONSE,
            "Hyprland response exceeds the safety limit"
        );
        Ok(response)
    }

    fn mapped_window(&self, foot: &ProcessIdentity) -> Result<Option<Window>> {
        let windows: Vec<Window> = serde_json::from_slice(&self.request("j/clients")?)
            .context("Hyprland did not return its window list")?;
        let mut matching = windows
            .into_iter()
            .filter(|w| w.pid == foot.pid && w.class == APP_ID);
        let Some(window) = matching.next() else {
            return Ok(None);
        };
        ensure!(
            matching.next().is_none(),
            "Dashboard terminal owns multiple matching windows; refusing an ambiguous action"
        );
        if !window.mapped {
            return Ok(None);
        }
        let hex = window
            .address
            .strip_prefix("0x")
            .context("Invalid Hyprland window address")?;
        ensure!(
            !hex.is_empty() && hex.len() <= 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid Hyprland window address"
        );
        ensure!(foot.alive(), "Dashboard terminal identity changed");
        Ok(Some(window))
    }

    fn window(&self, foot: &ProcessIdentity) -> Result<Window> {
        self.mapped_window(foot)?
            .context("No dedicated herdr-trackr window belongs to this Foot process; reopen the dashboard after reinstalling")
    }

    fn act(&self, foot: &ProcessIdentity, window: &Window, body: &str) -> Result<()> {
        ensure!(foot.alive(), "Dashboard terminal is no longer alive");
        // Recheck the address, PID and app-id in the compositor's own event loop.
        // A vanished selector must never fall back to whichever window is active.
        // Only validated hexadecimal addresses, numeric PIDs and fixed code enter Lua.
        let command = format!(
            "/eval local w=hl.get_window('address:{}'); \
             assert(w and w.mapped and w.pid=={} and w.class=='{APP_ID}', 'Dashboard window identity changed'); \
             local function run(d) local r=hl.dispatch(d); \
             assert(r and r.ok, r and r.error or 'Hyprland rejected the window action') end; {body}",
            window.address, foot.pid,
        );
        let response = self.request(&command)?;
        ensure!(
            response.trim_ascii() == b"ok",
            "Hyprland Lua window action failed: {}",
            String::from_utf8_lossy(&response)
                .chars()
                .take(1200)
                .collect::<String>()
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
#[repr(u8)]
pub enum ScreenshotHotkeyAction {
    Take = 0,
    Prompt = 1,
    Clear = 2,
}

impl ScreenshotHotkeyAction {
    pub fn code(self) -> u8 {
        self as u8
    }

    fn token(self) -> &'static str {
        match self {
            Self::Take => "take",
            Self::Prompt => "prompt",
            Self::Clear => "clear",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Take => "Take",
            Self::Prompt => "Prompt",
            Self::Clear => "Clear",
        }
    }
}

const SCREENSHOT_HOTKEYS: [(&str, ScreenshotHotkeyAction); 3] = [
    ("Z", ScreenshotHotkeyAction::Take),
    ("X", ScreenshotHotkeyAction::Prompt),
    ("C", ScreenshotHotkeyAction::Clear),
];
const SCREENSHOT_HOTKEY_MODMASK: i64 = 9; // Alt + Shift.
const SCREENSHOT_HOTKEY_PREFIX: &str = "Trackr Screenshot";

struct ScreenshotHotkeySocket {
    socket: UnixDatagram,
    directory: tempfile::TempDir,
}

impl ScreenshotHotkeySocket {
    fn bind(runtime: &Path) -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("trackr-keys-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(runtime)?;
        let socket = UnixDatagram::bind(directory.path().join("events"))?;
        socket.set_nonblocking(true)?;
        Ok(Self { socket, directory })
    }

    fn path(&self) -> PathBuf {
        self.directory.path().join("events")
    }

    fn receive(&self) -> Result<Option<ScreenshotHotkeyAction>> {
        let mut buffer = [0; 2];
        let count = match self.socket.recv(&mut buffer) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(count == 1, "Invalid global screenshot action packet");
        match buffer[0] {
            0 => Ok(Some(ScreenshotHotkeyAction::Take)),
            1 => Ok(Some(ScreenshotHotkeyAction::Prompt)),
            2 => Ok(Some(ScreenshotHotkeyAction::Clear)),
            _ => bail!("Unknown global screenshot action"),
        }
    }
}

/// Send one explicitly chosen action to one existing private dashboard receiver.
/// This does not discover a dashboard, select a backend, or synthesize a key.
pub fn send_screenshot_hotkey(path: &Path, action: ScreenshotHotkeyAction) -> Result<()> {
    ensure!(
        path.is_absolute(),
        "Global screenshot socket must be absolute"
    );
    let parent = path
        .parent()
        .context("Global screenshot socket has no parent")?;
    let metadata = fs::symlink_metadata(parent)?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o077 == 0,
        "Global screenshot receiver must have a private user-owned directory"
    );
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() },
        "Global screenshot receiver is not a user-owned socket"
    );
    let socket = UnixDatagram::unbound()?;
    socket.set_write_timeout(Some(IPC_TIMEOUT))?;
    ensure!(
        socket.send_to(&[action.code()], path)? == 1,
        "Global screenshot action was not delivered"
    );
    Ok(())
}

mod screenshot_gateway;
pub use screenshot_gateway::{
    GlobalScreenshotHotkeys, forward_trace_helper_screenshot_hotkey, install_screenshot_hotkeys,
    install_trace_helper_screenshot_hotkeys,
};

fn screenshot_hotkey_matches(bind: &serde_json::Value, key: &str) -> bool {
    bind["key"]
        .as_str()
        .is_some_and(|bound| bound.eq_ignore_ascii_case(key))
        && bind["modmask"].as_i64() == Some(SCREENSHOT_HOTKEY_MODMASK)
}

fn stale_screenshot_hotkey_owner(description: &str) -> Option<(u32, String)> {
    let mut parts = description
        .strip_prefix(SCREENSHOT_HOTKEY_PREFIX)?
        .split_whitespace();
    if !matches!(parts.next()?, "Take" | "Prompt" | "Clear") {
        return None;
    }
    let incarnation = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let mut fields = incarnation.split(':');
    let boot_id = fields.next()?;
    let pid = fields.next()?.parse().ok()?;
    let start_time = fields.next()?;
    if boot_id.is_empty() || start_time.is_empty() || fields.next().is_some() {
        return None;
    }
    Some((pid, incarnation.to_owned()))
}

impl Compositor {
    fn screenshot_binds(&self) -> Result<Vec<serde_json::Value>> {
        let binds: serde_json::Value = serde_json::from_slice(&self.request("j/binds")?)
            .context("Hyprland did not return its keybinding list")?;
        binds
            .as_array()
            .cloned()
            .context("Hyprland returned an invalid keybinding list")
    }
}

#[cfg(test)]
mod screenshot_hotkey_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn global_actions_reach_only_the_explicit_live_dashboard() {
        let runtime = tempfile::tempdir().unwrap();
        let first = ScreenshotHotkeySocket::bind(runtime.path()).unwrap();
        let other = ScreenshotHotkeySocket::bind(runtime.path()).unwrap();
        send_screenshot_hotkey(&first.path(), ScreenshotHotkeyAction::Prompt).unwrap();
        assert_eq!(
            first.receive().unwrap(),
            Some(ScreenshotHotkeyAction::Prompt)
        );
        assert_eq!(other.receive().unwrap(), None);
        let retired = first.path();
        drop(first);
        assert!(send_screenshot_hotkey(&retired, ScreenshotHotkeyAction::Clear).is_err());
        assert_eq!(other.receive().unwrap(), None);
    }

    #[test]
    fn malformed_or_nonprivate_global_action_delivery_is_rejected() {
        use std::os::unix::fs::PermissionsExt;
        let runtime = tempfile::tempdir().unwrap();
        let receiver = ScreenshotHotkeySocket::bind(runtime.path()).unwrap();
        let sender = UnixDatagram::unbound().unwrap();
        sender.send_to(&[9], receiver.path()).unwrap();
        assert!(receiver.receive().is_err());
        sender.send_to(&[0, 1], receiver.path()).unwrap();
        assert!(receiver.receive().is_err());
        assert_eq!(receiver.receive().unwrap(), None);
        fs::set_permissions(receiver.directory.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(send_screenshot_hotkey(&receiver.path(), ScreenshotHotkeyAction::Take).is_err());
        assert_eq!(receiver.receive().unwrap(), None);
    }

    fn compositor_fixture(
        responses: Vec<String>,
    ) -> (tempfile::TempDir, Compositor, std::thread::JoinHandle<()>) {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("compositor.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            for response in responses {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "fixture request deadline"
                            );
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut request = [0; 9];
                stream.read_exact(&mut request).unwrap();
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (directory, Compositor { socket }, server)
    }

    #[test]
    fn global_registration_waits_until_the_exact_dashboard_is_mapped() {
        let foot = ProcessIdentity::read(std::process::id()).unwrap();
        let (_directory, compositor, server) = compositor_fixture(vec![
            "[]".into(),
            json!([{"pid":foot.pid,"address":"0x123","class":APP_ID,"mapped":false}]).to_string(),
            json!([{"pid":foot.pid,"address":"0x123","class":APP_ID,"mapped":true}]).to_string(),
        ]);
        let window = screenshot_gateway::wait_for_app_window(&compositor, &foot, APP_ID).unwrap();
        assert!(window.mapped);
        assert_eq!(window.pid, foot.pid);
        server.join().unwrap();
    }

    #[test]
    fn malformed_window_evidence_is_not_retried_as_startup_readiness() {
        let foot = ProcessIdentity::read(std::process::id()).unwrap();
        let (_directory, compositor, server) = compositor_fixture(vec!["invalid JSON".into()]);
        let error = screenshot_gateway::wait_for_app_window(&compositor, &foot, APP_ID)
            .err()
            .unwrap();
        assert!(error.downcast_ref::<serde_json::Error>().is_some());
        server.join().unwrap();
    }

    #[test]
    fn lua_requests_finish_at_an_exact_hyprctl_chunk_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fixture.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap();
            assert_eq!(request, vec![b'x'; 1023 * 3]);
            stream.write_all(b"ok").unwrap();
        });
        assert_eq!(
            Compositor { socket: path }
                .request(&"x".repeat(1023 * 3))
                .unwrap(),
            b"ok"
        );
        server.join().unwrap();
    }

    #[test]
    fn only_exact_alt_shift_letter_bindings_are_conflicts() {
        let conflict = json!({"key":"X","modmask":9});
        let other_modifier = json!({"key":"X","modmask":8});
        let other_key = json!({"key":"Z","modmask":9});
        assert!(screenshot_hotkey_matches(&conflict, "X"));
        assert!(screenshot_hotkey_matches(
            &json!({"key":"x","modmask":9}),
            "X"
        ));
        assert!(!screenshot_hotkey_matches(&conflict, "Z"));
        assert!(!screenshot_hotkey_matches(&other_modifier, "X"));
        assert!(!screenshot_hotkey_matches(&other_key, "X"));
    }

    #[test]
    fn only_trackr_hotkey_descriptions_with_exact_process_identity_are_stale_candidates() {
        assert_eq!(
            stale_screenshot_hotkey_owner("Trackr Screenshot Prompt boot:9:12345"),
            Some((9, "boot:9:12345".into()))
        );
        assert!(stale_screenshot_hotkey_owner("User Screenshot Prompt").is_none());
        assert!(
            stale_screenshot_hotkey_owner("Trackr Screenshot Prompt not-an-incarnation")
                .is_none()
        );
        assert!(
            stale_screenshot_hotkey_owner("Trackr Screenshot Something 9:boot:12345")
                .is_none()
        );
    }
}
