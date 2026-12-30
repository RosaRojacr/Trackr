use std::{
    collections::VecDeque,
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::{
    queue::{Cancellation, ExecutionResult},
    routing::{self, Configuration, Kind},
    execution_support::{ExecutionError, MAX_JSON_BYTES, execute_command},
};

type Result<T, E = ExecutionError> = std::result::Result<T, E>;
const MAX_SOURCE: usize = MAX_JSON_BYTES;
const MAX_ENTRIES: usize = 512;
const MAX_VISITED: usize = 10_000;
static FILE_OPERATIONS: Semaphore = Semaphore::const_new(4);

fn invalid(message: impl Into<String>) -> ExecutionError {
    ExecutionError::Validation(message.into())
}
fn repair(message: impl Into<String>) -> ExecutionError {
    invalid(format!(
        "{}; correct the source file or destination return mappings and save again",
        message.into()
    ))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct FileRef {
    pub path: String,
    #[serde(default)]
    pub sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum RepairRef {
    Connection {
        id: uuid::Uuid,
        revision: u64,
        sha256: String,
    },
    Generation {
        id: uuid::Uuid,
        sha256: String,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ReturnMapping {
    pub value: Value,
    pub choice: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CodeConfiguration {
    pub language: String,
    pub entrypoint: String,
    #[serde(default)]
    pub directory: Option<String>,
    pub file: Option<FileRef>,
    #[serde(default)]
    pub repair_from: Option<RepairRef>,
    pub returns: Vec<Value>,
    pub mappings: Vec<ReturnMapping>,
}

// Numbers are one JSON type, but booleans and numeric 0/1 must never coerce.
// Preserve exact integer equality rather than rounding large integers through f64.
pub fn same_scalar(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => {
            if a == b {
                return true;
            }
            if a.is_f64() || b.is_f64() {
                let Some(x) = a.as_f64() else {
                    return false;
                };
                let Some(y) = b.as_f64() else {
                    return false;
                };
                return x == y
                    && (a.is_f64() || exact_float_integer(a, x))
                    && (b.is_f64() || exact_float_integer(b, y));
            }
            false
        }
        _ => a == b,
    }
}
fn exact_float_integer(n: &serde_json::Number, f: f64) -> bool {
    if let Some(v) = n.as_i64() {
        return f >= i64::MIN as f64 && f < -(i64::MIN as f64) && f as i64 == v;
    }
    n.as_u64()
        .is_some_and(|v| f >= 0.0 && f < u64::MAX as f64 && f as u64 == v)
}
fn validate_returns(values: &[Value]) -> Result<()> {
    if values.is_empty() || values.len() > 65 {
        return Err(repair(
            "Declare 1–65 distinct return values using booleans, finite numbers or strings",
        ));
    }
    for (i, value) in values.iter().enumerate() {
        if !matches!(value, Value::Bool(_) | Value::Number(_) | Value::String(_))
            || value.as_f64().is_some_and(|n| !n.is_finite())
            || value.as_str().is_some_and(|s| s.len() > 4096)
        {
            return Err(repair(
                "returns must be finite JSON scalars; strings are limited to 4096 bytes",
            ));
        }
        if values[..i].iter().any(|other| same_scalar(other, value)) {
            return Err(repair("duplicate declared return value"));
        }
    }
    Ok(())
}
impl CodeConfiguration {
    pub fn validate(&self, configuration: &Configuration) -> Result<()> {
        let profile = profile(&self.language)?;
        if !profile.entrypoints().contains(&self.entrypoint.as_str()) {
            return Err(invalid(format!(
                "{} supports entrypoints {:?}",
                self.language,
                profile.entrypoints()
            )));
        }
        if let Some(directory) = &self.directory {
            if directory.trim().is_empty() || directory.len() > 4096 || directory.contains('\0') {
                return Err(invalid(
                    "code directory must be nonempty, NUL-free and at most 4096 bytes",
                ));
            }
        }
        validate_returns(&self.returns)?;
        if self.language == "rust"
            && self.entrypoint == "choose"
            && self.returns.iter().any(Value::is_string)
        {
            return Err(repair(
                "Rust choose(&str) supports only boolean or numeric returns; use program mode for JSON strings",
            ));
        }
        if let Some(reference) = &self.repair_from {
            if configuration.kind != Kind::PreCoded {
                return Err(invalid("repair_from is only for pre_coded generation"));
            }
            let digest = match reference {
                RepairRef::Connection {
                    revision, sha256, ..
                } => {
                    if !(1..=1024).contains(revision) {
                        return Err(invalid(
                            "repair_from requires an exact retained connection revision in 1..1024",
                        ));
                    }
                    sha256
                }
                RepairRef::Generation { sha256, .. } => sha256,
            };
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            {
                return Err(invalid(
                    "repair_from requires the reviewed lowercase source SHA256",
                ));
            }
        }
        if let Some(file) = &self.file {
            if file.path.is_empty()
                || file.path.len() > 4096
                || file.path.contains('\0')
                || (!file.sha256.is_empty()
                    && (file.sha256.len() != 64
                        || !file
                            .sha256
                            .bytes()
                            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))))
            {
                return Err(invalid(
                    "file requires a path and an empty or lowercase SHA256 digest",
                ));
            }
        } else if configuration.kind == Kind::LinkedCode {
            return Err(repair("linked_code requires an existing code file path"));
        }
        if self.mappings.len() != self.returns.len() {
            return Err(repair("every declared return requires exactly one mapping"));
        }
        for value in &self.returns {
            if self
                .mappings
                .iter()
                .filter(|m| same_scalar(value, &m.value))
                .count()
                != 1
            {
                return Err(repair(format!(
                    "return {value} requires exactly one mapping"
                )));
            }
        }
        if self.mappings.iter().any(|m| {
            !configuration.allows(&m.choice)
                || !self.returns.iter().any(|v| same_scalar(v, &m.value))
        }) {
            return Err(repair(
                "mapping contains an unknown return or stale destination",
            ));
        }
        if configuration.options.iter().any(|choice| {
            !self
                .mappings
                .iter()
                .any(|m| m.choice == choice.id.to_string())
        }) {
            return Err(repair(
                "every named destination must have a distinct mapped return",
            ));
        }
        Ok(())
    }
    pub fn choice(&self, output: &str) -> Result<String> {
        let value: Value = serde_json::from_str(output).map_err(|_| {
            invalid("code must emit exactly one JSON scalar, without prose or extra output")
        })?;
        self.mappings
            .iter()
            .find(|m| same_scalar(&m.value, &value))
            .map(|m| m.choice.clone())
            .ok_or_else(|| invalid(format!("unmapped code result {value}")))
    }
}

#[derive(Clone, Copy)]
struct Profile {
    language: &'static str,
    executable: &'static str,
    extension: &'static str,
    choose: bool,
}
impl Profile {
    fn entrypoints(self) -> &'static [&'static str] {
        if self.choose {
            &["choose", "program"]
        } else {
            &["program"]
        }
    }
}
const PROFILES: &[Profile] = &[
    Profile {
        language: "python",
        executable: "python3",
        extension: "py",
        choose: true,
    },
    Profile {
        language: "javascript",
        executable: "node",
        extension: "mjs",
        choose: true,
    },
    Profile {
        language: "typescript",
        executable: "bun",
        extension: "ts",
        choose: true,
    },
    Profile {
        language: "rust",
        executable: "rustc",
        extension: "rs",
        choose: true,
    },
    Profile {
        language: "c",
        executable: "cc",
        extension: "c",
        choose: false,
    },
    Profile {
        language: "cpp",
        executable: "c++",
        extension: "cpp",
        choose: false,
    },
    Profile {
        language: "go",
        executable: "go",
        extension: "go",
        choose: false,
    },
    Profile {
        language: "ruby",
        executable: "ruby",
        extension: "rb",
        choose: false,
    },
    Profile {
        language: "php",
        executable: "php",
        extension: "php",
        choose: false,
    },
    Profile {
        language: "perl",
        executable: "perl",
        extension: "pl",
        choose: false,
    },
    Profile {
        language: "shell",
        executable: "sh",
        extension: "sh",
        choose: false,
    },
    Profile {
        language: "lua",
        executable: "lua",
        extension: "lua",
        choose: false,
    },
    Profile {
        language: "r",
        executable: "Rscript",
        extension: "R",
        choose: false,
    },
];
fn profile(language: &str) -> Result<Profile> {
    PROFILES
        .iter()
        .find(|p| p.language == language)
        .copied()
        .ok_or_else(|| invalid(format!("unsupported connection language {language}")))
}
fn language(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "py" => Some("python"),
        "js" | "mjs" | "cjs" => Some("javascript"),
        "ts" | "mts" | "cts" => Some("typescript"),
        "rs" => Some("rust"),
        "c" => Some("c"),
        "cpp" | "cc" | "cxx" => Some("cpp"),
        "go" => Some("go"),
        "rb" => Some("ruby"),
        "php" => Some("php"),
        "pl" => Some("perl"),
        "sh" => Some("shell"),
        "lua" => Some("lua"),
        "r" => Some("r"),
        _ => None,
    }
}
fn executable(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|p| p.join(name))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}
fn source(path: &str) -> Result<(PathBuf, String, &'static str)> {
    if path.is_empty() || path.len() > 4096 || path.contains('\0') {
        return Err(invalid(
            "file path must be nonempty, NUL-free and at most 4096 bytes",
        ));
    }
    let path =
        fs::canonicalize(path).map_err(|e| invalid(format!("cannot resolve code file: {e}")))?;
    let language =
        language(&path).ok_or_else(|| invalid("select a supported source file extension"))?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| invalid(format!("cannot open code file: {e}")))?;
    let metadata = file
        .metadata()
        .map_err(|e| invalid(format!("cannot inspect code file: {e}")))?;
    if !metadata.is_file() || metadata.len() > MAX_SOURCE as u64 {
        return Err(invalid(
            "code must be a regular file of at most 65536 bytes",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_SOURCE as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| invalid(format!("cannot read code file: {e}")))?;
    if bytes.len() > MAX_SOURCE {
        return Err(invalid("code file exceeds 65536 bytes"));
    }
    let text = String::from_utf8(bytes).map_err(|_| invalid("code file must be UTF-8"))?;
    if text.trim().is_empty() || text.contains('\0') {
        return Err(invalid("code file must be nonempty and NUL-free"));
    }
    Ok((path, text, language))
}
pub fn reviewed_source(file: &FileRef) -> Result<String> {
    let (path, code, _) = source(&file.path)?;
    if path.to_str() != Some(file.path.as_str()) || routing::code_digest(&code) != file.sha256 {
        return Err(repair(
            "linked source changed since review; no unreviewed code will execute",
        ));
    }
    Ok(code)
}

fn inferred_entrypoint(code: &str, profile: Profile) -> &'static str {
    if profile.choose
        && code.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("def choose(")
                || line.starts_with("export function choose(")
                || line.starts_with("export async function choose(")
                || line.starts_with("fn choose(")
                || line.starts_with("pub fn choose(")
                || line.starts_with("export const choose")
        })
    {
        "choose"
    } else {
        "program"
    }
}

/// Bind the bytes approved by Save without compiling or executing the source.
pub fn bind_source(contract: &mut CodeConfiguration) -> Result<String> {
    let file = contract
        .file
        .as_ref()
        .ok_or_else(|| invalid("linked code file is missing"))?;
    let (path, code, language) = source(&file.path)?;
    if language != contract.language {
        return Err(invalid(
            "linked file extension differs from the selected language",
        ));
    }
    let digest = routing::code_digest(&code);
    if !file.sha256.is_empty() && file.sha256 != digest {
        return Err(invalid(
            "linked source changed since approval; reload the file before saving",
        ));
    }
    contract.entrypoint = inferred_entrypoint(&code, profile(language)?).into();
    contract.file = Some(FileRef {
        path: path
            .to_str()
            .ok_or_else(|| invalid("file path is not UTF-8"))?
            .into(),
        sha256: digest,
    });
    Ok(code)
}

/// An exclusively created revision directory is removed if its DB transaction fails.
pub struct StoredSource {
    directory: PathBuf,
    file: PathBuf,
    owns_file: bool,
    committed: bool,
}
impl StoredSource {
    pub fn commit(mut self) {
        self.committed = true;
    }
}
impl Drop for StoredSource {
    fn drop(&mut self) {
        if !self.committed {
            if self.owns_file {
                let _ = fs::remove_file(&self.file);
            }
            let _ = fs::remove_dir(&self.directory);
        }
    }
}
pub fn store_source(
    contract: &mut CodeConfiguration,
    revision: u64,
    code: &str,
) -> Result<StoredSource> {
    let root = contract
        .directory
        .as_ref()
        .ok_or_else(|| invalid("generated code directory is missing"))?;
    let profile = profile(&contract.language)?;
    fs::create_dir_all(root)
        .map_err(|error| invalid(format!("cannot create code directory: {error}")))?;
    let root = fs::canonicalize(root)
        .map_err(|error| invalid(format!("cannot resolve code directory: {error}")))?;
    let directory = root.join(format!("revision-{revision}"));
    fs::create_dir(&directory).map_err(|error| invalid(format!(
        "cannot create new code revision directory {} (existing files are never overwritten): {error}",
        directory.display()
    )))?;
    let file = directory.join(format!("connection.{}", profile.extension));
    let mut stored = StoredSource {
        directory,
        file,
        owns_file: false,
        committed: false,
    };
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&stored.file)
        .map_err(|error| invalid(format!("cannot create generated source: {error}")))?;
    stored.owns_file = true;
    output
        .write_all(code.as_bytes())
        .and_then(|_| output.sync_all())
        .map_err(|error| invalid(format!("cannot write generated source: {error}")))?;
    contract.directory = Some(root.to_string_lossy().into_owned());
    contract.file = Some(FileRef {
        path: stored.file.to_string_lossy().into_owned(),
        sha256: routing::code_digest(code),
    });
    Ok(stored)
}

pub fn validate_source_returns(contract: &CodeConfiguration, code: &str) -> Result<()> {
    let (returns, _) = discover_returns(
        code,
        &contract.language,
        &contract.entrypoint,
        &mut Vec::new(),
    )?;
    if !returns.is_empty()
        && (returns.len() != contract.returns.len()
            || returns.iter().any(|value| {
                !contract
                    .returns
                    .iter()
                    .any(|other| same_scalar(value, other))
            }))
    {
        return Err(repair(
            "source return declaration/signature disagrees with the configured finite returns",
        ));
    }
    Ok(())
}
pub fn validate_file_contract(contract: &CodeConfiguration, code: &str) -> Result<()> {
    let file = contract
        .file
        .as_ref()
        .ok_or_else(|| repair("linked file is missing"))?;
    if language(Path::new(&file.path)) != Some(contract.language.as_str()) {
        return Err(repair(
            "linked file extension differs from the selected language",
        ));
    }
    if code.trim().is_empty() || code.len() > MAX_SOURCE || code.contains('\0') {
        return Err(invalid(
            "linked source must be nonempty, NUL-free and at most 65536 bytes",
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct BrowseInput {
    pub directory: Option<String>,
    pub query: String,
    pub recursive: bool,
}
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct FileEntry {
    pub path: String,
    pub name: String,
    pub directory: bool,
    pub language: Option<String>,
}
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct BrowseResponse {
    pub directory: String,
    pub parent: Option<String>,
    pub entries: Vec<FileEntry>,
    pub truncated: bool,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct InspectInput {
    pub path: String,
    pub entrypoint: Option<String>,
    pub returns: Option<Vec<Value>>,
}
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct InspectResponse {
    pub path: String,
    pub sha256: String,
    pub language: String,
    pub entrypoint: String,
    pub code: String,
    pub returns: Vec<Value>,
    pub returns_source: String,
    pub runtime_available: bool,
    pub runtime_message: String,
    pub supported_entrypoints: Vec<String>,
    pub warnings: Vec<String>,
}
async fn file_operation<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let permit = FILE_OPERATIONS
        .try_acquire()
        .map_err(|_| invalid("file inspection is busy; retry shortly"))?;
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        operation()
    });
    // A slow filesystem must not tie up HTTP requests. A timed-out blocking
    // worker retains its permit until it finishes, bounding outstanding work.
    tokio::time::timeout(Duration::from_secs(3), worker)
        .await
        .map_err(|_| invalid("file operation timed out; try a local directory"))?
        .map_err(|e| invalid(format!("file inspection worker failed: {e}")))?
}
pub async fn browse(input: BrowseInput) -> Result<BrowseResponse> {
    file_operation(move || browse_sync(input)).await
}
fn browse_sync(input: BrowseInput) -> Result<BrowseResponse> {
    if input.query.len() > 200 || input.query.contains('\0') {
        return Err(invalid(
            "search query must be NUL-free and at most 200 bytes",
        ));
    }
    let directory = input
        .directory
        .map(PathBuf::from)
        .map(Ok)
        .unwrap_or_else(std::env::current_dir)
        .map_err(|e| invalid(e.to_string()))?;
    let directory =
        fs::canonicalize(directory).map_err(|e| invalid(format!("cannot open directory: {e}")))?;
    if !directory.is_dir() {
        return Err(invalid("browse path must be a directory"));
    }
    let mut result = BrowseResponse {
        directory: directory
            .to_str()
            .ok_or_else(|| invalid("directory path is not UTF-8"))?
            .into(),
        parent: directory.parent().and_then(Path::to_str).map(str::to_owned),
        entries: Vec::new(),
        truncated: false,
    };
    let query = input.query.to_lowercase();
    let mut pending = VecDeque::from([(directory.clone(), 0usize)]);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut visited = 0;
    'scan: while let Some((current, depth)) = pending.pop_front() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(error) if current == directory => {
                return Err(invalid(format!("cannot list directory: {error}")));
            }
            Err(_) => {
                result.truncated = true;
                continue;
            }
        };
        for entry in entries {
            if visited >= MAX_VISITED || Instant::now() >= deadline {
                result.truncated = true;
                break 'scan;
            }
            visited += 1;
            let Ok(entry) = entry else {
                result.truncated = true;
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                result.truncated = true;
                continue;
            };
            // Never follow symlinks in recursive searches, nor expose special files.
            if !kind.is_dir() && !kind.is_file() {
                continue;
            }
            let path = entry.path();
            if kind.is_dir() && input.recursive {
                if depth < 32 {
                    pending.push_back((path.clone(), depth + 1));
                } else {
                    result.truncated = true;
                }
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(path_text) = path.to_str() else {
                continue;
            };
            let language = language(&path);
            if (!kind.is_dir() && language.is_none()) || !name.to_lowercase().contains(&query) {
                continue;
            }
            if result.entries.len() == MAX_ENTRIES {
                result.truncated = true;
                break 'scan;
            }
            result.entries.push(FileEntry {
                path: path_text.into(),
                name,
                directory: kind.is_dir(),
                language: language.map(str::to_owned),
            });
        }
    }
    result.entries.sort_by(|a, b| {
        b.directory
            .cmp(&a.directory)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(result)
}
pub async fn inspect(input: InspectInput) -> Result<InspectResponse> {
    file_operation(move || inspect_sync(input)).await
}
fn inspect_sync(input: InspectInput) -> Result<InspectResponse> {
    let (path, code, language) = source(&input.path)?;
    let profile = profile(language)?;
    let entrypoint = input
        .entrypoint
        .unwrap_or_else(|| inferred_entrypoint(&code, profile).into());
    if !profile.entrypoints().contains(&entrypoint.as_str()) {
        return Err(invalid(format!(
            "{language} supports entrypoints {:?}",
            profile.entrypoints()
        )));
    }
    let mut warnings = vec!["Inspection reads the source without compiling or running it. Approved code runs with the local process's permissions, not in a sandbox.".into()];
    warnings.push("Trackr runs the approved copy in a private temporary directory. It doesn't automatically copy neighboring files or resolve project dependencies.".into());
    if language == "javascript" {
        warnings.push("JavaScript .js/.mjs files use ES modules; use .cjs for CommonJS. choose(context) must be exported.".into());
    }
    let (returns, returns_source) = if let Some(returns) = input.returns {
        validate_returns(&returns)?;
        (returns, "manual")
    } else {
        discover_returns(&code, language, &entrypoint, &mut warnings)?
    };
    let runtime = executable(profile.executable);
    let runtime_available = runtime.is_some();
    let runtime_message = match runtime {
        Some(path) => format!(
            "{} found at {}; version and dependencies are checked only during approved execution",
            profile.executable,
            path.display()
        ),
        None => format!(
            "{} is unavailable on the backend PATH; install it before executing this profile",
            profile.executable
        ),
    };
    if matches!(language, "rust" | "c" | "cpp" | "go") {
        warnings.push("Use standalone source code. Compilation starts only after approval and counts toward the execution timeout. Trackr doesn't automatically resolve external project dependencies.".into());
    }
    if entrypoint == "choose" && language == "rust" {
        warnings.push("Rust choose(context: &str) receives JSON text and must return bool or a numeric primitive; program mode supports JSON strings.".into());
    }
    Ok(InspectResponse {
        path: path
            .to_str()
            .ok_or_else(|| invalid("file path is not UTF-8"))?
            .into(),
        sha256: routing::code_digest(&code),
        language: language.into(),
        entrypoint,
        code,
        returns,
        returns_source: returns_source.into(),
        runtime_available,
        runtime_message,
        supported_entrypoints: profile.entrypoints().iter().map(|s| (*s).into()).collect(),
        warnings,
    })
}
fn discover_returns(
    code: &str,
    language: &str,
    entrypoint: &str,
    warnings: &mut Vec<String>,
) -> Result<(Vec<Value>, &'static str)> {
    let mut declared = None;
    for line in code.lines() {
        let line = line.trim();
        if !(line.starts_with('#')
            || line.starts_with("//")
            || line.starts_with("--")
            || line.starts_with("/*")
            || line.starts_with('*'))
        {
            continue;
        }
        if let Some((_, values)) = line.split_once("trackr-returns:") {
            if declared.is_some() {
                return Err(repair("multiple trackr-returns declarations are ambiguous"));
            }
            let values = values.trim().trim_end_matches("*/").trim();
            let values: Vec<Value> = serde_json::from_str(values)
                .map_err(|_| repair("trackr-returns must contain a JSON scalar array"))?;
            validate_returns(&values)?;
            declared = Some(values);
        }
    }
    if let Some(values) = declared {
        return Ok((values, "declared"));
    }
    // A Rust bool signature is a finite type guarantee, unlike dynamic annotations.
    if entrypoint == "choose"
        && language == "rust"
        && code.lines().any(|line| {
            let line = line.trim();
            (line.starts_with("fn choose(") || line.starts_with("pub fn choose("))
                && line.split_once("->").is_some_and(|(_, tail)| {
                    tail.trim_start().starts_with("bool {") || tail.trim() == "bool"
                })
        })
    {
        return Ok((vec![Value::Bool(true), Value::Bool(false)], "inferred"));
    }
    // A single literal expression has no unseen branch. Multi-line/dynamic code
    // deliberately stays unknown rather than pretending literals form a proof.
    if entrypoint == "choose" && language == "python" {
        let lines: Vec<_> = code
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        if lines.len() == 2 && lines[0].starts_with("def choose(") && lines[0].ends_with(':') {
            if let Some(expression) = lines[1].strip_prefix("return ") {
                let value = match expression {
                    "True" => Some(Value::Bool(true)),
                    "False" => Some(Value::Bool(false)),
                    _ => serde_json::from_str::<Value>(expression).ok(),
                };
                if let Some(value) =
                    value.filter(|v| v.is_boolean() || v.is_number() || v.is_string())
                {
                    return Ok((vec![value], "inferred"));
                }
            }
        }
    }
    warnings.push("Trackr couldn't verify the return values from the source. Map a distinct scalar value to each destination. For an unrecognized value, Trackr logs a diagnostic and continues normally.".into());
    Ok((Vec::new(), "unknown"))
}

pub async fn execute(
    configuration: &CodeConfiguration,
    linked: bool,
    code: &str,
    context: Value,
    cwd: String,
    timeout_seconds: u64,
    cancellation: Cancellation,
) -> ExecutionResult {
    if cancellation.is_cancelled() {
        return ExecutionResult::failure("connection operation cancelled");
    }
    if crate::types::serialized_json_size(&context)
        .map_or(true, |size| size > routing::MAX_CONTEXT_BYTES)
    {
        return ExecutionResult::failure("connection input exceeds the immutable context budget");
    }
    let profile = match profile(&configuration.language) {
        Ok(p) => p,
        Err(e) => return ExecutionResult::failure(e.to_string()),
    };
    let Some(runtime) = executable(profile.executable) else {
        return ExecutionResult::failure(format!(
            "{} runtime/compiler is unavailable on PATH",
            profile.executable
        ));
    };
    let directory = match tempfile::Builder::new()
        .prefix("trackr-connection-")
        .tempdir()
    {
        Ok(d) => d,
        Err(e) => return ExecutionResult::failure(format!("cannot stage approved source: {e}")),
    };
    let mut extension = profile.extension;
    if linked
        && configuration.language == "javascript"
        && configuration
            .file
            .as_ref()
            .is_some_and(|f| Path::new(&f.path).extension().is_some_and(|e| e == "cjs"))
    {
        extension = "cjs";
    }
    let source = directory.path().join(format!("approved.{extension}"));
    if let Err(e) = fs::write(&source, code) {
        return ExecutionResult::failure(format!("cannot stage approved source: {e}"));
    }
    let source_text = source.to_string_lossy().into_owned();
    let runtime = runtime.to_string_lossy().into_owned();
    let binary = directory
        .path()
        .join("approved-program")
        .to_string_lossy()
        .into_owned();
    let mut args = Vec::new();
    let mut program = runtime.clone();
    if configuration.entrypoint == "choose" {
        match configuration.language.as_str() {
            "python" => args = vec!["-I".into(), "-c".into(), PYTHON_CHOOSE.into(), source_text],
            "javascript" | "typescript" => {
                let adapter = directory.path().join("adapter.mjs");
                if let Err(e) = fs::write(&adapter, JAVASCRIPT_CHOOSE) {
                    return ExecutionResult::failure(e.to_string());
                }
                args = vec![adapter.to_string_lossy().into_owned(), source_text];
            }
            "rust" => {
                let adapter = directory.path().join("adapter.rs");
                if let Err(e) = fs::write(&adapter, RUST_CHOOSE) {
                    return ExecutionResult::failure(e.to_string());
                }
                program = "/bin/sh".into();
                args = vec!["-c".into(), "\"$1\" --edition=2021 --crate-name trackr_connection \"$2\" -o \"$3\" && exec \"$3\"".into(), "trackr-compile".into(), runtime, adapter.to_string_lossy().into_owned(), binary];
            }
            _ => return ExecutionResult::failure("unsupported choose adapter"),
        }
    } else if configuration.entrypoint == "program" {
        match configuration.language.as_str() {
            "rust" | "c" | "cpp" | "go" => {
                program = "/bin/sh".into();
                let compile = match configuration.language.as_str() {
                    "rust" => {
                        "\"$1\" --edition=2021 --crate-name trackr_connection \"$2\" -o \"$3\" && exec \"$3\""
                    }
                    "go" => {
                        "GOTOOLCHAIN=local GOWORK=off GO111MODULE=off \"$1\" build -o \"$3\" \"$2\" && exec \"$3\""
                    }
                    _ => "\"$1\" \"$2\" -o \"$3\" && exec \"$3\"",
                };
                args = vec![
                    "-c".into(),
                    compile.into(),
                    "trackr-compile".into(),
                    runtime,
                    source_text,
                    binary,
                ];
            }
            "python" => args = vec!["-I".into(), source_text],
            "r" => args = vec!["--vanilla".into(), source_text],
            _ => args.push(source_text),
        }
    } else {
        return ExecutionResult::failure("entrypoint must be choose or program");
    }
    // The shell launcher and compiler are descendants of the same owned group;
    // no subprocess runs before this bounded, cancellable approved operation.
    execute_command(
        program,
        args,
        Some(cwd),
        timeout_seconds,
        context,
        cancellation,
    )
    .await
}
const PYTHON_CHOOSE: &str = r#"import json,sys
context=json.load(sys.stdin)
namespace={'__name__':'trackr_approved','__file__':sys.argv[1]}
with open(sys.argv[1],encoding='utf-8') as source:
    exec(compile(source.read(),sys.argv[1],'exec'),namespace)
result=namespace['choose'](context)
if type(result) not in (bool,int,float,str): raise ValueError('choose must return a JSON scalar')
print(json.dumps(result,allow_nan=False))
"#;
const JAVASCRIPT_CHOOSE: &str = r#"import {readFileSync} from 'node:fs';
import {pathToFileURL} from 'node:url';
const context=JSON.parse(readFileSync(0,'utf8'));
const source=await import(pathToFileURL(process.argv[2]).href);
const choose=source.choose ?? source.default?.choose;
if(typeof choose!=='function') throw new Error('export choose(context)');
const result=await choose(context);
if(!['boolean','number','string'].includes(typeof result) || (typeof result==='number' && !Number.isFinite(result))) throw new Error('choose must return a finite JSON scalar');
process.stdout.write(JSON.stringify(result)+'\n');
"#;
const RUST_CHOOSE: &str = r#"use std::io::Read;
trait Scalar: std::fmt::Display {}
impl Scalar for bool {}
macro_rules! scalars { ($($t:ty),*) => {$(impl Scalar for $t {})*}; }
scalars!(i8,i16,i32,i64,i128,isize,u8,u16,u32,u64,u128,usize,f32,f64);
fn emit<T: Scalar>(value: T) { println!("{}", value); }
mod approved {
    include!("approved.rs");
    pub fn run(context: &str) { super::emit(choose(context)); }
}
fn main() {
    let mut context=String::new();
    std::io::stdin().read_to_string(&mut context).expect("read JSON context");
    approved::run(&context);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scalar_equality_does_not_coerce_or_round_integers() {
        assert!(!same_scalar(&json!(true), &json!(1)));
        assert!(!same_scalar(&json!("1"), &json!(1)));
        assert!(same_scalar(&json!(1), &json!(1.0)));
        assert!(!same_scalar(
            &json!(9007199254740993u64),
            &json!(9007199254740992.0)
        ));
        assert!(validate_returns(&[json!(true), json!(1), json!("1")]).is_ok());
        assert!(validate_returns(&[json!(1), json!(1.0)]).is_err());
    }

    #[test]
    fn inspection_is_nonexecuting_and_changed_source_requires_review() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("route.py");
        let marker = dir.path().join("executed");
        fs::write(&path, format!("# trackr-returns: [true,false]\nopen({:?}, 'w').write('wrong')\ndef choose(context):\n    return True\n", marker.to_string_lossy())).unwrap();
        let inspected = inspect_sync(InspectInput {
            path: path.to_string_lossy().into_owned(),
            entrypoint: None,
            returns: None,
        })
        .unwrap();
        assert_eq!(inspected.returns, vec![json!(true), json!(false)]);
        assert_eq!(inspected.returns_source, "declared");
        assert!(!marker.exists());
        let file = FileRef {
            path: inspected.path,
            sha256: inspected.sha256,
        };
        assert_eq!(reviewed_source(&file).unwrap(), inspected.code);
        fs::write(&path, "raise RuntimeError('changed')").unwrap();
        assert!(reviewed_source(&file).is_err());
        fs::remove_file(&path).unwrap();
        assert!(reviewed_source(&file).is_err());
    }

    #[test]
    fn unknown_dynamic_returns_are_not_invented_and_search_skips_symlink_recursion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic.py");
        fs::write(
            &path,
            "def choose(context):\n    return context['result']\n",
        )
        .unwrap();
        let inspected = inspect_sync(InspectInput {
            path: path.to_string_lossy().into_owned(),
            entrypoint: None,
            returns: None,
        })
        .unwrap();
        assert!(inspected.returns.is_empty());
        assert_eq!(inspected.returns_source, "unknown");
        std::os::unix::fs::symlink(dir.path(), dir.path().join("cycle")).unwrap();
        let listing = browse_sync(BrowseInput {
            directory: Some(dir.path().to_string_lossy().into_owned()),
            query: "dynamic".into(),
            recursive: true,
        })
        .unwrap();
        assert_eq!(
            listing
                .entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            vec!["dynamic.py"]
        );
        assert!(!listing.truncated);
    }
}
