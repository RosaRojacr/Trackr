use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    os::{fd::AsRawFd, unix::{ffi::OsStrExt, fs::{DirBuilderExt, MetadataExt, OpenOptionsExt}}},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{herdr::Herdr, process, types::{TaskImage, validate_task_images}};

type Result<T, E = ScreenshotError> = std::result::Result<T, E>;
const MAX_REQUEST: u64 = 48 * 1024 * 1024;

fn names(directory: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err(ScreenshotError::Conflict("Screenshot filename is not UTF-8.".into()));
        };
        if !name.ends_with(".png") { continue; }
        if name.chars().any(char::is_control) {
            return Err(ScreenshotError::Conflict("Screenshot filenames cannot contain controls.".into()));
        }
        open_private(&entry.path())?;
        files.push(name);
    }
    files.sort_unstable();
    Ok(files)
}

#[derive(Debug, thiserror::Error)]
pub enum ScreenshotError {
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("Screenshot storage: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ScreenshotState {
    pub directory: String,
    pub armed: Vec<String>,
    pub archived_count: usize,
    pub pending_prompt: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum ScreenshotOwner {
    Managed { id: Uuid },
    Native { pane_id: String, workspace_id: String, tab_id: String, expected_name: String },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ScreenshotPrompt {
    pub project_id: Uuid,
    pub owner: ScreenshotOwner,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Capability {
    version: u8,
    pid: u32,
    incarnation: String,
    pane_id: String,
    session_file: String,
    #[serde(default)]
    todo_screenshots: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    operation_id: Uuid,
    names: Vec<String>,
    pid: u32,
    incarnation: String,
    session_file: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    operation_id: Uuid,
    status: String,
    pid: u32,
    incarnation: String,
    session_file: String,
    error: Option<String>,
}

pub struct Screenshots {
    root: PathBuf,
}

impl Screenshots {
    pub fn new(workdir: &Path) -> Self {
        Self { root: workdir.join("Screenshots") }
    }

    pub(crate) fn lock(&self) -> Result<File> {
        private_directory(&self.root)?;
        private_directory(&self.root.join("Armed"))?;
        private_directory(&self.root.join("Archived"))?;
        Self::lock_root(&self.root)
    }

    fn lock_root(root: &Path) -> Result<File> {
        let lock = OpenOptions::new().read(true).write(true).create(true).mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(root.join(".lock"))?;
        private_metadata(&lock)?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(ScreenshotError::Conflict("Another screenshot action is in progress.".into()));
        }
        Ok(lock)
    }

    pub(crate) fn state(&self) -> Result<ScreenshotState> {
        self.reconcile()?;
        Ok(ScreenshotState {
            directory: self.root.to_string_lossy().into_owned(),
            armed: names(&self.root.join("Armed"))?,
            archived_count: names(&self.root.join("Archived"))?.len(),
            pending_prompt: self.pending()?.map(|pending| pending.operation_id),
        })
    }

    pub(crate) async fn take(&self) -> Result<ScreenshotState> {
        self.reconcile()?;
        let name = format!("{}-{}.png", now_ms(), Uuid::new_v4());
        let temporary = self.root.join(format!(".capture-{name}"));
        OpenOptions::new().write(true).create_new(true).mode(0o600)
            .custom_flags(libc::O_NOFOLLOW).open(&temporary)?;
        // No geometry, output selection, scale or resizing: grim captures the
        // entire compositor output layout with its native default resolution.
        let result = process::command("grim", &["-t", "png", "-l", "6", temporary.to_str().ok_or_else(|| ScreenshotError::Unavailable("Screenshot directory is not UTF-8.".into()))?], None, Duration::from_secs(20)).await;
        if let Err(error) = result {
            let _ = fs::remove_file(&temporary);
            return Err(ScreenshotError::Unavailable(format!("Full-screen capture failed ({error:?}). Check that grim is installed and your Wayland session supports screencopy. No screenshot was armed.")));
        }
        let captured = (|| {
            let image = open_private(&temporary)?;
            let mut header = [0u8; 24];
            (&image).read_exact(&mut header)?;
            if &header[..8] != b"\x89PNG\r\n\x1a\n" || &header[12..16] != b"IHDR" || header[16..20] == [0; 4] || header[20..24] == [0; 4] {
                return Err(ScreenshotError::Unavailable("Capture did not produce a full PNG image; nothing was armed.".into()));
            }
            fs::rename(&temporary, self.root.join("Armed").join(&name))?;
            self.state()
        })();
        if captured.is_err() { let _ = fs::remove_file(&temporary); }
        captured
    }

    pub(crate) fn clear(&self) -> Result<ScreenshotState> {
        self.reconcile()?;
        self.archive(&names(&self.root.join("Armed"))?)?;
        self.state()
    }

    /// Reset only the screenshot store. The caller pins the workdir and holds
    /// the native owner lock before taking this store's usual flock.
    pub(crate) fn clear_job_with(&self, reset: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
        let root_fd = pin_private_directory(&self.root)?;
        let root = fd_path(&root_fd);
        let _lock = Self::lock_root(&root)?;
        let armed_fd = pin_private_directory(&root.join("Armed"))?;
        let archived_fd = pin_private_directory(&root.join("Archived"))?;

        // A paste receipt, not a timeout or a dead pid, resolves the pending
        // fence. No need to archive accepted originals on their way to deletion.
        let pinned = Self { root };
        if let Some(pending) = pinned.pending()? {
            anyhow::ensure!(pinned.matching_receipt(&pending)?.is_some(),
                "Trackr couldn't confirm delivery of screenshot prompt {}. Nothing was cleared. Check delivery before starting a new job.", pending.operation_id);
        }
        let mut captures = Vec::new();
        for (directory, sidecars) in [(fd_path(&armed_fd), false), (fd_path(&archived_fd), false), (pinned.root, true)] {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let name = entry.file_name();
                if sidecars {
                    if !name.to_str().is_some_and(is_capture_sidecar) { continue; }
                } else {
                    if !name.as_bytes().ends_with(b".png") { continue; }
                    anyhow::ensure!(name.to_str().is_some_and(|s| !s.chars().any(char::is_control)),
                        "Invalid screenshot filename; nothing was cleared");
                }
                let path = entry.path();
                let meta = open_private(&path)?.metadata()?;
                captures.push((path, meta.dev(), meta.ino()));
                if sidecars && name == ".pending.json" {
                    // A known outcome releases the fence first. A crash during
                    // the remaining unlinks then leaves only retryable orphans.
                    let last = captures.len() - 1;
                    captures.swap(0, last);
                }
            }
        }

        // Revision conflicts or a busy worksheet must not destroy its captures.
        reset()?;
        let cleanup = || -> anyhow::Result<()> {
            for (path, dev, ino) in captures {
                let current = fs::symlink_metadata(&path)?;
                anyhow::ensure!(current.is_file() && current.dev() == dev && current.ino() == ino && current.nlink() == 1,
                    "Screenshot file changed during reset; its replacement was not removed");
                fs::remove_file(path)?;
            }
            Ok(())
        };
        anyhow::Context::context(cleanup(), "The worksheet was cleared, but screenshot cleanup is incomplete")
    }

    pub(crate) async fn prompt(&self, herdr: &Herdr, pane_id: &str, session_file: Option<&str>, todo_window: Option<Uuid>) -> Result<ScreenshotState> {
        self.require_available()?;
        let armed = names(&self.root.join("Armed"))?;
        if armed.is_empty() { return Err(ScreenshotError::Conflict("No screenshots are Armed.".into())); }
        if armed.len() > crate::types::MAX_TASK_IMAGES {
            return Err(ScreenshotError::Conflict("A native prompt can include up to 20 screenshots. All images remain Armed. Move or clear the extras before sending.".into()));
        }
        let processes = herdr.command(&["pane", "process-info", "--pane", pane_id]).await
            .map_err(|error| ScreenshotError::Unavailable(error.to_string()))?;
        let foreground = processes["process_info"]["foreground_processes"].as_array()
            .ok_or_else(|| ScreenshotError::Unavailable("Native agent process identity is unavailable.".into()))?;
        let mut capabilities = Vec::new();
        for process in foreground {
            let Some(pid) = process["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok()) else { continue; };
            let path = Path::new("/tmp").join(format!("herdr-trackr-screenshots-{pid}.json"));
            let capability: Capability = match read_json(&path) {
                Ok(capability) => capability,
                Err(ScreenshotError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if capability.version == 2 && capability.pid == pid && capability.pane_id == pane_id && session_file.is_none_or(|file| capability.session_file == file)
                && process::ProcessIdentity::read(pid).and_then(|identity| identity.incarnation()).as_deref() == Some(capability.incarnation.as_str()) {
                capabilities.push(capability);
            }
        }
        if capabilities.len() != 1 {
            return Err(ScreenshotError::Conflict("Trackr couldn't identify a single active Screenshots connector for this agent. Launch the agent with the Experimental connector. No Armed images were sent or archived.".into()));
        }
        if todo_window.is_some() && !capabilities[0].todo_screenshots {
            return Err(ScreenshotError::Conflict("This Trace Helper doesn't support To-do screenshots. Relaunch it with the updated connector. The images remain Armed.".into()));
        }
        if !herdr.empty_omp_prompt(pane_id).await.map_err(|error| ScreenshotError::Unavailable(error.to_string()))? {
            return Err(ScreenshotError::Conflict("The selected agent's composer is busy or unavailable. No Armed images were sent or archived.".into()));
        }
        let capability = capabilities.pop().unwrap();
        let mut images = Vec::with_capacity(armed.len());
        let mut total = 0;
        for name in &armed {
            let mut bytes = Vec::new();
            let file = open_private(&self.root.join("Armed").join(name))?;
            let size = file.metadata()?.len();
            total += size;
            if size > 10 * 1024 * 1024 || total > 32 * 1024 * 1024 {
                return Err(ScreenshotError::Conflict("Native image prompts allow at most 10 MiB per screenshot and 32 MiB total. Native-resolution originals remain Armed.".into()));
            }
            file.take(10 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
            images.push(TaskImage { kind: "image".into(), data: STANDARD.encode(bytes), mime_type: "image/png".into() });
        }
        validate_task_images(&images).map_err(|error| ScreenshotError::Conflict(error.to_string()))?;
        let pending = Pending { operation_id: Uuid::new_v4(), names: armed, pid: capability.pid, incarnation: capability.incarnation, session_file: capability.session_file };
        let request_path = self.request_path(pending.operation_id);
        let mut request = serde_json::json!({
            "operation_id": pending.operation_id, "pid":pending.pid, "incarnation":pending.incarnation,
            "session_file":pending.session_file, "pane_id":pane_id, "expires_at_ms":now_ms()+30_000,
            "images":images,
        });
        if let Some(window) = todo_window {
            request["todo_window"] = serde_json::json!(window);
        }
        write_json(&request_path, &request)?;
        if let Err(error) = write_json(&self.root.join(".pending.json"), &pending) {
            let _ = fs::remove_file(&request_path);
            return Err(error);
        }
        // Paste and submit are separate native operations. Observe our exact
        // draft before the sole Enter; an Enter coalesced with paste can be
        // swallowed by an interactive editor's paste handling.
        // The opaque base64url path token does not invoke native filesystem
        // completion, whose Enter would otherwise select a path, not submit.
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(request_path.as_os_str().as_bytes());
        let command = format!("/trackr-screenshots {token}");
        let submission = async {
            herdr.binding_connection().await?.request("pane.send_text", serde_json::json!({
                "pane_id":pane_id, "text":command,
            })).await?;
            let draft_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let read = herdr.binding_connection().await?.request("agent.read", serde_json::json!({
                    "target":pane_id, "source":"visible", "format":"text", "strip_ansi":true,
                })).await?;
                if read.pointer("/read/truncated").and_then(serde_json::Value::as_bool) == Some(false)
                    && read.pointer("/read/text").and_then(serde_json::Value::as_str).is_some_and(|text| crate::herdr::omp_prompt_matches(text.as_bytes(), &command))
                {
                    break;
                }
                if tokio::time::Instant::now() >= draft_deadline {
                    return Err(crate::herdr::HerdrError::OperationUncertain("Trackr couldn't verify the screenshot command in the draft, so it didn't press Enter.".into()));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            herdr.command(&["agent", "send-keys", pane_id, "Enter"]).await?;
            Ok::<(), crate::herdr::HerdrError>(())
        }.await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if self.reconcile()? { return self.state(); }
            if tokio::time::Instant::now() >= deadline {
                return Err(ScreenshotError::Unavailable(format!("Trackr couldn't confirm the screenshot paste (operation {}). The images remain Armed. Check Screenshots before taking another action.{}", pending.operation_id, submission.err().map(|error| format!(" {error}")).unwrap_or_default())));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn request_path(&self, id: Uuid) -> PathBuf { self.root.join(format!(".screenshot-prompt-{id}.json")) }
    fn receipt_path(&self, id: Uuid) -> PathBuf { self.root.join(format!(".screenshot-prompt-{id}.receipt.json")) }
    fn pending(&self) -> Result<Option<Pending>> {
        match read_json(&self.root.join(".pending.json")) {
            Ok(pending) => Ok(Some(pending)),
            Err(ScreenshotError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
    fn require_available(&self) -> Result<()> {
        self.reconcile()?;
        if self.pending()?.is_some() { return Err(ScreenshotError::Conflict("Trackr couldn't confirm delivery of a screenshot prompt. The images remain Armed. Check the selected native agent and refresh Screenshots. Don't resend the prompt.".into())); }
        Ok(())
    }
    fn matching_receipt(&self, pending: &Pending) -> Result<Option<Receipt>> {
        let receipt: Receipt = match read_json(&self.receipt_path(pending.operation_id)) {
            Ok(receipt) => receipt,
            Err(ScreenshotError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if receipt.operation_id != pending.operation_id || receipt.pid != pending.pid || receipt.incarnation != pending.incarnation || receipt.session_file != pending.session_file {
            return Err(ScreenshotError::Conflict("Screenshot paste receipt has a different native session identity.".into()));
        }
        if !matches!(receipt.status.as_str(), "pasted" | "rejected") {
            return Err(ScreenshotError::Conflict("Unknown screenshot paste receipt state.".into()));
        }
        Ok(Some(receipt))
    }
    fn reconcile(&self) -> Result<bool> {
        let Some(pending) = self.pending()? else { return Ok(false); };
        let Some(receipt) = self.matching_receipt(&pending)? else { return Ok(false); };
        if receipt.status == "pasted" { self.archive(&pending.names)?; }
        // Once archive/rejection is known, release the durable fence. Orphaned
        // private sidecars cannot trigger another prompt after a crash.
        fs::remove_file(self.root.join(".pending.json"))?;
        fs::remove_file(self.request_path(pending.operation_id))?;
        fs::remove_file(self.receipt_path(pending.operation_id))?;
        if receipt.status == "rejected" { return Err(ScreenshotError::Conflict(receipt.error.unwrap_or_else(|| "Native screenshot input was rejected; images remain Armed.".into()))); }
        Ok(true)
    }
    fn archive(&self, files: &[String]) -> Result<()> {
        // Preflight the entire batch so an existing archived name cannot leave
        // a routine Clear half-applied. Exact already-moved files are recovery.
        for name in files {
            if Path::new(name).file_name().and_then(|name| name.to_str()) != Some(name.as_str()) || !name.ends_with(".png") {
                return Err(ScreenshotError::Conflict("Invalid Armed screenshot filename.".into()));
            }
            let from = self.root.join("Armed").join(name);
            let to = self.root.join("Archived").join(name);
            match fs::symlink_metadata(&to) {
                Ok(_) if !from.try_exists()? => { open_private(&to)?; }
                Ok(_) => return Err(ScreenshotError::Conflict(format!("Archive already contains {name}; nothing was overwritten."))),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => { open_private(&from)?; }
                Err(error) => return Err(error.into()),
            }
        }
        for name in files {
            let from = self.root.join("Armed").join(name);
            let to = self.root.join("Archived").join(name);
            if !from.try_exists()? { continue; }
            let from = std::ffi::CString::new(from.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
            let to = std::ffi::CString::new(to.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
            if unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(())
    }
}

fn canonical_uuid(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|id| &*id.hyphenated().encode_lower(&mut [0; 36]) == text)
}

fn is_capture_sidecar(name: &str) -> bool {
    if name == ".pending.json" { return true; }
    if let Some(rest) = name.strip_prefix(".capture-").and_then(|s| s.strip_suffix(".png")) {
        return rest.split_once('-').is_some_and(|(stamp, uuid)| stamp.parse::<u64>().is_ok() && canonical_uuid(uuid));
    }
    let Some(rest) = name.strip_prefix(".screenshot-prompt-") else { return false; };
    rest.strip_suffix(".receipt.json").or_else(|| rest.strip_suffix(".json")).is_some_and(canonical_uuid)
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn pin_private_directory(path: &Path) -> Result<File> {
    private_directory(path)?;
    let dir = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path)?;
    let meta = dir.metadata()?;
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(ScreenshotError::Conflict("Screenshot directory changed while opening it.".into()));
    }
    Ok(dir)
}

fn now_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64 }
fn private_directory(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) { Ok(()) => {}, Err(error) if error.kind()==std::io::ErrorKind::AlreadyExists => {}, Err(error) => return Err(error.into()) }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid()!=unsafe {libc::geteuid()} || metadata.mode() & 0o077 != 0 {
        return Err(ScreenshotError::Conflict(format!("Screenshot directory must be a private, user-owned real directory (0700): {}", path.display())));
    }
    Ok(())
}
fn private_metadata(file: &File) -> Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid()!=unsafe {libc::geteuid()} || metadata.mode() & 0o077 != 0 || metadata.nlink()!=1 {
        return Err(ScreenshotError::Conflict("Screenshot files must be private, user-owned, singly linked regular files (0600).".into()));
    }
    Ok(())
}
fn open_private(path: &Path) -> Result<File> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    private_metadata(&file)?;
    Ok(file)
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let file = open_private(path)?;
    if file.metadata()?.len()>MAX_REQUEST { return Err(ScreenshotError::Conflict("Screenshot request is too large.".into())); }
    serde_json::from_reader(file).map_err(|error| ScreenshotError::Conflict(format!("Invalid screenshot state: {error}")))
}
fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path)?;
    if let Err(error) = serde_json::to_writer(&mut file, value).map_err(std::io::Error::other).and_then(|()| file.flush()) { let _ = fs::remove_file(path); return Err(error.into()); }
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(path: &Path, bytes: &[u8]) {
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).unwrap();
        file.write_all(bytes).unwrap();
    }

    #[test]
    fn job_reset_clears_confirmed_captures_without_touching_other_files() {
        let directory = tempfile::tempdir().unwrap();
        let screenshots = Screenshots::new(directory.path());
        drop(screenshots.lock().unwrap());
        let id = Uuid::new_v4();
        let pending = Pending { operation_id: id, names: vec!["new.png".into()], pid: 42, incarnation: "same".into(), session_file: "session".into() };
        write_json(&screenshots.root.join(".pending.json"), &pending).unwrap();
        write_json(&screenshots.request_path(id), &serde_json::json!({})).unwrap();
        write_json(&screenshots.receipt_path(id), &serde_json::json!({
            "operation_id":id, "status":"pasted", "pid":42, "incarnation":"same", "session_file":"session"
        })).unwrap();
        let temporary = screenshots.root.join(format!(".capture-123-{id}.png"));
        image(&temporary, b"interrupted capture");
        image(&screenshots.root.join("Armed/new.png"), b"new");
        image(&screenshots.root.join("Archived/old.png"), b"old");
        for path in ["source.png", "Screenshots/notes.png", "Screenshots/Archived/keep.txt",
            "Screenshots/.screenshot-prompt-backup.json"] {
            image(&directory.path().join(path), b"unrelated");
        }
        assert!(screenshots.clear_job_with(|| anyhow::bail!("worksheet changed")).is_err());
        assert!(screenshots.pending().unwrap().is_some());
        assert!(screenshots.root.join("Armed/new.png").is_file());
        screenshots.clear_job_with(|| {
            assert!(screenshots.lock().is_err());
            Ok(())
        }).unwrap();
        let state = screenshots.state().unwrap();
        assert!(state.armed.is_empty() && state.archived_count == 0 && state.pending_prompt.is_none());
        assert!(!screenshots.request_path(id).exists());
        assert!(!screenshots.receipt_path(id).exists());
        assert!(!temporary.exists());
        for path in ["source.png", "Screenshots/notes.png", "Screenshots/Archived/keep.txt",
            "Screenshots/.screenshot-prompt-backup.json"] {
            assert_eq!(fs::read(directory.path().join(path)).unwrap(), b"unrelated");
        }
    }

    #[test]
    fn job_reset_refuses_in_flight_delivery_and_unsafe_capture_paths_before_commit() {
        let directory = tempfile::tempdir().unwrap();
        let screenshots = Screenshots::new(directory.path());
        let lock = screenshots.lock().unwrap();
        let reset = || -> anyhow::Result<()> { panic!("reset must not commit") };
        assert!(screenshots.clear_job_with(reset).is_err());
        drop(lock);
        let id = Uuid::new_v4();
        let pending = Pending { operation_id: id, names: vec!["mine.png".into()], pid: 42, incarnation: "same".into(), session_file: "session".into() };
        write_json(&screenshots.root.join(".pending.json"), &pending).unwrap();
        image(&screenshots.root.join("Armed/mine.png"), b"private capture");
        assert!(screenshots.clear_job_with(reset).is_err());
        write_json(&screenshots.receipt_path(id), &serde_json::json!({
            "operation_id":id, "status":"rejected", "pid":42, "incarnation":"wrong", "session_file":"session"
        })).unwrap();
        assert!(screenshots.clear_job_with(reset).is_err());
        assert!(screenshots.pending().unwrap().is_some());

        fs::remove_file(screenshots.root.join(".pending.json")).unwrap();
        let source = directory.path().join("original.png");
        image(&source, b"original");
        let link = screenshots.root.join("Archived/link.png");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        assert!(screenshots.clear_job_with(reset).is_err());
        fs::remove_file(&link).unwrap();
        fs::hard_link(&source, &link).unwrap();
        assert!(screenshots.clear_job_with(reset).is_err());
        assert_eq!(fs::read(source).unwrap(), b"original");
        assert!(screenshots.root.join("Armed/mine.png").is_file());
    }

    #[test]
    fn submit_requires_only_the_exact_owned_draft_without_an_open_selector() {
        use crate::herdr::omp_prompt_matches;
        let command = "/trackr-screenshots opaque-request-token";
        assert!(omp_prompt_matches("model header\n╰─ /trackr-screenshots opaque-\n   request-token\nTrackr todos: Live (pending)\n".as_bytes(), command));
        assert!(omp_prompt_matches("╰─ /trackr-screenshots\n   opaque-request-token\n".as_bytes(), command));
        assert!(!omp_prompt_matches("╰─ user-owned draft".as_bytes(), command));
        assert!(!omp_prompt_matches("╰─ /trackr-screenshots opaque-request-token EXTRA".as_bytes(), command));
        assert!(!omp_prompt_matches("╰─ /trackr-screenshots  opaque-request-token".as_bytes(), command));
        assert!(!omp_prompt_matches("╰─ /trackr-screenshots opaque-request-token\n❯ selected completion".as_bytes(), command));
    }

    #[test]
    fn clear_archives_original_bytes_and_refuses_existing_names_before_moving_anything() {
        let directory = tempfile::tempdir().unwrap();
        let screenshots = Screenshots::new(directory.path());
        let _lock = screenshots.lock().unwrap();
        image(&screenshots.root.join("Armed/a.png"), b"first original");
        image(&screenshots.root.join("Armed/b.png"), b"second original");
        image(&screenshots.root.join("Archived/b.png"), b"earlier archived image");
        assert!(screenshots.clear().is_err());
        assert_eq!(screenshots.state().unwrap().armed, ["a.png", "b.png"]);
        assert_eq!(fs::read(screenshots.root.join("Archived/b.png")).unwrap(), b"earlier archived image");
        fs::remove_file(screenshots.root.join("Archived/b.png")).unwrap();
        assert!(screenshots.clear().unwrap().armed.is_empty());
        assert_eq!(fs::read(screenshots.root.join("Archived/a.png")).unwrap(), b"first original");
        assert_eq!(fs::read(screenshots.root.join("Archived/b.png")).unwrap(), b"second original");
    }

    #[test]
    fn native_receipts_archive_only_the_accepted_batch_and_rejection_preserves_armed_images() {
        let directory = tempfile::tempdir().unwrap();
        let screenshots = Screenshots::new(directory.path());
        let _lock = screenshots.lock().unwrap();
        for status in ["rejected", "pasted"] {
            image(&screenshots.root.join("Armed/batch.png"), b"accepted image bytes");
            let pending = Pending { operation_id:Uuid::new_v4(), names:vec!["batch.png".into()], pid:42, incarnation:"exact-instance".into(), session_file:"exact-session".into() };
            write_json(&screenshots.root.join(".pending.json"), &pending).unwrap();
            write_json(&screenshots.request_path(pending.operation_id), &serde_json::json!({})).unwrap();
            image(&screenshots.root.join("Armed/new.png"), b"later capture");
            write_json(&screenshots.receipt_path(pending.operation_id), &serde_json::json!({
                "operation_id":pending.operation_id,"status":status,"pid":42,"incarnation":"exact-instance","session_file":"exact-session","error":null
            })).unwrap();
            if status == "rejected" {
                assert!(screenshots.state().is_err());
                assert_eq!(screenshots.state().unwrap().armed, ["batch.png", "new.png"]);
                fs::remove_file(screenshots.root.join("Armed/batch.png")).unwrap();
                fs::remove_file(screenshots.root.join("Armed/new.png")).unwrap();
            } else {
                assert_eq!(screenshots.state().unwrap().armed, ["new.png"]);
                assert_eq!(fs::read(screenshots.root.join("Archived/batch.png")).unwrap(), b"accepted image bytes");
                assert_eq!(fs::read(screenshots.root.join("Armed/new.png")).unwrap(), b"later capture");
            }
        }
    }
}
