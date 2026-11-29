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
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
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
    process::{CommandChild, ProcessIdentity},
    types::{ProjectList, QueueState},
};

const CLI_TIMEOUT: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(25);
const POLL: Duration = Duration::from_millis(200);
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;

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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchMode {
    Desktop,
    BackendOnly,
}

/// Derive service identity from the canonical (or not-yet-created, normalized) config path.
pub(crate) fn service_identity(config_path: &Path) -> (String, String) {
    let identity = format!("{:x}", Sha256::digest(config_path.as_os_str().as_bytes()));
    let prefix = format!("herdr-trackr-{}", &identity[..16]);
    (identity, prefix)
}

/// Start only missing, launcher-owned services. Reusing an HTTP backend performs
/// read-only identity checks; the launcher never changes tasks or queue playback.
pub async fn launch(config_path: &Path, config: &LaunchConfig, mode: LaunchMode) -> Result<()> {
    validate_config(config_path, config, mode)?;
    let config_path = config_path
        .canonicalize()
        .context("Cannot resolve launcher configuration")?;
    let (identity, prefix) = service_identity(&config_path);
    let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(config)?));
    let units = Units {
        backend: format!("{prefix}-backend.service"),
        dashboard: format!("{prefix}-dashboard.service"),
        herdr: format!("{prefix}-herdr.service"),
        // Persisted ownership protocol, not UI branding; the updater verifies these exact bytes.
        description: format!("Herdr Trackr launcher {identity} {fingerprint}"),
    };
    timeout(Duration::from_secs(120), launch_inner(&config_path, config, &units, mode))
        .await
        .with_context(|| format!(
            "Trackr launch exceeded 120 seconds. Services may still be starting; rerunning is safe. Inspect systemctl --user status {} {} {}",
            units.backend, units.dashboard, units.herdr
        ))?
}

fn validate_config(config_path: &Path, config: &LaunchConfig, mode: LaunchMode) -> Result<()> {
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
            !session.is_empty()
                && !session.starts_with('-')
                && session
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "herdr_session must be a nonempty session name containing only letters, digits, '-' and '_', without a leading '-'"
        );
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
}

fn identity_variable(name: &str) -> bool {
    (name.starts_with("HERDR_") && name != "HERDR_CONFIG_PATH")
        || name.starts_with("PI_TOOL_BRIDGE_")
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
        let mut paths = env::split_paths(&inherited)
            .map(|p| config.workdir.join(p))
            .collect::<Vec<_>>();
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
        let herdr = find("herdr")?;
        let omp = if let Some(explicit) = env::var_os("TRACKR_OMP_BIN") {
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
        let mut forwarded = Vec::new();
        for (name, _) in env::vars_os() {
            let Some(name) = name.to_str() else { continue };
            if identity_variable(name) {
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
        })
    }

    fn herdr_command(&self, args: &[&str], socket: Option<&Path>) -> Command {
        let mut command = Command::new(&self.herdr);
        command
            .current_dir(&self.config.workdir)
            .env("PATH", &self.path)
            .env("HOME", &self.home)
            .env("PWD", &self.config.workdir);
        for name in &self.unset {
            command.env_remove(name);
        }
        if let Some(session) = &self.config.herdr_session {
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
        let mut unset = self
            .unset
            .iter()
            .filter(|name| {
                socket.is_none() || !matches!(name.as_str(), "HERDR_ENV" | "HERDR_SOCKET_PATH")
            })
            .cloned()
            .collect::<Vec<_>>();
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
        command.arg(format!("--setenv=PATH={}", self.path));
        command.arg(format!("--setenv=HOME={}", path_text(&self.home)?));
        command.arg(format!("--setenv=PWD={}", path_text(&self.config.workdir)?));
        command.arg(format!("--setenv=TRACKR_OMP_BIN={}", path_text(&self.omp)?));
        if let Some(prefix) = unit.strip_suffix("-backend.service") {
            command.arg(format!(
                "--setenv=TRACKR_DASHBOARD_UNIT={prefix}-dashboard.service"
            ));
        }
        if let Some(socket) = socket {
            command.args([
                "--setenv=HERDR_ENV=1",
                &format!("--setenv=HERDR_SOCKET_PATH={}", path_text(socket)?),
            ]);
        }
        command.arg("--").arg(executable).args(args);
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

    async fn herdr_status(&self) -> Result<HerdrStatus> {
        let output = cli(self.herdr_command(&["status", "server", "--json"], None)).await?;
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
            status.session == self.config.herdr_session,
            "Herdr returned a different session than configured; check HERDR_CONFIG_PATH and the installed Herdr version"
        );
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

    async fn snapshot(&self, socket: &Path) -> Result<()> {
        let bytes = checked_cli(self.herdr_command(&["api", "snapshot"], Some(socket)))
            .await
            .context("Herdr socket did not answer api snapshot")?;
        let _: SnapshotResponse =
            serde_json::from_slice(&bytes).context("Herdr socket returned an invalid snapshot")?;
        Ok(())
    }

    async fn ensure_herdr(&self, units: &Units) -> Result<PathBuf> {
        let status = self.herdr_status().await?;
        if status.running {
            self.snapshot(&status.socket)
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
            match self.herdr_status().await {
                Ok(status) if status.running => match self.snapshot(&status.socket).await {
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

async fn endpoint(client: &reqwest::Client, address: SocketAddr) -> Result<Endpoint> {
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
) -> Result<()> {
    let _lock = LaunchLock::acquire(config_path).await?;
    prepare_save_directory(&config.save_directory)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(3))
        .build()?;
    // Diagnose foreign or unhealthy listeners before creating any desktop/backend service.
    let reused_backend = endpoint(&client, config.listen).await? == Endpoint::Trackr;
    let runtime = Runtime::prepare(config, mode).await?;
    let backend = runtime
        .reusable_state(&units.backend, &units.description)
        .await?;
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
    let socket = runtime.ensure_herdr(units).await?;
    if !reused_backend {
        // Recheck after Herdr startup: a listener may have appeared while we waited.
        let now = endpoint(&client, config.listen).await?;
        if now == Endpoint::Absent && backend.is_none() {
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
            match endpoint(&client, config.listen).await {
                Ok(Endpoint::Trackr) => break,
                Ok(Endpoint::Absent) => {}
                Err(error) => last_error = format!("{error:#}"),
            }
            if runtime
                .state(&units.backend, &units.description)
                .await?
                .as_ref()
                .is_none_or(UnitState::stopped)
            {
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
    if mode == LaunchMode::BackendOnly {
        println!(
            "Trackr backend {} at http://{} (existing Herdr session; no dashboard opened).",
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
        endpoint(&client, config.listen).await? == Endpoint::Trackr,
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

        assert_eq!(endpoint(&client, address).await.unwrap(), Endpoint::Trackr);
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
        assert!(endpoint(&client, address).await.is_err());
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
        assert!(endpoint(&client, address).await.is_err());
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
