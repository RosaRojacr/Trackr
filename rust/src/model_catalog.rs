use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde_json::Value;
use tokio::{io::AsyncReadExt, process::Command, sync::watch, time::Instant};

use crate::process::CommandChild;

const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OUTPUT: usize = 4 * 1024 * 1024;
const MAX_DIAGNOSTIC: usize = 256 * 1024;
const USER_BIN_DIRS: [&str; 4] = [
    ".local/bin",
    ".bun/bin",
    ".local/share/bun/bin",
    ".local/share/npm/bin",
];

pub(crate) const PREFERRED_ASTRA: &str = "openai-codex/gpt-6-astra";

/// Preferred menu order, restricted to identities advertised by live discovery.
pub const PREFERRED_MODELS: [&str; 4] = [
    "openai-codex/gpt-6-luna",
    "openai-codex/gpt-6.1-sol",
    "openai-codex/gpt-6.1-terra",
    PREFERRED_ASTRA,
];

/// Upgrade only inherited new-task defaults, never persisted or explicit selections.
/// This is independent of discovery: an unavailable preference must remain visible.
pub fn preferred_default(selector: &str) -> &str {
    match selector {
        "openai-codex/gpt-5.6-luna" => PREFERRED_MODELS[0],
        "openai-codex/gpt-5.6-sol" | "openai-codex/gpt-6-sol" => PREFERRED_MODELS[1],
        "openai-codex/gpt-5.6-terra" | "openai-codex/gpt-6-terra" => PREFERRED_MODELS[2],
        _ => selector,
    }
}

/// Recognize a Codex model by advertised selector, not display name or price.
pub(crate) fn codex_family(selector: &str) -> Option<&str> {
    selector.strip_prefix("openai-codex/gpt-")
        .and_then(|model| model.rsplit_once('-'))
        .filter(|(version, _)| !version.is_empty() && !version.contains('/'))
        .map(|(_, family)| family)
}

/// Compact UI-only family names; exact selectors remain authoritative in storage and APIs.
pub fn model_display_name(selector: &str) -> &str {
    match codex_family(selector) {
        Some("astra") => "Astra",
        Some("sol") => "Sol",
        Some("luna") => "Luna",
        Some("terra") => "Terra",
        _ => selector,
    }
}

/// Derive a display label without changing the authored name or inventing an unknown model.
pub fn agent_display_label<'a>(name: &'a str, model: &str) -> std::borrow::Cow<'a, str> {
    if model.is_empty() {
        std::borrow::Cow::Borrowed(name)
    } else {
        std::borrow::Cow::Owned(format!("{name} ({})", model_display_name(model)))
    }
}

// The provider catalog deliberately remains Value at runtime: OMP metadata is
// preserved verbatim. These schema-only views specify the guaranteed fields
// established by parse(), and leave all provider-specific fields arbitrary.
#[cfg(feature = "openapi")]
#[derive(schemars::JsonSchema)]
pub struct ModelCatalog {
    pub models: Vec<CatalogModel>,
    #[serde(flatten)]
    pub metadata: std::collections::BTreeMap<String, Value>,
}

#[cfg(feature = "openapi")]
#[derive(schemars::JsonSchema)]
pub struct CatalogModel {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub selector: String,
    #[serde(flatten)]
    pub metadata: std::collections::BTreeMap<String, Value>,
}

/// Discover only the models OMP makes available to the current user's credentials.
/// Preserve HOME, provider/configuration environment, and project cwd; do not read,
/// copy, or replace OMP's authentication store or substitute an unfiltered cache.
/// TRACKR_OMP_BIN, when set, must name an absolute executable path.
pub async fn discover(cwd: Option<&Path>) -> Result<Value, String> {
    parse(&omp_command(&["models", "--json"], cwd, None).await?)
}

pub(crate) async fn discover_for(
    source: &crate::herdr::Herdr,
    cwd: Option<&Path>,
    cancellation: Option<watch::Receiver<bool>>,
) -> Result<Value, String> {
    if source.requires_source_witness() {
        source.binding_connection().await.map_err(|e| e.to_string())?;
    }
    let bytes = omp_command_for(&["models", "--json"], cwd, cancellation, Some(source)).await?;
    parse(&bytes)
}

/// Bounded OMP invocation shared by discovery and the background usage monitor.
/// Environment/profile resolution and credential-safe diagnostics must stay identical.
/// Cancellation is observed by the detached process owner, which always kills/reaps.
pub(crate) async fn omp_command(
    args: &[&str],
    cwd: Option<&Path>,
    cancellation: Option<watch::Receiver<bool>>,
) -> Result<Vec<u8>, String> {
    omp_command_for(args, cwd, cancellation, None).await
}

fn selected_omp(source: Option<&crate::herdr::Herdr>) -> Result<Option<std::ffi::OsString>, String> {
    let key = if source.is_some_and(|s| s.is_private_editor()) { "TRACKR_PRIVATE_OMP_BIN" } else { "TRACKR_OMP_BIN" };
    let value = env::var_os(key);
    if source.is_some_and(|s| s.requires_source_witness())
        && !value.as_ref().is_some_and(|p| Path::new(p).is_absolute() && is_executable(Path::new(p)))
    {
        return Err(format!("Selected source requires an executable absolute {key}."));
    }
    Ok(value)
}

/// Ordinary subprocesses get their project's socket/programs, never the backend's
/// source registry or operator socket. This is routing, not a shell sandbox.
pub(crate) fn scope_native_child(command: &mut Command, source: &crate::herdr::Herdr) -> Result<(), String> {
    command.env_remove(crate::native_launch::SOCKET).env_remove(crate::native_launch::MODEL);
    if !source.requires_source_witness() { return Ok(()); }
    let endpoint = source.configured_endpoint().ok_or("Missing native source endpoint.")?;
    let herdr = source.configured_program().ok_or("Missing native source program.")?;
    let omp = PathBuf::from(selected_omp(Some(source))?.ok_or("Missing native source OMP.")?);
    let path = command.as_std().get_envs().find(|(k, _)| *k == OsStr::new("PATH"))
        .and_then(|(_, v)| v.map(OsStr::to_owned)).or_else(|| env::var_os("PATH")).unwrap_or_default();
    let dirs = [omp.parent().ok_or("Invalid OMP path.")?, herdr.parent().ok_or("Invalid Herdr path.")?];
    let path = env::join_paths(dirs.iter().map(|p| p.to_path_buf()).chain(env::split_paths(&path)
        .filter(|p| !dirs.contains(&p.as_path())))).map_err(|_| "Invalid native source PATH.")?;
    command.env("PATH", path).env("HERDR_ENV", "1").env("HERDR_SOCKET_PATH", endpoint)
        .env("HERDR_BIN", herdr).env("TRACKR_OMP_BIN", omp)
        .env_remove("HERDR_SESSION").env_remove("HERDR_SESSION_NAME")
        .env_remove(crate::native_sources::ENV).env_remove("TRACKR_PRIVATE_OMP_BIN")
        .env_remove("TRACKR_CONTEXT_OPERATOR_UID").env_remove("TRACKR_CONTEXT_OPERATOR_SOCKET")
        .env_remove(crate::context_client::TRUSTED_LOCAL_SOCKET);
    Ok(())
}

async fn omp_command_for(
    args: &[&str],
    cwd: Option<&Path>,
    cancellation: Option<watch::Receiver<bool>>,
    source: Option<&crate::herdr::Herdr>,
) -> Result<Vec<u8>, String> {
    let (command, program, cwd) = prepare_omp(args, cwd, source)?;
    // The detached process owner kills/reaps even if the client drops its future.
    tokio::spawn(async move { run(command, &program, &cwd, cancellation, TIMEOUT).await })
        .await
        .map_err(|_| "Oh My Pi command stopped unexpectedly.".to_owned())?
}

pub(crate) fn prepare_omp(
    args: &[&str],
    cwd: Option<&Path>,
    source: Option<&crate::herdr::Herdr>,
) -> Result<(Command, PathBuf, PathBuf), String> {
    let cwd = cwd
        .map(Path::to_path_buf)
        .map_or_else(env::current_dir, Ok)
        .and_then(fs::canonicalize)
        .map_err(|_| {
            "Oh My Pi cannot access its working directory. Select an existing workspace directory."
                .to_owned()
        })?;
    if !cwd.is_dir() {
        return Err("Oh My Pi requires a workspace directory, not a file.".into());
    }
    let home = env::home_dir();
    let inherited_path = env::var_os("PATH").unwrap_or_default();
    let explicit = selected_omp(source)?;
    let program = resolve_executable(
        &cwd,
        &inherited_path,
        home.as_deref(),
        explicit.as_deref(),
    )?;
    let mut paths = env::split_paths(&inherited_path).collect::<Vec<_>>();
    // GUI/systemd launchers commonly omit user-local bins. Keep existing PATH
    // precedence, adding the same install directories for command-backed auth
    // and executable launchers (for example, an env-based Bun shebang).
    if let Some(parent) = program.parent() {
        if !paths.iter().any(|path| path == parent) {
            paths.push(parent.to_path_buf());
        }
    }
    if let Some(home) = &home {
        for directory in USER_BIN_DIRS {
            let directory = home.join(directory);
            if !paths.contains(&directory) {
                paths.push(directory);
            }
        }
    }
    let path = env::join_paths(paths).map_err(|_| {
        "Oh My Pi could not construct PATH. Check PATH and TRACKR_OMP_BIN.".to_owned()
    })?;
    let mut command = Command::new(&program);
    command
        .args(args)
        .current_dir(&cwd)
        .env("PWD", &cwd)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(source) = source {
        scope_native_child(&mut command, source)?;
    } else {
        command.env_remove(crate::native_launch::SOCKET).env_remove(crate::native_launch::MODEL)
            .env_remove(crate::native_sources::ENV).env_remove("TRACKR_PRIVATE_OMP_BIN")
            .env_remove(crate::context_client::TRUSTED_LOCAL_SOCKET);
    }
    if env::var_os("HOME").is_none() {
        if let Some(home) = home {
            command.env("HOME", home);
        }
    }
    Ok((command, program, cwd))
}

fn resolve_executable(
    cwd: &Path,
    path: &OsStr,
    home: Option<&Path>,
    explicit: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(explicit) = explicit {
        let explicit = Path::new(explicit);
        if !explicit.is_absolute() || !is_executable(explicit) {
            return Err(
                "TRACKR_OMP_BIN must point to an existing, executable absolute Oh My Pi path."
                    .into(),
            );
        }
        return Ok(explicit.to_path_buf());
    }
    for directory in env::split_paths(path) {
        let candidate = cwd.join(directory).join("omp");
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    if let Some(home) = home {
        for directory in USER_BIN_DIRS {
            let candidate = home.join(directory).join("omp");
            if is_executable(&candidate) {
                return Ok(candidate);
            }
        }
    }
    Err("Oh My Pi executable was not found in PATH or the current user's local installation directories. Set TRACKR_OMP_BIN to its absolute path; keep HOME and OMP configuration set for the user with credentials.".into())
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

pub(crate) async fn run(
    mut command: Command,
    program: &Path,
    cwd: &Path,
    cancellation: Option<watch::Receiver<bool>>,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    if cancellation
        .as_ref()
        .is_some_and(|receiver| *receiver.borrow() || receiver.has_changed().is_err())
    {
        return Err("Oh My Pi command was cancelled.".into());
    }
    let cancelled = async move {
        let Some(mut receiver) = cancellation else {
            return std::future::pending::<()>().await;
        };
        loop {
            if *receiver.borrow_and_update() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    };
    tokio::pin!(cancelled);
    let mut child = CommandChild::spawn(&mut command).map_err(|error| {
        let detail = match error.kind() {
            std::io::ErrorKind::NotFound => "the executable or its script interpreter was not found; check TRACKR_OMP_BIN and PATH",
            std::io::ErrorKind::PermissionDenied => "execution was denied; check file permissions and mount options",
            _ => "the process could not start; check the executable and working directory",
        };
        format!("Could not start Oh My Pi: {detail}.")
    })?;
    let stdout = child.take_stdout().expect("piped OMP stdout");
    let stderr = child.take_stderr().expect("piped OMP stderr");
    let mut output = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stdout
            .take(MAX_OUTPUT as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        Ok::<_, std::io::Error>(bytes)
    });
    let mut diagnostic = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stderr
            .take(MAX_DIAGNOSTIC as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        Ok::<_, std::io::Error>(bytes)
    });
    let deadline = Instant::now() + timeout;
    let completed = loop {
        match child.exited() {
            Ok(true) => break Ok(()),
            Err(_) => break Err("Could not wait for Oh My Pi.".to_owned()),
            Ok(false) => {}
        }
        if Instant::now() >= deadline {
            break Err(format!("Oh My Pi command timed out after {} seconds. Check provider connectivity, command-backed credentials, and project extensions.", timeout.as_secs()));
        }
        tokio::select! {
            _ = &mut cancelled => break Err("Oh My Pi command was cancelled.".to_owned()),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    };
    let cleanup = child.finish().await;
    if cleanup.is_err() {
        output.abort();
        diagnostic.abort();
        return Err("Could not clean up the Oh My Pi command process.".into());
    }
    let streams = tokio::time::timeout(Duration::from_secs(1), async {
        let stdout = (&mut output).await.ok()?.ok()?;
        let stderr = (&mut diagnostic).await.ok()?.ok()?;
        Some((stdout, stderr))
    })
    .await;
    output.abort();
    diagnostic.abort();
    completed?;
    let status = cleanup.map_err(|_| "Could not clean up the Oh My Pi command process.")?;
    let (stdout, stderr) = streams
        .ok()
        .flatten()
        .ok_or("Could not read Oh My Pi command output.")?;
    if stdout.len() > MAX_OUTPUT || stderr.len() > MAX_DIAGNOSTIC {
        return Err("Oh My Pi command output exceeded its size limit. Check project extensions and provider configuration.".into());
    }
    let problem = diagnostic_problem(&stderr);
    if !status.success() || problem.is_some() {
        let detail = problem.unwrap_or("Oh My Pi rejected the command. Run it in the same workspace to inspect the local diagnostic; raw output is not displayed because it may contain credentials.");
        return Err(format!(
            "{detail} Executable: {}; working directory: {}.",
            program.display(),
            cwd.display()
        ));
    }
    Ok(stdout)
}

// Never echo stderr: providers/extensions may include tokens or command output.
// Classify known failures into fixed, actionable messages instead.
fn diagnostic_problem(stderr: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if text.contains("models.yml validation failed") || text.contains("invalid config") {
        Some(
            "Oh My Pi rejected its model configuration. Correct models.yml/configuration in the selected user profile or workspace; custom providers may be disabled.",
        )
    } else if text.contains("failed to load extension") {
        Some(
            "Oh My Pi could not load a configured extension. Repair the extension in the selected workspace/profile so its model providers can be discovered.",
        )
    } else if [
        "unauthorized",
        "invalid api key",
        "invalid_api_key",
        "authentication failed",
        "invalid credentials",
        "missing credentials",
        "no credentials",
        "oauth refresh failed",
        "failed to refresh token",
        "login required",
    ]
    .iter()
    .any(|needle| text.contains(needle))
    {
        Some(
            "Oh My Pi reported a credential/authentication problem. Check the existing user profile and sign in with Oh My Pi as that user; do not replace the auth store.",
        )
    } else if [
        "econnrefused",
        "enotfound",
        "fetch failed",
        "network error",
        "timed out",
        "certificate verify failed",
        "certificate has expired",
    ]
    .iter()
    .any(|needle| text.contains(needle))
    {
        Some(
            "Oh My Pi could not contact a model provider. Check provider connectivity, proxy and certificate settings in this process environment.",
        )
    } else if text.contains("permission denied") || text.contains("eacces") {
        Some(
            "Oh My Pi could not access its configuration or credentials. Check the current user's HOME/profile and file permissions.",
        )
    } else {
        None
    }
}

fn parse(bytes: &[u8]) -> Result<Value, String> {
    let mut catalog: Value = serde_json::from_slice(bytes)
        .map_err(|_| "Oh My Pi returned invalid model JSON. Check the installed OMP version and project extension output.".to_owned())?;
    let models = catalog
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .ok_or("Oh My Pi returned a model catalog without a models array.")?;
    let mut seen = HashSet::with_capacity(models.len());
    for model in models.iter_mut() {
        let provider = model["provider"]
            .as_str()
            .ok_or("Model catalog entry is missing its provider.")?;
        let id = model["id"]
            .as_str()
            .ok_or("Model catalog entry is missing its model ID.")?;
        if provider.is_empty()
            || id.is_empty()
            || provider.contains('/')
            || provider
                .chars()
                .chain(id.chars())
                .any(|character| character.is_whitespace() || character.is_control())
            || model["name"]
                .as_str()
                .is_none_or(|name| name.trim().is_empty())
        {
            return Err("Oh My Pi returned an invalid model identity or display name.".into());
        }
        model["selector"] = Value::String(format!("{provider}/{id}"));
    }
    models.retain(|model| seen.insert(model["selector"].as_str().unwrap().to_owned()));
    if models.is_empty() {
        return Err("Oh My Pi returned no credential-available models for this user/workspace. Check that the application uses the same profile and provider environment as your authenticated OMP session.".into());
    }
    // Move advertised preferences to the front without allocating or changing
    // the relative order of legacy/other entries. Consumers retain this order.
    let mut next = 0;
    for selector in PREFERRED_MODELS {
        if let Some(offset) = models[next..]
            .iter()
            .position(|model| model["selector"].as_str() == Some(selector))
        {
            models[next..=next + offset].rotate_right(1);
            next += 1;
        }
    }
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn restricted_launcher_path_resolves_the_user_install_without_changing_auth() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        let executable = bin.join("omp");
        fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let resolved = resolve_executable(
            root.path(),
            OsStr::new("/nonexistent-trackr-bin"),
            Some(root.path()),
            None,
        )
        .unwrap();
        assert_eq!(resolved, executable);
        assert!(
            resolve_executable(
                root.path(),
                OsStr::new("/nonexistent-trackr-bin"),
                Some(root.path()),
                Some(OsStr::new("/nonexistent-trackr-omp"))
            )
            .is_err()
        );
    }

    #[test]
    fn catalog_preserves_provider_identity_and_nested_cost_metadata() {
        let cost = json!({"input":0.2,"output":1.2,"cacheRead":0.02,"cacheWrite":0.25,"longContext":{"input":0.4,"inputThreshold":272000}});
        let catalog = json!({"models":[
            {"provider":"one","id":"family/model","name":"First","selector":"wrong/model","cost":cost},
            {"provider":"one","id":"family/model","name":"Duplicate"},
            {"provider":"two","id":"family/model","name":"Second","cost":{"input":2}}
        ]});
        let parsed = parse(&serde_json::to_vec(&catalog).unwrap()).unwrap();
        assert_eq!(parsed["models"][0]["selector"], "one/family/model");
        assert_eq!(parsed["models"][1]["selector"], "two/family/model");
        assert_eq!(parsed["models"][0]["cost"], cost);
        assert_eq!(parsed["models"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn codex_catalog_prefers_current_families_without_removing_legacy_models() {
        let ids = [
            "gpt-5.6-luna",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-6-astra",
            "gpt-6.1-terra",
            "gpt-6-sol",
            "gpt-6.1-sol",
            "gpt-6-luna",
            "gpt-6-terra",
        ];
        let source = json!({"models": ids.iter().map(|id| {
            json!({"provider": "openai-codex", "id": id, "name": id})
        }).collect::<Vec<_>>()});
        let parsed = parse(&serde_json::to_vec(&source).unwrap()).unwrap();
        let models = parsed["models"].as_array().unwrap();
        assert_eq!(models.len(), ids.len());
        let expected = [
            "gpt-6-luna",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6-astra",
            "gpt-5.6-luna",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-6-sol",
            "gpt-6-terra",
        ];
        for (entry, id) in models.iter().zip(expected) {
            assert_eq!(entry["name"], id);
            assert_eq!(entry["selector"], format!("openai-codex/{id}"));
        }
        let legacy_only = json!({"models":[
            {"provider":"openai-codex","id":"gpt-5.6-luna","name":"Legacy Luna"}
        ]});
        let parsed = parse(&serde_json::to_vec(&legacy_only).unwrap()).unwrap();
        assert_eq!(parsed["models"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["models"][0]["selector"], "openai-codex/gpt-5.6-luna");
    }

    #[test]
    fn broken_or_empty_discovery_is_not_an_available_model_catalog() {
        for bytes in [
            br#"{"models":[]}"#.as_slice(),
            br#"{"models":[{"provider":"bad/provider","id":"model","name":"Model"}]}"#,
            br#"{"models":[{"provider":"one","id":"model\n","name":"Model"}]}"#,
            br#"{"models":[{"provider":"one","id":"model"}]}"#,
            br#"{"error":"not authenticated"}"#,
            b"not JSON",
        ] {
            assert!(parse(bytes).is_err());
        }
    }

    #[test]
    fn authentication_diagnostics_do_not_expose_provider_output() {
        let problem =
            diagnostic_problem(b"OAuth authentication failed: refresh_token=private-secret")
                .unwrap();
        assert!(problem.contains("credential/authentication"));
        assert!(!problem.contains("private-secret"));
        assert!(
            diagnostic_problem(b"Warning: models.yml validation failed: apiKey=private-secret")
                .is_some()
        );
    }
}
