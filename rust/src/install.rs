use std::{
    borrow::Cow,
    collections::BTreeMap,
    env,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::launcher::{APPLICATION_SLICE, LaunchConfig, prepare_save_directory, service_identity};

const BINARIES: [&str; 3] = ["herdr-trackr", "herdr-trackr-tui", "herdr-trackr-launch"];
const MANIFEST_NAME: &str = ".herdr-trackr-install.json";
const OWNER: &str = "herdr-trackr-launch/v1";
const EXTENSION_OWNERSHIP: &str = ".herdr-trackr-extension.json";
const EXTENSION_TEMPLATE: &str = include_str!("../assets/omp_launch.ts");
const EXTENSION_MODULES: [(&str, &[u8]); 3] = [
    ("questions.ts", include_bytes!("../assets/omp_questions.ts")),
    ("todos.ts", include_bytes!("../assets/omp_todos.ts")),
    ("screenshots.ts", include_bytes!("../assets/omp_screenshots.ts")),
];

#[derive(Debug, Default, Args)]
pub struct InstallOptions {
    #[arg(skip)]
    pub config: Option<PathBuf>,
    /// Install executables here (default: $HOME/.local/bin).
    #[arg(long)]
    pub bin_dir: Option<PathBuf>,
    /// OMP agent directory (default: $PI_CODING_AGENT_DIR or $HOME/.omp/agent).
    #[arg(long)]
    pub agent_dir: Option<PathBuf>,
    /// SQLite database path (default: $XDG_DATA_HOME/herdr-trackr/tasks.sqlite3).
    /// The backend creates private files. Existing database and .lock files must be regular files you own, with a single link and no group or other permissions (use 0600).
    #[arg(long)]
    pub database: Option<PathBuf>,
    /// Existing working directory for Trackr execution (default: current directory).
    #[arg(long)]
    pub workdir: Option<PathBuf>,
    /// Private project snapshot directory (default: the project working directory/saves).
    #[arg(long)]
    pub save_directory: Option<PathBuf>,
    /// Backend address; must be 127.0.0.1 with a nonzero port (default: 127.0.0.1:8000).
    #[arg(long)]
    pub listen: Option<SocketAddr>,
    /// Isolated Herdr session name; an empty value selects the default session.
    #[arg(long)]
    pub herdr_session: Option<String>,
    /// Native dashboard window title (default: Trackr).
    #[arg(long)]
    pub title: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    owner: String,
    binaries: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending_binaries: BTreeMap<String, String>,
}

#[derive(Debug, Subcommand)]
pub enum ExtensionCommand {
    /// Enable Trackr integration for ordinary sessions the next time OMP starts.
    Enable,
    /// Disable Trackr integration for ordinary sessions the next time OMP starts.
    Disable,
    /// Show whether the extension will be enabled at the next launch, without contacting Trackr or OMP.
    Status,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExtensionState {
    enabled: bool,
}

pub(crate) fn extension_state_path(config: &Path) -> PathBuf {
    let mut path = config.as_os_str().to_owned();
    path.push(".extension.json");
    PathBuf::from(path)
}

/// Explicit enablement starts a new observation window; old native prompts never backfill.
pub(crate) fn native_observations_since(path: &Path) -> Result<Option<u128>> {
    match read_extension_state(path)? {
        None => Ok(Some(0)),
        Some(state) if !state.enabled => Ok(None),
        Some(_) => Ok(Some(
            fs::metadata(path)?
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis(),
        )),
    }
}

fn read_extension_state(path: &Path) -> Result<Option<ExtensionState>> {
    if !regular_file(path)? {
        return Ok(None);
    }
    serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!(
            "Invalid Trackr extension state {}: expected {{\"enabled\":true}} or {{\"enabled\":false}}; use extension enable or extension disable with the same --config to repair it",
            path.display()
        ))
        .map(Some)
}

/// Manage only extension-owned state; no backend, OMP settings or live session access.
pub fn run_extension(config: Option<&Path>, command: ExtensionCommand) -> Result<()> {
    let config = absolute(&match config {
        Some(path) => path.to_owned(),
        None => default_config_path()?,
    })?;
    let config = match fs::canonicalize(&config) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => config,
        Err(error) => return Err(error).context("Resolve launch configuration path"),
    };
    let path = extension_state_path(&config);
    match command {
        ExtensionCommand::Enable | ExtensionCommand::Disable => {
            regular_file(&path)?;
            let state = ExtensionState {
                enabled: matches!(command, ExtensionCommand::Enable),
            };
            commit(
                stage_bytes(&path, &serde_json::to_vec_pretty(&state)?, 0o600)?,
                &path,
            )?;
        }
        ExtensionCommand::Status => {}
    }
    let state = read_extension_state(&path)?;
    println!("Launch configuration: {}", config.display());
    println!("Extension state: {}", path.display());
    println!(
        "Trackr extension for ordinary sessions: {}{}",
        if state.as_ref().is_none_or(|state| state.enabled) {
            "enabled"
        } else {
            "disabled"
        },
        if state.is_none() {
            " (no state file; enabled for compatibility)"
        } else {
            ""
        }
    );
    println!(
        "Restart OMP to apply changes. Existing sessions keep their hooks and won't replay prompts."
    );
    println!(
        "This setting doesn't affect managed task bridges. To skip extension discovery for an ordinary session, run omp --no-extensions."
    );
    Ok(())
}

fn home() -> Result<PathBuf> {
    env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .context(
            "HOME is unset; supply explicit --bin-dir, --agent-dir, --config and --database paths",
        )
}

fn xdg_home(variable: &str, fallback: &str) -> Result<PathBuf> {
    match env::var_os(variable).filter(|value| !value.is_empty()) {
        Some(path) if Path::new(&path).is_absolute() => Ok(path.into()),
        _ => Ok(home()?.join(fallback)),
    }
}

pub fn default_config_path() -> Result<PathBuf> {
    Ok(xdg_home("XDG_CONFIG_HOME", ".config")?.join("herdr-trackr/launch.json"))
}

fn absolute(path: &Path) -> Result<PathBuf> {
    let absolute =
        std::path::absolute(path).with_context(|| format!("Resolve path {}", path.display()))?;
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => resolved.push(other.as_os_str()),
        }
        // Resolve directory aliases before comparing destinations, but leave final
        // file symlinks intact so collision checks can refuse them.
        if resolved.is_dir() {
            resolved = fs::canonicalize(&resolved)
                .with_context(|| format!("Resolve directory {}", resolved.display()))?;
        }
    }
    Ok(resolved)
}

fn regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_file(),
                "Refusing to replace {}: it is not a regular file (symlinks are not followed)",
                path.display()
            );
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("Inspect {}", path.display())),
    }
}

fn digest(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("Read {}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn read_manifest(path: &Path) -> Result<Option<Manifest>> {
    if !regular_file(path)? {
        return Ok(None);
    }
    let manifest: Manifest = serde_json::from_slice(&fs::read(path)?).with_context(|| {
        format!(
            "Unrecognized installation manifest at {}. Move it aside before installing",
            path.display()
        )
    })?;
    ensure!(
        manifest.owner == OWNER,
        "Unrelated installation manifest at {}",
        path.display()
    );
    Ok(Some(manifest))
}

fn check_binary_destination(
    path: &Path,
    name: &str,
    manifest: Option<&Manifest>,
) -> Result<Option<String>> {
    if !regular_file(path)? {
        return Ok(None);
    }
    let actual = digest(path)?;
    ensure!(
        manifest.is_some_and(|value| {
            value.binaries.get(name) == Some(&actual)
                || value.pending_binaries.get(name) == Some(&actual)
        }),
        "Won't overwrite an unrelated or modified executable at {}. Choose another --bin-dir or move the file aside",
        path.display()
    );
    Ok(Some(actual))
}

/// This witness belongs to a single discovery slot, not a binary prefix. A
/// prefix relocation keeps its owner; a second config cannot take over by
/// rendering another syntactically valid managed extension.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExtensionOwnership<'a> {
    config: Cow<'a, Path>,
    sha256: Vec<String>,
}

fn lock_extension_directory(directory: &Path) -> Result<File> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(directory)?;
    // Serialize competing installers even before either one has a manifest.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context("Cannot lock OMP extension directory for installation");
    }
    Ok(file)
}

fn check_extension(
    path: &Path,
    ownership_path: &Path,
    config: &Path,
    legacy: Option<(&Path, SocketAddr)>,
) -> Result<Option<String>> {
    let actual = regular_file(path)?.then(|| digest(path)).transpose()?;
    if regular_file(ownership_path)? {
        let metadata = fs::symlink_metadata(ownership_path)?;
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() }
                && metadata.nlink() == 1
                && metadata.mode() & 0o777 == 0o600,
            "OMP extension ownership record must be a private singly linked file (mode 0600)"
        );
        let bytes = fs::read(ownership_path)?;
        let record: ExtensionOwnership = serde_json::from_slice(&bytes)
            .context("Unrecognized OMP extension ownership record. Move it aside before installing")?;
        ensure!(
            record.config.as_ref() == config
                && (1..=2).contains(&record.sha256.len())
                && record.sha256.iter().all(|h| h.len() == 64
                    && h.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))),
            "OMP extension directory belongs to a different configuration or has invalid ownership: {}. Choose another --agent-dir",
            path.display()
        );
        ensure!(
            actual.as_ref().is_none_or(|hash| record.sha256.contains(hash)),
            "Won't overwrite an unrelated or modified OMP extension at {}. Move the file aside before installing",
            path.display()
        );
    } else if let Some(hash) = &actual {
        // Old installations have no independent digest. Accept only exact
        // regenerable bytes for the existing config, never its comment marker.
        let expected = legacy
            .map(|(launcher, listen)| render_extension(launcher, config, listen))
            .transpose()?;
        ensure!(
            expected.is_some_and(|text| format!("{:x}", Sha256::digest(text.as_bytes())) == *hash),
            "Won't overwrite the legacy OMP extension at {}. It belongs to another installation or couldn't be verified. Choose another --agent-dir or move the file aside",
            path.display()
        );
    }
    Ok(actual)
}
fn extension_module_directory(config: &Path) -> PathBuf {
    let mut root = config.as_os_str().to_owned();
    root.push(".extension-modules");
    let mut hash = Sha256::new();
    for (name, source) in EXTENSION_MODULES {
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(source);
    }
    PathBuf::from(root).join(format!("{:x}", hash.finalize()))
}

fn install_extension_modules(config: &Path) -> Result<PathBuf> {
    let directory = extension_module_directory(config);
    for path in [directory.parent().unwrap(), directory.as_path()] {
        match fs::symlink_metadata(path) {
            Ok(metadata) => ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "Extension module directory must be a real directory: {}",
                path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                DirBuilder::new().recursive(true).mode(0o700).create(path)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    for (name, source) in EXTENSION_MODULES {
        let path = directory.join(name);
        if !regular_file(&path)? {
            match stage_bytes(&path, source, 0o600)?.persist_noclobber(&path) {
                Ok(_) => {}
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.error).context("Install extension module"),
            }
        }
        ensure!(
            regular_file(&path)? && fs::read(&path)? == source,
            "Refusing to overwrite changed extension module: {}",
            path.display()
        );
    }
    Ok(directory)
}

fn render_extension(launcher: &Path, config: &Path, listen: SocketAddr) -> Result<String> {
    let identity_path = match config.canonicalize() {
        Ok(path) => path,
        // First installation renders before committing the normalized absolute path.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => config.to_path_buf(),
        Err(error) => return Err(error).context("Cannot resolve launcher configuration"),
    };
    let (_, service_prefix) = service_identity(&identity_path);
    // Split before substitution so source paths can never become template tokens.
    let modules = extension_module_directory(config);
    let (prefix, rest) = EXTENSION_TEMPLATE
        .split_once("__TRACKR_QUESTIONS_MODULE_JSON__")
        .context("Missing question module template token")?;
    let (before_todos, rest) = rest
        .split_once("__TRACKR_TODOS_MODULE_JSON__")
        .context("Missing todo module template token")?;
    let (before_screenshots, rest) = rest
        .split_once("__TRACKR_SCREENSHOTS_MODULE_JSON__")
        .context("Missing screenshots module template token")?;
    let (before_launcher, rest) = rest
        .split_once("__TRACKR_LAUNCHER_JSON__")
        .context("Missing launcher template token")?;
    let (before_config, rest) = rest
        .split_once("__TRACKR_OWNING_CONFIG_JSON__")
        .context("Missing config template token")?;
    let (before_api, rest) = rest
        .split_once("__TRACKR_API_URL_JSON__")
        .context("Missing API URL template token")?;
    let (before_dashboard, suffix) = rest
        .split_once("__TRACKR_DASHBOARD_UNIT_JSON__")
        .context("Missing dashboard unit template token")?;
    Ok(format!(
        "{prefix}{}{before_todos}{}{before_screenshots}{}{before_launcher}{}{before_config}{}{before_api}{}{before_dashboard}{}{suffix}",
        serde_json::to_string(&modules.join("questions.ts"))?,
        serde_json::to_string(&modules.join("todos.ts"))?,
        serde_json::to_string(&modules.join("screenshots.ts"))?,
        serde_json::to_string(launcher)?,
        serde_json::to_string(config)?,
        serde_json::to_string(&format!("http://{listen}"))?,
        serde_json::to_string(&format!("{service_prefix}-dashboard.service"))?
    ))
}

fn stage_bytes(destination: &Path, bytes: &[u8], mode: u32) -> Result<NamedTempFile> {
    let parent = destination
        .parent()
        .context("Destination must have a parent")?;
    fs::create_dir_all(parent).with_context(|| format!("Create {}", parent.display()))?;
    let mut staged = NamedTempFile::new_in(parent)?;
    staged.write_all(bytes)?;
    staged
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    staged.as_file().sync_all()?;
    Ok(staged)
}

fn commit(staged: NamedTempFile, destination: &Path) -> Result<()> {
    staged
        .persist(destination)
        .map_err(|error| error.error)
        .with_context(|| format!("Atomically install {}", destination.display()))?;
    File::open(
        destination
            .parent()
            .context("Destination must have a parent")?,
    )?
    .sync_all()
    .with_context(|| format!("Sync installation directory for {}", destination.display()))?;
    Ok(())
}

fn configure(
    options: &InstallOptions,
    bin_dir: &Path,
    existing: Option<LaunchConfig>,
) -> Result<(LaunchConfig, bool)> {
    let had_existing = existing.is_some();
    let mut config = if let Some(config) = existing {
        config
    } else {
        let workdir = match options.workdir.as_deref() {
            Some(path) => absolute(path)?,
            None => env::current_dir()?,
        };
        LaunchConfig {
            backend: bin_dir.join(BINARIES[0]),
            dashboard: bin_dir.join(BINARIES[1]),
            database: match &options.database {
                Some(path) => absolute(path)?,
                None => {
                    xdg_home("XDG_DATA_HOME", ".local/share")?.join("herdr-trackr/tasks.sqlite3")
                }
            },
            save_directory: workdir.join("saves"),
            workdir,
            listen: "127.0.0.1:8000".parse()?,
            herdr_session: None,
            title: "Trackr".into(),
            native_editor: None,
            source_coexistence: None,
            native_launch: None,
            completion_checks: None,
            mcp_approvals: None,
        }
    };
    if options.bin_dir.is_some() {
        config.backend = bin_dir.join(BINARIES[0]);
        config.dashboard = bin_dir.join(BINARIES[1]);
    }
    if let Some(path) = &options.database {
        config.database = absolute(path)?;
    }
    if had_existing && let Some(path) = &options.workdir {
        config.workdir = absolute(path)?;
    }
    if let Some(path) = &options.save_directory {
        ensure!(
            path.is_absolute(),
            "--save-directory must be an absolute directory"
        );
        config.save_directory = path.clone();
    }
    if let Some(listen) = options.listen {
        config.listen = listen;
    }
    if let Some(session) = &options.herdr_session {
        config.herdr_session = if session.is_empty() {
            None
        } else {
            Some(session.clone())
        };
    }
    if let Some(title) = &options.title {
        config.title.clone_from(title);
    }
    ensure!(
        config.listen.ip() == Ipv4Addr::LOCALHOST && config.listen.port() != 0,
        "--listen must use 127.0.0.1 and a nonzero port; the native dashboard supports IPv4 localhost"
    );
    ensure!(
        !config.title.trim().is_empty(),
        "The dashboard title must not be empty"
    );
    for (name, path) in [
        ("backend", &config.backend),
        ("dashboard", &config.dashboard),
        ("database", &config.database),
        ("workdir", &config.workdir),
        ("save_directory", &config.save_directory),
    ] {
        ensure!(
            path.is_absolute(),
            "Configuration {name} path must be absolute: {}",
            path.display()
        );
    }
    ensure!(
        config.workdir.is_dir(),
        "Working directory does not exist: {}",
        config.workdir.display()
    );
    let changed = !had_existing
        || options.bin_dir.is_some()
        || options.database.is_some()
        || options.workdir.is_some()
        || options.save_directory.is_some()
        || options.listen.is_some()
        || options.herdr_session.is_some()
        || options.title.is_some();
    Ok((config, changed))
}

fn existing_config(path: &Path, workdir: Option<&Path>) -> Result<(Option<LaunchConfig>, bool)> {
    if !regular_file(path)? {
        return Ok((None, false));
    }
    // Deserialize modern profiles directly: a Value round-trip discards duplicate
    // fields and cannot authenticate the inode from which the profile was read.
    let invalid = match LaunchConfig::load(path) {
        Ok(config) => return Ok((Some(config), false)),
        Err(error) => error,
    };
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
    let object = value
        .as_object_mut()
        .context("Launch configuration must be an object")?;
    if ["save_directory", "native_editor", "source_coexistence", "native_launch", "completion_checks"].iter().any(|key| object.contains_key(*key)) {
        return Err(invalid);
    }
    // Only the historical, pre-profile format inherits the effective project workdir.
    let project = match workdir {
        Some(directory) => absolute(directory)?,
        None => PathBuf::from(
            object.get("workdir").and_then(serde_json::Value::as_str)
                .context("Legacy launch configuration must name its workdir")?,
        ),
    };
    ensure!(project.is_absolute(), "Legacy workdir must be absolute");
    object.insert("save_directory".into(), serde_json::to_value(project.join("saves"))?);
    Ok((Some(serde_json::from_value(value)?), true))
}

/// Install the built sibling executables and a discoverable OMP extension.
pub fn run(options: InstallOptions) -> Result<()> {
    let executable = env::current_exe().context("Locate the running installer")?;
    let source_dir = executable
        .parent()
        .context("Installer has no parent directory")?;
    install_from(&options, source_dir)
}

fn install_from(options: &InstallOptions, source_dir: &Path) -> Result<()> {
    // Preflight every required source before creating any installation directories.
    for name in BINARIES {
        let source = source_dir.join(name);
        let metadata = fs::metadata(&source).with_context(|| format!(
            "Missing executable: {}. Build all binaries first with cargo build --release --bins", source.display()))?;
        ensure!(
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
            "{} must be an executable regular file",
            source.display()
        );
        File::open(&source)
            .with_context(|| format!("Cannot read the required executable {}", source.display()))?;
    }
    let config_path = absolute(&match &options.config {
        Some(path) => path.clone(),
        None => default_config_path()?,
    })?;
    let state_path = extension_state_path(&config_path);
    let state = read_extension_state(&state_path)?;
    let (existing, migrated) = existing_config(&config_path, options.workdir.as_deref())
        .with_context(|| {
            format!(
                "Cannot read launch configuration {}. The installer won't replace an invalid configuration",
                config_path.display()
            )
        })?;
    let bin_dir = absolute(&match &options.bin_dir {
        Some(path) => path.clone(),
        None => match &existing {
            Some(config) => {
                let parent = config
                    .backend
                    .parent()
                    .context("Configured backend has no parent directory")?;
                ensure!(
                    config.backend == parent.join(BINARIES[0])
                        && config.dashboard == parent.join(BINARIES[1]),
                    "The configured executable paths don't match a single installation directory. Specify --bin-dir to migrate them"
                );
                parent.to_path_buf()
            }
            None => home()?.join(".local/bin"),
        },
    })?;
    let agent_dir = absolute(&match &options.agent_dir {
        Some(path) => path.clone(),
        None => match env::var_os("PI_CODING_AGENT_DIR").filter(|value| !value.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => home()?.join(".omp/agent"),
        },
    })?;
    let extension_path = agent_dir.join("extensions/herdr-trackr.ts");
    let manifest_path = bin_dir.join(MANIFEST_NAME);
    let manifest = read_manifest(&manifest_path)?;
    let mut installed_hashes = BTreeMap::new();
    for name in BINARIES {
        if let Some(hash) = check_binary_destination(&bin_dir.join(name), name, manifest.as_ref())?
        {
            installed_hashes.insert(name.to_owned(), hash);
        }
    }
    let ownership_path = extension_path.with_file_name(EXTENSION_OWNERSHIP);
    let legacy = existing.as_ref().and_then(|config| {
        Some((config.backend.parent()?.join(BINARIES[2]), config.listen))
    });
    let (config, config_changed) = configure(options, &bin_dir, existing)?;
    let config_changed = config_changed || migrated;
    let mut destinations = BINARIES.map(|name| bin_dir.join(name)).to_vec();
    destinations.extend([
        config_path.clone(),
        state_path.clone(),
        extension_path.clone(),
        ownership_path.clone(),
        manifest_path.clone(),
    ]);
    for (index, path) in destinations.iter().enumerate() {
        ensure!(
            !destinations[..index].contains(path),
            "Installation paths overlap: {}",
            path.display()
        );
        ensure!(
            *path != config.database,
            "Installation path would overwrite the database: {}",
            path.display()
        );
    }
    let _slot_lock = lock_extension_directory(extension_path.parent().unwrap())?;
    let old_hash = check_extension(
        &extension_path,
        &ownership_path,
        &config_path,
        legacy.as_ref().map(|(launcher, listen)| (launcher.as_path(), *listen)),
    )?;
    let extension = render_extension(&bin_dir.join(BINARIES[2]), &config_path, config.listen)?;
    let config_bytes = if config_changed {
        Some(serde_json::to_vec_pretty(&config)?)
    } else {
        None
    };

    fs::create_dir_all(&bin_dir).with_context(|| format!("Create {}", bin_dir.display()))?;
    prepare_save_directory(&config.save_directory)?;
    let modules = install_extension_modules(&config_path)?;
    let mut staged_binaries = Vec::new();
    let mut hashes = BTreeMap::new();
    for name in BINARIES {
        let source = source_dir.join(name);
        // A partial rollout may select the already-installed sibling as its
        // source. Preserve its inode: replacing a live backend with identical
        // bytes would still detach /proc/<pid>/exe from its owned path.
        if let Some(verified) = installed_hashes.get(name) {
            let dst = fs::symlink_metadata(bin_dir.join(name))?;
            let src = fs::metadata(&source)?;
            if dst.is_file() && dst.dev() == src.dev() && dst.ino() == src.ino()
                && dst.mode() & 0o7777 == 0o755 && dst.nlink() == 1
                && dst.uid() == unsafe { libc::geteuid() }
            {
                hashes.insert(name.to_owned(), verified.clone());
                continue;
            }
        }
        let mut staged = NamedTempFile::new_in(&bin_dir)?;
        let mut input = File::open(&source)?;
        std::io::copy(&mut input, &mut staged)?;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
        staged.as_file().sync_all()?;
        hashes.insert(name.to_owned(), digest(staged.path())?);
        staged_binaries.push((staged, bin_dir.join(name)));
    }
    let staged_config = config_bytes
        .as_ref()
        .map(|bytes| stage_bytes(&config_path, bytes, 0o600))
        .transpose()?;
    let staged_extension = stage_bytes(&extension_path, extension.as_bytes(), 0o644)?;
    let new_hash = format!("{:x}", Sha256::digest(extension.as_bytes()));
    let mut ownership = ExtensionOwnership {
        config: Cow::Borrowed(&config_path),
        sha256: vec![new_hash],
    };
    let staged_ownership = if let Some(old_hash) = old_hash.filter(|hash| hash != &ownership.sha256[0]) {
        let final_record = stage_bytes(&ownership_path, &serde_json::to_vec_pretty(&ownership)?, 0o600)?;
        ownership.sha256.insert(0, old_hash);
        Some(final_record)
    } else {
        None
    };
    let staged_state = if state.is_none() {
        Some(stage_bytes(
            &state_path,
            &serde_json::to_vec_pretty(&ExtensionState { enabled: true })?,
            0o600,
        )?)
    } else {
        None
    };
    let new_manifest = Manifest {
        owner: OWNER.into(),
        binaries: hashes,
        pending_binaries: BTreeMap::new(),
    };
    let staged_manifest = stage_bytes(
        &manifest_path,
        &serde_json::to_vec_pretty(&new_manifest)?,
        0o600,
    )?;
    // Record both exact generations before replacing any executable. A failed
    // or interrupted prefix remains installer-owned, even on first install or
    // when a retry uses a different build. Never adopt unrecorded local bytes.
    let prepared_manifest = Manifest {
        owner: OWNER.into(),
        binaries: installed_hashes,
        pending_binaries: new_manifest.binaries.clone(),
    };
    // Pin the old/new extension bytes before any config or executable change;
    // even an interrupted relocation can be retried without trusting a marker.
    commit(
        stage_bytes(&ownership_path, &serde_json::to_vec_pretty(&ownership)?, 0o600)?,
        &ownership_path,
    )?;
    commit(
        stage_bytes(
            &manifest_path,
            &serde_json::to_vec_pretty(&prepared_manifest)?,
            0o600,
        )?,
        &manifest_path,
    )?;
    for (staged, destination) in staged_binaries {
        commit(staged, &destination)?;
    }
    commit(staged_manifest, &manifest_path)?;
    if let Some(staged) = staged_config {
        commit(staged, &config_path)?;
    }
    if let Some(staged) = staged_state {
        // A concurrent explicit selection wins over first-install defaults.
        match staged.persist_noclobber(&state_path) {
            Ok(_) => {}
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                read_extension_state(&state_path)?;
            }
            Err(error) => return Err(error.error).context("Install initial extension state"),
        }
    }
    commit(staged_extension, &extension_path)?;
    if let Some(final_record) = staged_ownership {
        commit(final_record, &ownership_path)?;
    }
    println!("Installed Trackr to {}", bin_dir.display());
    println!(
        "{} configuration: {}",
        if config_changed { "Saved" } else { "Preserved" },
        config_path.display()
    );
    println!("Project saves: {}", config.save_directory.display());
    println!(
        "Extension modules: {}. Files are immutable and named by content hash. Older versions stay available to running OMP sessions.",
        modules.display()
    );
    println!(
        "Extension setting: {} (kept on reinstall). Use herdr-trackr-launch --config {:?} extension enable|disable|status, then restart OMP to apply changes.",
        state_path.display(),
        config_path
    );
    println!(
        "KDE groups new backend and dashboard services under Applications using {APPLICATION_SLICE}. Processes still shows separate PIDs. Installation doesn't move or restart running services. To update their grouping, wait until it's safe to stop them, then recreate only the units owned by this installation. Restarting an old unit keeps it in its old slice."
    );
    if migrated {
        println!("Added save_directory to the existing launch configuration.");
    }
    println!(
        "Installed /trackr and synchronized Ask at {}. New and resumed OMP processes register their own sessions. Running sessions won't restart or load the changes automatically.",
        extension_path.display()
    );
    println!(
        "In Active mode, registered interactive sessions show Trackr questions directly. In AFK mode, Trackr blocks native prompts. When an eligible ordinary Prompt User to Complete Task or Ask User task is due to run, Trackr cleans up safely, deletes the task and cancels its questions without answering. Other steps that need a person wait. Switching to Active won't press Play or restore deleted tasks. Native interaction rules and the bottom widget require a new or resumed process with the included patched OMP core."
    );
    println!(
        "Question sync sends a heartbeat to http://{} every 10 seconds to renew a 45-second session lease. Closing the dashboard hides the presence indicator at the bottom. If the backend is unreachable, ordinary sessions and idle managed roots use native Ask and todos without a Trackr warning. Active or pending managed work still needs Trackr authorization. If a shared Ask was published or its status is unknown, OMP won't repeat it as a local question.",
        config.listen
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(root: &Path) -> Result<(PathBuf, InstallOptions)> {
        let source = root.join("source");
        fs::create_dir_all(&source)?;
        for name in BINARIES {
            fs::write(source.join(name), format!("fixture {name}"))?;
            fs::set_permissions(source.join(name), fs::Permissions::from_mode(0o755))?;
        }
        Ok((
            source,
            InstallOptions {
                bin_dir: Some(root.join("bin")),
                agent_dir: Some(root.join("agent")),
                config: Some(root.join("config/launch.json")),
                database: Some(root.join("tasks.sqlite3")),
                workdir: Some(root.to_owned()),
                ..Default::default()
            },
        ))
    }

    #[test]
    fn dashboard_update_keeps_the_selected_live_backend_inode() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (source, options) = fixture(root.path())?;
        install_from(&options, &source)?;
        let backend = options.bin_dir.as_ref().unwrap().join("herdr-trackr");
        let live = File::open(&backend)?;
        fs::remove_file(source.join("herdr-trackr"))?;
        std::os::unix::fs::symlink(&backend, source.join("herdr-trackr"))?;
        fs::write(source.join("herdr-trackr-tui"), "new dashboard")?;
        install_from(&options, &source)?;
        assert_eq!(live.metadata()?.ino(), fs::metadata(backend)?.ino());
        assert_eq!(fs::read(options.bin_dir.as_ref().unwrap().join("herdr-trackr-tui"))?, b"new dashboard");
        Ok(())
    }

    #[test]
    fn extension_slot_requires_exact_owner_and_bytes_even_across_relocation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (source, mut options) = fixture(root.path())?;
        install_from(&options, &source)?;
        let config = options.config.clone().unwrap();
        let path = options.agent_dir.as_ref().unwrap().join("extensions/herdr-trackr.ts");
        let receipt = path.with_file_name(EXTENSION_OWNERSHIP);
        let original = fs::read(&path)?;
        let mut edited = original.clone();
        edited.extend_from_slice(b"\n// operator change\n");
        fs::write(&path, &edited)?;
        assert!(install_from(&options, &source).is_err());
        assert_eq!(fs::read(&path)?, edited);
        // A marker alone cannot bless an unknown historical script.
        fs::remove_file(&receipt)?;
        assert!(install_from(&options, &source).is_err());
        assert!(!receipt.exists());
        fs::write(&path, &original)?;
        options.bin_dir = Some(root.path().join("new prefix"));
        options.config = Some(root.path().join("other.json"));
        assert!(install_from(&options, &source).is_err());
        assert!(!options.config.as_ref().unwrap().exists());
        assert!(!options.bin_dir.as_ref().unwrap().exists());
        options.config = Some(config.clone());
        // Exact old bytes can be adopted during an explicit prefix move.
        install_from(&options, &source)?;
        assert_ne!(fs::read(&path)?, original);
        let old_hash = format!("{:x}", Sha256::digest(original));
        let new_hash = digest(&path)?;
        let record = fs::read(&receipt)?;
        assert_eq!(serde_json::from_slice::<ExtensionOwnership>(&record)?.sha256, [new_hash.clone()]);
        fs::write(&receipt, serde_json::to_vec_pretty(&ExtensionOwnership {
            config: Cow::Borrowed(&config), sha256: vec![old_hash, new_hash],
        })?)?;
        // Retry after the new script was renamed but before finalization.
        install_from(&options, &source)?;
        assert_eq!(fs::read(&receipt)?, record);
        Ok(())
    }

    #[test]
    fn collisions_leave_existing_files_and_configuration_untouched() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (source, options) = fixture(root.path())?;
        let bin = options.bin_dir.as_ref().unwrap();
        fs::create_dir_all(bin)?;
        fs::write(bin.join(BINARIES[0]), "unrelated executable")?;
        assert!(install_from(&options, &source).is_err());
        assert_eq!(
            fs::read_to_string(bin.join(BINARIES[0]))?,
            "unrelated executable"
        );
        assert!(!options.config.as_ref().unwrap().exists());
        fs::remove_file(bin.join(BINARIES[0]))?;
        let extension = options
            .agent_dir
            .as_ref()
            .unwrap()
            .join("extensions/herdr-trackr.ts");
        fs::create_dir_all(extension.parent().unwrap())?;
        fs::write(&extension, "unrelated extension")?;
        assert!(install_from(&options, &source).is_err());
        assert_eq!(fs::read_to_string(extension)?, "unrelated extension");
        assert!(!bin.join(BINARIES[0]).exists());
        Ok(())
    }

    #[test]
    fn reinstall_preserves_config_and_updates_only_owned_binaries() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (source, mut options) = fixture(root.path())?;
        install_from(&options, &source)?;
        let path = options.config.as_ref().unwrap().clone();
        let state_path = extension_state_path(&path);
        assert!(read_extension_state(&state_path)?.unwrap().enabled);
        run_extension(Some(&path), ExtensionCommand::Disable)?;
        let saved_state = fs::read(&state_path)?;
        let mut config: LaunchConfig = serde_json::from_slice(&fs::read(&path)?)?;
        config.title = "My selected title".into();
        config.listen.set_port(19123);
        fs::write(&path, serde_json::to_vec_pretty(&config)?)?;
        let installed_backend = options.bin_dir.take().unwrap().join(BINARIES[0]);
        let saved_config = fs::read(&path)?;
        options.database = None;
        options.workdir = None;
        fs::write(source.join(BINARIES[0]), "updated backend")?;
        install_from(&options, &source)?;
        let retained: LaunchConfig = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(retained.title, config.title);
        assert_eq!(retained.listen, config.listen);
        assert_eq!(fs::read(&path)?, saved_config);
        assert_eq!(fs::read(&state_path)?, saved_state);
        assert!(!read_extension_state(&state_path)?.unwrap().enabled);
        assert_eq!(retained.save_directory, config.save_directory);
        assert_eq!(fs::read_to_string(&installed_backend)?, "updated backend");
        fs::write(&state_path, r#"{"enabled":"invalid"}"#)?;
        assert!(install_from(&options, &source).is_err());
        assert_eq!(fs::read_to_string(&state_path)?, r#"{"enabled":"invalid"}"#);
        assert_eq!(fs::read_to_string(&installed_backend)?, "updated backend");
        fs::write(&state_path, saved_state)?;
        fs::write(&installed_backend, "local replacement")?;
        assert!(install_from(&options, &source).is_err());
        assert_eq!(fs::read_to_string(installed_backend)?, "local replacement");
        Ok(())
    }
    #[test]
    fn extension_management_is_local_and_repairs_invalid_state_explicitly() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = root.path().join("missing-launch.json");
        let path = extension_state_path(&config);
        run_extension(Some(&config), ExtensionCommand::Status)?;
        assert!(
            !path.exists(),
            "status must not turn legacy selection into a write"
        );
        assert_eq!(native_observations_since(&path)?, Some(0));
        run_extension(Some(&config), ExtensionCommand::Disable)?;
        assert!(
            !config.exists(),
            "management must not create launch configuration"
        );
        assert!(!read_extension_state(&path)?.unwrap().enabled);
        assert_eq!(native_observations_since(&path)?, None);
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        for invalid in [
            r#"{"enabled":"false"}"#,
            r#"{"enabled":false,"other":true}"#,
            "{",
        ] {
            fs::write(&path, invalid)?;
            assert!(run_extension(Some(&config), ExtensionCommand::Status).is_err());
            assert_eq!(fs::read_to_string(&path)?, invalid);
        }
        run_extension(Some(&config), ExtensionCommand::Enable)?;
        assert!(read_extension_state(&path)?.unwrap().enabled);
        assert!(native_observations_since(&path)?.unwrap() > 0);
        fs::remove_file(&path)?;
        let unrelated = root.path().join("unrelated");
        fs::write(&unrelated, "preserve")?;
        std::os::unix::fs::symlink(&unrelated, &path)?;
        assert!(run_extension(Some(&config), ExtensionCommand::Disable).is_err());
        assert_eq!(fs::read_to_string(unrelated)?, "preserve");
        assert!(fs::symlink_metadata(path)?.file_type().is_symlink());
        Ok(())
    }

    #[test]
    fn generated_extension_honors_selection_and_preserves_native_input() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = root.path().join("launch.json");
        let modules = install_extension_modules(&config)?;
        let offline = std::net::TcpListener::bind(("127.0.0.1", 0))?.local_addr()?;
        fs::write(
            root.path().join("extension.ts"),
            render_extension(
                &root.path().join("launcher"),
                &config,
                offline,
            )?,
        )?;
        let harness = root.path().join("launch-contract.js");
        fs::write(&harness, include_str!("../tests/omp_launch_contract.js"))?;
        let entry = root.path().join("contract-extension.ts");
        fs::write(
            &entry,
            format!(
                "import run from './launch-contract.js';\nexport default function(pi) {{ pi.on('session_start', async (_, ctx) => {{ try {{ await run(pi, ctx, {}, {}); console.log('TRACKR_ROUTING_CONTRACT_PASSED'); process.exit(0); }} catch(error) {{ console.error(error); process.exit(1); }} }}); }}\n",
                serde_json::to_string(&config)?,
                serde_json::to_string(&modules.join("questions.ts"))?,
            ),
        )?;
        let mut command = std::process::Command::new("omp");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").context("OMP requires PATH")?)
            .env("PI_CODING_AGENT_DIR", root.path().join("agent"))
            .env("HOME", root.path())
            .env("OPENAI_API_KEY", "trackr-contract-unused-key")
            .current_dir(root.path())
            .args([
                "--no-session",
                "--no-extensions",
                "--no-title",
                "--no-skills",
                "--no-rules",
                "--no-lsp",
            ])
            .args(["--model", "openai/gpt-4o-mini"])
            .arg("--extension")
            .arg(&entry)
            .args([
                "--print",
                "The contract extension exits before model execution.",
            ]);
        let output = command
            .output()
            .context("The OMP extension loader is required for the extension contract")?;
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .contains("TRACKR_ROUTING_CONTRACT_PASSED"),
            "Generated extension contract failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // This second isolated process uses the generated connector, real
        // loopback transport and OMP's actual deny-wins wrapper (no API doubles).
        fs::write(
            &entry,
            r#"import trackr from "./extension.ts";
export default async function(pi) {
    await trackr(pi);
    pi.on("session_start", async (_, ctx) => {
        try {
            if (ctx.hasUI) throw new Error("Expected native print-mode context");
            if (!pi.getCommands().some(command => command.name === "trackr-questions"))
                throw new Error("Ordinary connector not registered");
            if (await ctx.ui.confirm("Offline probe", "Headless native default") !== false)
                throw new Error("Headless native confirmation was rewritten");
            await ctx.todos.snapshot();
            console.log("TRACKR_OFFLINE_NATIVE_PASSED");
            process.exit(0);
        } catch (error) { console.error(error); process.exit(1); }
    });
}"#,
        )?;
        let output = command.output()?;
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("TRACKR_OFFLINE_NATIVE_PASSED"),
            "Offline native OMP failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn interrupted_upgrade_accepts_only_recorded_generations_on_retry() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (source, options) = fixture(root.path())?;
        install_from(&options, &source)?;
        let bin = options.bin_dir.as_ref().unwrap();
        let manifest_path = bin.join(MANIFEST_NAME);
        let mut interrupted = read_manifest(&manifest_path)?.unwrap();
        for name in BINARIES {
            fs::write(source.join(name), format!("second build {name}"))?;
            interrupted
                .pending_binaries
                .insert(name.to_owned(), digest(&source.join(name))?);
        }
        // A crash after the first rename leaves a mix of committed/staged bytes.
        fs::write(&manifest_path, serde_json::to_vec_pretty(&interrupted)?)?;
        fs::copy(source.join(BINARIES[0]), bin.join(BINARIES[0]))?;
        fs::write(bin.join(BINARIES[1]), "unrecorded local modification")?;
        assert!(install_from(&options, &source).is_err());
        fs::write(bin.join(BINARIES[1]), format!("fixture {}", BINARIES[1]))?;
        // Recovery must not depend on retrying the identical source build.
        fs::write(source.join(BINARIES[2]), "third build launcher")?;
        install_from(&options, &source)?;
        for name in BINARIES {
            assert_eq!(fs::read(bin.join(name))?, fs::read(source.join(name))?);
        }
        // Completed recovery must revoke authority for superseded staged bytes.
        let superseded = format!("second build {}", BINARIES[2]);
        fs::write(bin.join(BINARIES[2]), &superseded)?;
        assert!(install_from(&options, &source).is_err());
        assert_eq!(fs::read_to_string(bin.join(BINARIES[2]))?, superseded);
        Ok(())
    }
    #[test]
    fn legacy_install_resolves_saves_from_the_effective_project_workdir() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (source, mut options) = fixture(root.path())?;
        install_from(&options, &source)?;
        let path = options.config.as_ref().unwrap();
        let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
        assert_eq!(
            legacy["save_directory"],
            serde_json::to_value(root.path().join("saves"))?
        );
        legacy.as_object_mut().unwrap().remove("save_directory");
        fs::write(path, serde_json::to_vec_pretty(&legacy)?)?;
        let project = root.path().join("relocated-project");
        fs::create_dir(&project)?;
        let expected = project.join("saves");
        options.bin_dir = None;
        options.database = None;
        options.workdir = Some(project);
        install_from(&options, &source)?;
        let migrated: LaunchConfig = serde_json::from_slice(&fs::read(path)?)?;
        assert_eq!(migrated.save_directory, expected);
        assert_eq!(migrated.save_directory, migrated.workdir.join("saves"));
        assert_eq!(fs::metadata(&expected)?.permissions().mode() & 0o777, 0o700);
        Ok(())
    }
}
