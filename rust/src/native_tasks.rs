//! Read-only observations of the journals explicitly reported by native Herdr/OMP.
//! No discovery by cwd, session-directory scanning, or native control belongs here.
mod children;
use std::{
    collections::{HashMap, HashSet},
    fs::{File, Metadata, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OpenFlags, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    herdr::Herdr,
    store,
    types::{
        ExecutionState, MAX_TASK_IMAGE_BYTES, MAX_TASK_IMAGE_TOTAL_BYTES, MAX_TASK_IMAGES,
        NativeTaskActivity, NativeTaskSource, NativeTaskTodo, Project, Status, TaskImage,
        WorkspaceBindingStatus, validate_task_images,
    },
};

type Result<T, E = String> = std::result::Result<T, E>;
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_LINE_BYTES: usize = 48 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(crate) struct NativeSessionKey {
    pub project_id: Uuid,
    pub endpoint: String,
    pub workspace_durable_id: Uuid,
    pub session_id: String,
}

#[derive(Clone, Debug)]
pub(crate) struct NativeTaskObservation {
    pub source: NativeTaskSource,
    pub title: String,
    pub description: Option<String>,
    pub images: Vec<TaskImage>,
    pub subagents: Vec<crate::types::TaskSubagent>,
    pub model: Option<String>,
    pub status: Status,
    pub execution_state: ExecutionState,
    pub execution_error: Option<String>,
    pub execution_output: Option<String>,
    pub current: bool,
    /// Corroborated managed injections enter only the durable ignored ledger.
    pub managed: bool,
    /// Eligibility for a new projection; existing observations keep their updates.
    pub publish: bool,
    pub created_at_ms: Option<i64>,
    pub elapsed_ms: Option<u64>,
    // Store test fixtures carry a witness; production commits it once per batch.
    #[cfg(test)]
    pub server_incarnation: String,
    #[cfg(test)]
    pub binding_revision: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct FileKey {
    project: Uuid,
    endpoint: String,
    workspace: Uuid,
    path: PathBuf,
}

pub(crate) struct SourceFailure {
    key: FileKey,
    diagnostic: String,
}

impl SourceFailure {
    pub fn for_source(&self, project: Uuid, source: &NativeTaskSource) -> Option<&str> {
        (self.key.project == project
            && self.key.endpoint == source.endpoint
            && self.key.workspace == source.workspace_durable_id
            && self.key.path == Path::new(&source.session_file))
        .then_some(self.diagnostic.as_str())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Report {
    key: FileKey,
    incarnation: String,
    binding_revision: u64,
    workspace_id: String,
    pane: String,
    occupancy_id: Option<Uuid>,
    terminal: String,
    tab: String,
    name: String,
    activity: NativeTaskActivity,
    state_sequence: u64,
}

fn string<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty() && !text.contains('\0'))
        .ok_or_else(|| format!("Native snapshot has no valid {field}"))
}

fn records<'a>(snapshot: &'a Value, name: &str, id: &str) -> Result<HashMap<&'a str, &'a Value>> {
    let values = snapshot
        .get(name)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("Native snapshot has no {name}"))?;
    let mut map = HashMap::with_capacity(values.len());
    for value in values {
        if map.insert(string(value, id)?, value).is_some() {
            return Err(format!("Native snapshot repeats a {name} identity"));
        }
    }
    Ok(map)
}

fn discover(
    snapshot: &Value,
    endpoint: &str,
    incarnation: &str,
    projects: &[Project],
) -> Result<Vec<Report>> {
    let snapshot = snapshot
        .get("snapshot")
        .ok_or("Missing native session snapshot")?;
    let workspaces = records(snapshot, "workspaces", "workspace_id")?;
    let tabs = records(snapshot, "tabs", "tab_id")?;
    let panes = records(snapshot, "panes", "pane_id")?;
    let agents = records(snapshot, "agents", "pane_id")?;
    let mut durable_ids = HashSet::new();
    for workspace in workspaces.values() {
        let durable =
            Uuid::parse_str(string(workspace, "durable_id")?).map_err(|e| e.to_string())?;
        if durable.is_nil()
            || workspace["identity_persisted"] != true
            || !durable_ids.insert(durable)
        {
            return Err("Native workspace identities are not uniquely persisted".into());
        }
    }
    let mut reports = Vec::new();
    for (pane_id, agent) in agents {
        let Some(session) = agent.get("agent_session") else {
            continue;
        };
        if session["source"] != "herdr:omp"
            || session["agent"] != "omp"
            || session["kind"] != "path"
        {
            continue;
        }
        let workspace_id = string(agent, "workspace_id")?;
        let tab_id = string(agent, "tab_id")?;
        let terminal = string(agent, "terminal_id")?;
        let pane = panes
            .get(pane_id)
            .ok_or("Native agent has no matching pane")?;
        let tab = tabs.get(tab_id).ok_or("Native agent has no matching tab")?;
        let workspace = workspaces
            .get(workspace_id)
            .ok_or("Native agent has no matching workspace")?;
        if crate::workspace_receipt::owns_workspace(workspace, endpoint, incarnation) {
            continue;
        }
        if pane["workspace_id"] != workspace_id
            || pane["tab_id"] != tab_id
            || pane["terminal_id"] != terminal
            || tab["workspace_id"] != workspace_id
            || pane.get("agent_session") != Some(session)
            || pane["agent_status"] != agent["agent_status"]
            || pane["agent"] != "omp"
            || agent["agent"] != "omp"
        {
            return Err("Native agent, pane, tab, and session authority disagree".into());
        }
        let durable =
            Uuid::parse_str(string(workspace, "durable_id")?).map_err(|e| e.to_string())?;
        let bound: Vec<_> = projects
            .iter()
            .filter(|project| {
                let binding = &project.workspace_binding;
                binding.status == WorkspaceBindingStatus::Ready
                    && binding.endpoint.as_deref() == Some(endpoint)
                    && binding.server_incarnation.as_deref() == Some(incarnation)
                    && binding.workspace_id.as_deref() == Some(workspace_id)
                    && binding.durable_id == Some(durable)
            })
            .collect();
        let project = match bound.as_slice() {
            [] => continue,
            [project] => *project,
            _ => return Err("More than one project claims the native workspace".into()),
        };
        let path = PathBuf::from(string(session, "value")?);
        if !path.is_absolute() || path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            return Err("Native OMP did not report an absolute JSONL session path".into());
        }
        let activity = match agent["agent_status"].as_str() {
            Some("working") => NativeTaskActivity::Working,
            Some("blocked") => NativeTaskActivity::Blocked,
            // Herdr exposes idle/unseen panes as `done` (api_helpers::pane_agent_status).
            // Both are quiescent, but neither replaces signed terminal journal evidence.
            Some("idle" | "done") => NativeTaskActivity::Idle,
            _ => NativeTaskActivity::Offline,
        };
        reports.push(Report {
            key: FileKey {
                project: project.id,
                endpoint: endpoint.into(),
                workspace: durable,
                path,
            },
            incarnation: incarnation.into(),
            binding_revision: project.workspace_binding.revision,
            workspace_id: workspace_id.into(),
            pane: pane_id.into(),
            occupancy_id: crate::herdr::native_occupancy(pane, agent),
            terminal: terminal.into(),
            tab: tab_id.into(),
            name: agent
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or(pane_id)
                .into(),
            activity,
            state_sequence: agent
                .get("state_change_seq")
                .and_then(Value::as_u64)
                .ok_or("Native agent has no activity sequence")?,
        });
    }
    // Two roots claiming one journal are ambiguous, not permission to pick a pane.
    let mut sources = HashSet::new();
    if reports
        .iter()
        .any(|report| !sources.insert(report.key.clone()))
    {
        return Err("Multiple native agents report the same session source".into());
    }
    reports.sort_by(|a, b| a.key.path.cmp(&b.key.path).then(a.pane.cmp(&b.pane)));
    Ok(reports)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Stamp {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
impl From<&Metadata> for Stamp {
    fn from(meta: &Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            length: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

#[derive(Default)]
struct JournalCache {
    children: children::Live,
    stamp: Option<Stamp>,
    digest: Option<[u8; 32]>,
    journal: Journal,
}

impl JournalCache {
    fn refresh(&mut self, path: &Path) -> Result<Stamp> {
        let mut file =
            File::open(path).map_err(|e| format!("Native session is unavailable: {e}"))?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err("Native session is not a regular file".into());
        }
        let before = Stamp::from(&metadata);
        if self.stamp.as_ref() == Some(&before) {
            return self.journal.valid().map(|()| before);
        }
        let old_length = self
            .stamp
            .as_ref()
            .filter(|stamp| {
                stamp.device == before.device
                    && stamp.inode == before.inode
                    && stamp.length <= before.length
            })
            .map(|stamp| stamp.length);
        // Compare the entire old prefix on changes, not just its ends: native retry
        // recovery and compaction may rewrite a message in the middle of the file.
        // Unchanged files do no reads; true appends only parse the new suffix.
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        if let Some(length) = old_length {
            let mut remaining = length;
            while remaining > 0 {
                let take = buffer.len().min(remaining as usize);
                file.read_exact(&mut buffer[..take])
                    .map_err(|e| e.to_string())?;
                hash.update(&buffer[..take]);
                remaining -= take as u64;
            }
        }
        let append = old_length.is_some() && self.digest == Some(hash.clone().finalize().into());
        if !append {
            file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            hash = Sha256::new();
        }
        let start = if append { old_length.unwrap_or(0) } else { 0 };
        let mut bytes = Vec::new();
        let mut rebuilt = Journal {
            // OMP sessions and blobs share its configured data directory.
            // Resolve only the canonical sibling store, never scan by cwd.
            blobs: path
                .parent()
                .and_then(Path::parent)
                .filter(|directory| directory.file_name().is_some_and(|name| name == "sessions"))
                .and_then(Path::parent)
                .map(|directory| directory.join("blobs")),
            ..Journal::default()
        };
        let mut remaining = before.length - start;
        while remaining > 0 {
            let take = buffer.len().min(remaining as usize);
            file.read_exact(&mut buffer[..take])
                .map_err(|e| e.to_string())?;
            hash.update(&buffer[..take]);
            if append {
                bytes.extend_from_slice(&buffer[..take]);
            } else {
                rebuilt.push(&buffer[..take]);
            }
            remaining -= take as u64;
        }
        let after = Stamp::from(&file.metadata().map_err(|e| e.to_string())?);
        let named = Stamp::from(&std::fs::metadata(path).map_err(|e| e.to_string())?);
        if before != after || before != named {
            return Err("Native journal changed during read".into());
        }
        if append {
            self.journal.push(&bytes);
        } else {
            self.journal = rebuilt;
        }
        let valid = self.journal.valid();
        if valid.is_ok() {
            self.stamp = Some(before.clone());
            self.digest = Some(hash.finalize().into());
        } else {
            // A missing referenced blob can appear after this journal was read.
            self.stamp = None;
            self.digest = None;
        }
        valid.map(|()| before)
    }
}

#[derive(Clone, Debug)]
struct Prompt {
    text: String,
    images: Vec<TaskImage>,
    steering: bool,
    marker: Option<(Uuid, Uuid)>,
}

#[derive(Clone, Debug)]
enum Evidence {
    Final(String),
    Error(String),
    Stopped,
    None,
}
impl Evidence {
    // A provider stop can delimit a subsequent user turn without proving that
    // the preceding request completed (OMP can continue after agent_end).
    fn boundary(&self) -> bool {
        matches!(self, Self::Final(_) | Self::Error(_) | Self::Stopped)
    }
}

#[derive(Clone, Debug)]
enum EntryKind {
    Prompt(Prompt),
    Assistant {
        evidence: Evidence,
        model: Option<String>,
    },
    Model(String),
    Todo {
        phases: Arc<Vec<crate::todos::NativeTodoPhase>>,
        initializes: bool,
    },
    Continue,
    Reset,
    PrivatePrompt,
    Other,
}

#[derive(Clone, Debug)]
struct Entry {
    children: Option<Box<children::Evidence>>,
    id: String,
    parent: Option<String>,
    created_at: Option<i64>,
    kind: EntryKind,
    selects_leaf: bool,
}

#[derive(Default)]
struct Journal {
    session: Option<String>,
    blobs: Option<PathBuf>,
    entries: Vec<Entry>,
    ids: HashSet<String>,
    partial: Vec<u8>,
    line: usize,
    error: Option<String>,
}

impl Journal {
    fn valid(&self) -> Result<()> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if self.session.is_none() {
            return Err("Native versioned session header is not yet available".into());
        }
        Ok(())
    }

    fn push(&mut self, bytes: &[u8]) {
        if self.error.is_some() {
            return;
        }
        for chunk in bytes.split_inclusive(|byte| *byte == b'\n') {
            if self.partial.len() + chunk.len() > MAX_LINE_BYTES {
                self.error = Some(format!(
                    "Native journal line {} exceeds the 48 MiB observation limit",
                    self.line + 1
                ));
                self.partial.clear();
                return;
            }
            self.partial.extend_from_slice(chunk);
            if chunk.last() != Some(&b'\n') {
                continue;
            }
            self.line += 1;
            let line = std::mem::take(&mut self.partial);
            if let Err(error) = self.line(&line) {
                self.error = Some(format!("Native journal line {}: {error}", self.line));
                return;
            }
        }
    }

    fn line(&mut self, bytes: &[u8]) -> Result<()> {
        let value: Value =
            serde_json::from_slice(bytes).map_err(|e| format!("malformed JSON ({e})"))?;
        let kind = string(&value, "type")?;
        if kind == "title" && self.session.is_none() && self.line == 1 {
            return Ok(());
        }
        if kind == "session" {
            if self.session.is_some() || !matches!(value["version"].as_u64(), Some(2 | 3)) {
                return Err(
                    "unsupported or repeated native session header (requires version 2 or 3)"
                        .into(),
                );
            }
            self.session = Some(string(&value, "id")?.to_owned());
            return Ok(());
        }
        if self.session.is_none() {
            return Err("entry precedes native session header".into());
        }
        let id = string(&value, "id")?.to_owned();
        let parent = match value.get("parentId") {
            Some(Value::Null) => None,
            Some(Value::String(parent)) if self.ids.contains(parent) => Some(parent.clone()),
            _ => return Err("entry has missing, forward, or invalid branch parent".into()),
        };
        if !self.ids.insert(id.clone()) {
            return Err("repeated native entry identity".into());
        }
        // Native model-usage work may append to a non-active branch; it is not
        // conversation progress and must not change the observed active leaf.
        // These envelope fields mark private Context operations, not composer
        // submissions. Preserve the branch link, but never turn the body into
        // public activity (even when an unexpected/partial marker is present).
        let private_context = value.get("contextOwnerSession").is_some() || value.get("contextOwnerTextHash").is_some();
        let mut entry_kind = match kind {
            "message" if private_context => EntryKind::PrivatePrompt,
            _ if private_context => EntryKind::Other,
            "message" => message_kind(value.get("message").ok_or("message has no payload")?)?,
            "custom" if value["customType"] == "user_todo_edit" => {
                todo_kind(&value["data"]["phases"], false)?
            }
            "custom_message" if value["attribution"] == "user" && value["display"] == true => {
                EntryKind::Prompt(prompt(&value, false)?)
            }
            "model_change"
                if value
                    .get("role")
                    .and_then(Value::as_str)
                    .is_none_or(|role| role == "default" || role == "fallback") =>
            {
                EntryKind::Model(string(&value, "model")?.into())
            }
            "reset_boundary" => EntryKind::Reset,
            _ => EntryKind::Other,
        };
        if let EntryKind::Prompt(prompt) = &mut entry_kind {
            resolve_images(&mut prompt.images, self.blobs.as_deref())?;
        }
        self.entries.push(Entry {
            children: if private_context { None } else { children::Evidence::parse(&value) },
            id,
            parent,
            created_at: match &entry_kind {
                EntryKind::Prompt(_) | EntryKind::Assistant { .. } => value["timestamp"].as_str().and_then(prompt_timestamp),
                _ => None,
            },
            kind: entry_kind,
            selects_leaf: kind != "model_usage",
        });
        Ok(())
    }
}

fn content(value: &Value) -> Result<(String, Vec<TaskImage>)> {
    if let Some(text) = value.as_str() {
        return Ok((text.into(), Vec::new()));
    }
    let parts = value
        .as_array()
        .ok_or("prompt content is not text or content blocks")?;
    let mut text = String::new();
    let mut images = Vec::new();
    for part in parts {
        match part["type"].as_str() {
            Some("text") => text.push_str(part["text"].as_str().ok_or("text block has no text")?),
            // Keep attachments separately without generating prompt annotations.
            Some("image") => images.push(TaskImage::deserialize(part).map_err(|e| e.to_string())?),
            _ => return Err("unsupported user prompt content block".into()),
        }
    }
    Ok((text, images))
}

fn resolve_images(images: &mut [TaskImage], blobs: Option<&Path>) -> Result<()> {
    if images.len() > MAX_TASK_IMAGES {
        return Err("Native prompt contains more than 20 images".into());
    }
    let mut blob_bytes = 0;
    for image in images.iter_mut() {
        let Some(hash) = image.data.strip_prefix("blob:sha256:") else {
            continue;
        };
        if hash.len() != 64
            || !hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err("Native image has an invalid content-addressed blob reference".into());
        }
        let directory = blobs.ok_or("Native image blob store is unavailable: session is outside the canonical sessions directory")?;
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join(hash))
            .map_err(|error| format!("Native image blob is unavailable: {error}"))?;
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file()
            || metadata.len() == 0
            || metadata.len() > MAX_TASK_IMAGE_BYTES as u64
        {
            return Err(
                "Native image blob must be a regular file of between 1 byte and 10 MiB".into(),
            );
        }
        blob_bytes += metadata.len() as usize;
        if blob_bytes > MAX_TASK_IMAGE_TOTAL_BYTES {
            return Err("Native image blobs exceed 32 MiB total".into());
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        (&mut file)
            .take(MAX_TASK_IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() as u64 != metadata.len() || format!("{:x}", Sha256::digest(&bytes)) != hash {
            return Err("Native image blob does not match its recorded SHA-256".into());
        }
        image.data = STANDARD.encode(bytes);
    }
    validate_task_images(images).map_err(|error| error.to_string())
}

// OMP persists entry timestamps with Date.toISOString(): UTC, not the poll time.
fn prompt_timestamp(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() != 24
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'.'
        || bytes[23] != b'Z'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, b)| matches!(i, 4 | 7 | 10 | 13 | 16 | 19 | 23) || b.is_ascii_digit())
    {
        return None;
    }
    let number = |start, end| value[start..end].parse::<i32>().ok();
    let mut date: libc::tm = unsafe { std::mem::zeroed() };
    date.tm_year = number(0, 4)? - 1900;
    date.tm_mon = number(5, 7)? - 1;
    date.tm_mday = number(8, 10)?;
    date.tm_hour = number(11, 13)?;
    date.tm_min = number(14, 16)?;
    date.tm_sec = number(17, 19)?;
    let original = (
        date.tm_year,
        date.tm_mon,
        date.tm_mday,
        date.tm_hour,
        date.tm_min,
        date.tm_sec,
    );
    let seconds = unsafe { libc::timegm(&mut date) };
    // timegm normalizes impossible dates; do not turn corrupt source data into a date.
    (original
        == (
            date.tm_year,
            date.tm_mon,
            date.tm_mday,
            date.tm_hour,
            date.tm_min,
            date.tm_sec,
        ))
        .then_some(
            seconds
                .checked_mul(1000)?
                .checked_add(i64::from(number(20, 23)?))?,
        )
}

fn prompt_title(created_at: Option<libc::time_t>, steering: bool) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let kind = if steering { "Steering" } else { "Prompt" };
    if let Some(seconds) = created_at {
        let mut date: libc::tm = unsafe { std::mem::zeroed() };
        if !unsafe { libc::localtime_r(&seconds, &mut date) }.is_null() {
            return format!(
                "OMP {kind} - {} {}, {:02}:{:02}",
                MONTHS[date.tm_mon as usize], date.tm_mday, date.tm_hour, date.tm_min,
            );
        }
    }
    format!("OMP {kind} - time unavailable")
}

pub(crate) fn managed_marker(text: &str) -> Option<(Uuid, Uuid)> {
    let marker = text
        .strip_prefix("[Trackr managed run ")?
        .split_once("]\n\n")?
        .0;
    let (run, task) = marker.split_once(" task ")?;
    Some((Uuid::parse_str(run).ok()?, Uuid::parse_str(task).ok()?))
}

fn prompt(message: &Value, steering: bool) -> Result<Prompt> {
    let (text, images) = content(message.get("content").ok_or("prompt has no content")?)?;
    Ok(Prompt {
        marker: managed_marker(&text),
        text,
        images,
        steering,
    })
}

fn todo_kind(phases: &Value, initializes: bool) -> Result<EntryKind> {
    let phases: Vec<crate::todos::NativeTodoPhase> = serde_json::from_value(phases.clone())
        .map_err(|error| format!("Invalid native todo state: {error}"))?;
    crate::todos::validate_native_phases(&phases).map_err(|error| error.to_string())?;
    Ok(EntryKind::Todo {
        phases: Arc::new(phases),
        initializes,
    })
}

fn message_kind(message: &Value) -> Result<EntryKind> {
    match string(message, "role")? {
        "user" if message["synthetic"] != true && message["attribution"] != "agent" => Ok(
            EntryKind::Prompt(prompt(message, message["steering"] == true)?),
        ),
        "developer" if message["userInitiated"] == true => {
            Ok(EntryKind::Prompt(prompt(message, false)?))
        }
        "custom" | "hookMessage"
            if message["attribution"] == "user" && message["display"] == true =>
        {
            Ok(EntryKind::Prompt(prompt(message, false)?))
        }
        "user" | "developer" => Ok(EntryKind::Continue),
        "toolResult"
            if message["toolName"] == "todo"
                && message["isError"] != true
                && message["details"]["storage"] == "session"
                && message["details"]["phases"].is_array() =>
        {
            todo_kind(
                &message["details"]["phases"],
                message["details"]["op"] == "init",
            )
        }
        "assistant" => {
            let parts = message["content"]
                .as_array()
                .ok_or("assistant content is not an array")?;
            let mut final_text = String::new();
            let mut final_phase = false;
            let mut nonterminal = false;
            for part in parts {
                match part["type"].as_str() {
                    Some("text") => {
                        let text = part["text"].as_str().ok_or("assistant text is invalid")?;
                        final_phase = part["textSignature"]
                            .as_str()
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                            .is_some_and(|signature| {
                                signature["v"] == 1
                                    && signature["id"].as_str().is_some_and(|id| !id.is_empty())
                                    && signature["phase"] == "final_answer"
                            });
                        if final_phase {
                            final_text.push_str(text);
                        }
                    }
                    Some("thinking" | "redactedThinking" | "fallback" | "anthropicServerTool") => {}
                    _ => nonterminal = true,
                }
            }
            // The installed Herdr adapter can briefly report idle during native
            // continuation. Text claims, stopReason alone, or idle never suffice.
            let evidence = match message["stopReason"].as_str() {
                Some("stop") if !nonterminal && final_phase && !final_text.trim().is_empty() => {
                    Evidence::Final(final_text)
                }
                Some("stop") if !nonterminal => Evidence::Stopped,
                Some("error" | "aborted" | "length")
                    if message.get("retryRecovery").is_none_or(Value::is_null) =>
                {
                    Evidence::Error(
                        message["errorMessage"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                format!(
                                    "Native assistant stopped: {}",
                                    message["stopReason"].as_str().unwrap_or("unknown")
                                )
                            }),
                    )
                }
                _ => Evidence::None,
            };
            let model = message["model"]
                .as_str()
                .map(|model| match message["provider"].as_str() {
                    Some(provider) => format!("{provider}/{model}"),
                    None => model.into(),
                });
            Ok(EntryKind::Assistant { evidence, model })
        }
        _ => Ok(EntryKind::Other),
    }
}

#[derive(Clone, Default)]
struct Branch<'a> {
    group: Arc<Vec<usize>>,
    // A branch is retained per journal entry. Share its evidence with the entry
    // instead of copying a potentially large final answer at every descendant.
    evidence: Option<&'a Evidence>,
    model: Option<&'a str>,
    todo: Option<ObservedTodo>,
    prompt_owner: Option<usize>,
    root_prompt: Option<usize>,
}

#[derive(Clone)]
struct ObservedTodo {
    owner: usize,
    generation: String,
    source_entry: String,
    phases: Arc<Vec<crate::todos::NativeTodoPhase>>,
}

struct ObservedPrompt<'a> {
    entry: &'a Entry,
    prompt: &'a Prompt,
    evidence: &'a Evidence,
    latest_assistant_ms: Option<i64>,
    model: Option<&'a str>,
    sealed: bool,
    managed: bool,
    todo: Option<ObservedTodo>,
    parent_prompt_id: Option<String>,
    active_branch: bool,
}

#[cfg(test)]
fn observations(
    journal: &Journal,
    report: &Report,
    managed: &HashSet<Uuid>,
) -> Result<Vec<NativeTaskObservation>> {
    observations_with_children(journal, report, managed, &children::Live::default())
}

fn observations_with_children(
    journal: &Journal,
    report: &Report,
    managed: &HashSet<Uuid>,
    live: &children::Live,
) -> Result<Vec<NativeTaskObservation>> {
    journal.valid()?;
    let session = journal
        .session
        .as_ref()
        .ok_or("Missing native session identity")?;
    // Parents precede children. Walk the selected leaf's ancestry backwards
    // without a second identity map; background model usage does not select it.
    let mut ancestor = journal
        .entries
        .iter()
        .rev()
        .find(|entry| entry.selects_leaf)
        .map(|entry| entry.id.as_str());
    let mut active_ancestry = vec![false; journal.entries.len()];
    for (entry, active) in journal.entries.iter().zip(&mut active_ancestry).rev() {
        if ancestor == Some(entry.id.as_str()) {
            *active = true;
            ancestor = entry.parent.as_deref();
        }
    }
    let mut branches: HashMap<&str, Branch<'_>> = HashMap::new();
    let mut prompts: Vec<ObservedPrompt<'_>> = Vec::new();
    let mut current = Arc::new(Vec::new());
    // Retain off-branch prompts as history, but only selected ancestry may
    // update evidence or checklists for prompts on the selected branch.
    for (entry, active) in journal.entries.iter().zip(active_ancestry) {
        let mut branch = entry
            .parent
            .as_deref()
            .and_then(|parent| branches.get(parent))
            .cloned()
            .unwrap_or_default();
        // A private operator turn closes a previous, already completed public
        // turn just like a new composer request. Its own replies have no owner
        // in the public observation graph.
        let seal = branch.evidence.is_some_and(Evidence::boundary) &&
            (matches!(&entry.kind, EntryKind::Prompt(p) if !p.steering) || matches!(entry.kind, EntryKind::PrivatePrompt));
        if seal {
            for &index in branch.group.iter() {
                if active || !prompts[index].active_branch { prompts[index].sealed = true; }
            }
        }
        match &entry.kind {
            EntryKind::Prompt(prompt) => {
                let excluded = prompt
                    .marker
                    .is_some_and(|(_, task)| managed.contains(&task));
                if seal { branch.group = Arc::new(Vec::new()); }
                // Return managed IDs for durable exclusion, not as Task rows.
                let index = prompts.len();
                let parent_prompt_id = if prompt.steering {
                    branch
                        .root_prompt
                        .map(|owner| prompts[owner].entry.id.clone())
                } else {
                    None
                };
                prompts.push(ObservedPrompt {
                    entry,
                    prompt,
                    evidence: &Evidence::None,
                    latest_assistant_ms: None,
                    model: branch.model,
                    sealed: false,
                    managed: excluded,
                    parent_prompt_id,
                    todo: None,
                    active_branch: active,
                });
                if !prompt.steering {
                    branch.root_prompt = Some(index);
                }
                branch.prompt_owner = (!excluded).then_some(index);
                if excluded {
                    branch.todo = None;
                }
                if !excluded {
                    Arc::make_mut(&mut branch.group).push(index);
                }
                branch.evidence = None;
                for index in branch.group.iter() {
                    if active || !prompts[*index].active_branch {
                        prompts[*index].evidence = &Evidence::None;
                    }
                }
            }
            EntryKind::Assistant { evidence, model } => {
                if model.is_some() {
                    branch.model = model.as_deref();
                }
                branch.evidence = Some(evidence);
                for index in branch.group.iter() {
                    if active || !prompts[*index].active_branch {
                        prompts[*index].evidence = evidence;
                        prompts[*index].latest_assistant_ms = entry.created_at;
                        prompts[*index].model = branch.model;
                        prompts[*index].sealed = false;
                    }
                }
            }
            EntryKind::Model(model) => branch.model = Some(model.as_str()),
            EntryKind::Todo {
                phases,
                initializes,
            } => {
                let previous = branch.todo.as_ref().filter(|_| !initializes);
                let owner = previous.map(|todo| todo.owner).or(branch.prompt_owner);
                if let Some(owner) = owner {
                    let todo = ObservedTodo {
                        owner,
                        generation: previous
                            .map_or_else(|| entry.id.clone(), |todo| todo.generation.clone()),
                        source_entry: entry.id.clone(),
                        phases: phases.clone(),
                    };
                    if active || !prompts[owner].active_branch {
                        prompts[owner].todo = Some(todo.clone());
                    }
                    branch.todo = Some(todo);
                }
            }
            EntryKind::Continue => {
                branch.evidence = None;
                for index in branch.group.iter() {
                    if active || !prompts[*index].active_branch {
                        prompts[*index].evidence = &Evidence::None;
                    }
                }
            }
            EntryKind::Reset | EntryKind::PrivatePrompt => {
                branch.group = Arc::new(Vec::new());
                branch.evidence = None;
                branch.todo = None;
                branch.prompt_owner = None;
                branch.root_prompt = None;
            }
            EntryKind::Other => {}
        }
        if entry.selects_leaf {
            current = branch.group.clone();
        }
        branches.insert(&entry.id, branch);
    }
    let current: HashSet<_> = current.iter().copied().collect();
    let partial = !journal.partial.is_empty();
    let mut child_rows = children::project(journal, live);
    Ok(prompts.into_iter().enumerate().map(|(index, prompt)| {
        let is_current = current.contains(&index);
        let mut activity = if is_current { report.activity } else { NativeTaskActivity::Offline };
        let mut execution_state = ExecutionState::Idle;
        let mut execution_error = None;
        let mut execution_output = None;
        let mut diagnostic = None;
        let terminal_allowed = report.activity != NativeTaskActivity::Offline && !partial
            && (is_current && report.activity == NativeTaskActivity::Idle || !is_current && prompt.sealed);
        if terminal_allowed {
            match prompt.evidence {
                Evidence::Final(output) => { execution_state = ExecutionState::Succeeded; execution_output = Some(output.clone()); activity = NativeTaskActivity::Idle; }
                Evidence::Error(error) => { execution_state = ExecutionState::Failed; execution_error = Some(error.clone()); activity = NativeTaskActivity::Idle; }
                Evidence::Stopped | Evidence::None => {}
            }
        }
        if is_current && report.activity == NativeTaskActivity::Working { execution_state = ExecutionState::Running; }
        if is_current && report.activity == NativeTaskActivity::Blocked { diagnostic = Some("Native OMP is blocked. Trackr can't confirm a final result.".into()); }
        if partial { diagnostic = Some("The last line of the native journal is incomplete. Trackr can't confirm a final result yet.".into()); }
        if activity == NativeTaskActivity::Offline {
            diagnostic = Some(if is_current { "Trackr can't verify the native agent's activity or final result." }
                else { "This prompt isn't part of the latest saved turn group. Trackr can't verify when the next turn started." }.into());
        } else if execution_state == ExecutionState::Idle && diagnostic.is_none() {
            diagnostic = Some("No final response from the native assistant is available.".into());
        }
        NativeTaskObservation {
            source: NativeTaskSource {
                occupancy_id: report.occupancy_id,
                agent_deleted: false,
                endpoint: report.key.endpoint.clone(), workspace_durable_id: report.key.workspace,
                session_id: session.clone(), prompt_id: prompt.entry.id.clone(),
                session_file: report.key.path.to_string_lossy().into_owned(), agent_id: report.pane.clone(),
                tab_id: report.tab.clone(), agent_name: report.name.clone(), activity, diagnostic,
                steering: prompt.prompt.steering,
                parent_prompt_id: prompt.parent_prompt_id,
                todo: prompt.todo.map(|todo| NativeTaskTodo {
                    generation_id: todo.generation,
                    source_entry_id: todo.source_entry,
                    phases: todo.phases.as_ref().clone(),
                }),
            },
            title: prompt_title(prompt.entry.created_at.map(|time| time.div_euclid(1000)), prompt.prompt.steering), description: Some(prompt.prompt.text.clone()), model: prompt.model.map(str::to_owned),
            images: prompt.prompt.images.clone(),
            subagents: child_rows.remove(prompt.entry.id.as_str()).unwrap_or_default(),
            // The column tracks whether this observed turn ended, not whether it succeeded.
            status: match execution_state {
                ExecutionState::Succeeded | ExecutionState::Failed => Status::Done,
                ExecutionState::Idle | ExecutionState::Running => Status::Doing,
            },
            execution_state, execution_error, execution_output, current: is_current,
            managed: prompt.managed,
            publish: true, created_at_ms: prompt.entry.created_at,
            elapsed_ms: prompt.latest_assistant_ms.zip(prompt.entry.created_at)
                .and_then(|(end, start)| end.checked_sub(start)?.try_into().ok()),
            #[cfg(test)]
            server_incarnation: report.incarnation.clone(),
            #[cfg(test)]
            binding_revision: report.binding_revision,
        }
    }).collect())
}

fn managed_tasks(database: &Path, report: &Report, session: &str) -> Result<HashSet<Uuid>> {
    let db = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    db.busy_timeout(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    // A marker alone is untrusted text. Require its executor-recorded source and
    // exact root runtime/session witness. Operation-local evaluators have no
    // persisted task row. Ordinary typed prompts in managed roots remain visible.
    let mut statement = db
        .prepare(
            "SELECT task_id FROM (
                 SELECT p.task_id,r.evidence FROM project_session_provenance p
                 JOIN project_managed_runtimes r ON r.project_id=p.project_id AND r.slot_key=p.slot_key
                 WHERE p.project_id=?1 AND p.endpoint=?2 AND p.incarnation=?3 AND p.workspace_id=?4
                 UNION ALL SELECT task_id,evidence FROM project_managed_prompt_sources WHERE project_id=?1
             )
         WHERE json_extract(evidence,'$.identity.endpoint')=?2
         AND json_extract(evidence,'$.identity.incarnation')=?3
         AND json_extract(evidence,'$.workspace')=?4
         AND json_extract(evidence,'$.pane')=?5 AND json_extract(evidence,'$.tab')=?6
         AND json_extract(evidence,'$.session')=?7
         AND coalesce(json_extract(evidence,'$.identity.workspace_durable_id'),?8)=?8
         AND coalesce(json_extract(evidence,'$.session_file'),?9)=?9",
        )
        .map_err(|e| e.to_string())?;
    let rows = statement
        .query_map(
            params![
                report.key.project.to_string(),
                report.key.endpoint,
                report.incarnation,
                report.workspace_id,
                report.pane,
                report.tab,
                session,
                report.key.workspace.to_string(),
                report.key.path.to_str(),
            ],
            |row| row.get::<_, String>(0),
        )
        .map_err(|e| e.to_string())?;
    rows.map(|row| Uuid::parse_str(&row.map_err(|e| e.to_string())?).map_err(|e| e.to_string()))
        .collect()
}

#[derive(Default)]
struct WatchState {
    extension_state: Option<PathBuf>,
    caches: HashMap<FileKey, JournalCache>,
}
struct Batch {
    report: Report,
    stamp: Stamp,
    session: NativeSessionKey,
    observations: Vec<NativeTaskObservation>,
}

impl WatchState {
    fn read(&mut self, database: &Path, reports: Vec<Report>) -> (Vec<Batch>, Vec<SourceFailure>) {
        let retained: HashSet<_> = reports.iter().map(|report| report.key.clone()).collect();
        self.caches.retain(|key, _| retained.contains(key));
        let mut batches = Vec::new();
        let mut errors = Vec::new();
        let mut identities = HashSet::new();
        for report in reports {
            let result: Result<Batch> = (|| {
                let cache = self.caches.entry(report.key.clone()).or_default();
                let stamp = cache.refresh(&report.key.path)?;
                // A partial tail might be a new user prompt. Do not let the
                // durable bootstrap ledger mistake the previous turn for it.
                if !cache.journal.partial.is_empty() {
                    return Err("The last line of the native journal is incomplete. Waiting for a complete snapshot.".into());
                }
                let session_id = cache
                    .journal
                    .session
                    .as_deref()
                    .ok_or("Missing session identity")?;
                let session = NativeSessionKey {
                    project_id: report.key.project,
                    endpoint: report.key.endpoint.clone(),
                    workspace_durable_id: report.key.workspace,
                    session_id: session_id.into(),
                };
                if !identities.insert(session.clone()) {
                    return Err(
                        "Multiple journal paths claim the same native session identity".into(),
                    );
                }
                let managed = managed_tasks(database, &report, session_id)?;
                if let Some(path) = &self.extension_state {
                    cache.children.refresh(path, &report, session_id)?;
                }
                let observations = observations_with_children(&cache.journal, &report, &managed, &cache.children)?;
                Ok(Batch {
                    report: report.clone(),
                    stamp,
                    session,
                    observations,
                })
            })();
            match result {
                Ok(batch) => batches.push(batch),
                Err(diagnostic) => errors.push(SourceFailure {
                    key: report.key,
                    diagnostic,
                }),
            }
        }
        // If a second path claimed an identity, discard both, rather than letting
        // physical iteration order decide which root gets attributed.
        let mut counts = HashMap::new();
        for cache in self.caches.iter() {
            if let Some(session) = &cache.1.journal.session {
                *counts
                    .entry((
                        cache.0.project,
                        cache.0.endpoint.as_str(),
                        cache.0.workspace,
                        session.as_str(),
                    ))
                    .or_insert(0) += 1;
            }
        }
        batches.retain(|batch| {
            counts.get(&(
                batch.session.project_id,
                batch.session.endpoint.as_str(),
                batch.session.workspace_durable_id,
                batch.session.session_id.as_str(),
            )) == Some(&1)
        });
        (batches, errors)
    }

    // A growing journal between the two Herdr snapshots is routine during a
    // live turn. Use the second snapshot as a new starting witness, once.
    // Re-read the complete set so duplicate session IDs are still detected.
    async fn confirm<F: Future<Output = Result<Vec<Report>>> + Send>(
        &mut self,
        database: &Path,
        batches: Vec<Batch>,
        errors: Vec<SourceFailure>,
        mut snapshot: impl FnMut() -> F,
    ) -> Result<(Vec<Batch>, Vec<SourceFailure>, Vec<Report>)> {
        let confirmed = snapshot().await?;
        let database = database.to_owned();
        let mut state = std::mem::take(self);
        let (returned, prepared, reports) = tokio::task::spawn_blocking(move || {
            let grew = batches.iter().any(|batch| {
                confirmed.contains(&batch.report)
                    && std::fs::metadata(&batch.report.key.path).is_ok_and(|file| {
                        file.dev() == batch.stamp.device
                            && file.ino() == batch.stamp.inode
                            && file.len() > batch.stamp.length
                    })
            });
            if grew {
                drop((batches, errors));
                let fresh = state.read(&database, confirmed);
                (state, fresh, None)
            } else {
                (state, (batches, errors), Some(confirmed))
            }
        })
        .await
        .map_err(|e| e.to_string())?;
        *self = returned;
        let (batches, errors) = prepared;
        let confirmed = match reports {
            Some(original) => original,
            None => snapshot().await?,
        };
        Ok((batches, errors, confirmed))
    }
}

fn commit(
    database: &Path,
    endpoint: Option<&str>,
    batches: Vec<Batch>,
    confirmed: &[Report],
    mut errors: Vec<SourceFailure>,
) -> Result<Option<String>> {
    let mut active = Vec::new();
    for batch in batches {
        // The same Herdr pane/path pair can survive a prune or atomic journal
        // replacement during the confirmation request. Never publish that old
        // snapshot (or make its bootstrap decision durable).
        if !confirmed.contains(&batch.report)
            || !std::fs::metadata(&batch.report.key.path)
                .is_ok_and(|metadata| Stamp::from(&metadata) == batch.stamp)
        {
            errors.push(SourceFailure {
                key: batch.report.key,
                diagnostic: "The native source changed while Trackr was reading its journal. Waiting for a consistent update.".into(),
            });
            continue;
        }
        match store::upsert_native_session(
            database,
            &batch.session,
            &batch.report.incarnation,
            batch.report.binding_revision,
            &batch.observations,
        ) {
            Ok(()) => active.push(batch.session),
            Err(error) => errors.push(SourceFailure {
                key: batch.report.key,
                diagnostic: error.to_string(),
            }),
        }
    }
    store::mark_native_observations_offline(
        database,
        endpoint,
        &active,
        "Trackr can no longer verify the native source. The outcome is unknown.",
        &errors,
    )
    .map_err(|e| e.to_string())?;
    Ok((!errors.is_empty()).then(|| {
        errors
            .iter()
            .take(4)
            .map(|failure| format!("{}: {}", failure.key.path.display(), failure.diagnostic))
            .collect::<Vec<_>>()
            .join("; ")
    }))
}

/// Observe existing native sessions immediately, then poll without holding an
/// async worker on SQLite or journal IO. This never provisions, adopts, sends,
/// cancels, or reloads anything in Herdr or OMP.
pub(crate) async fn watch(database: PathBuf, herdr: Herdr, extension_state: Option<PathBuf>) {
    let sources = match herdr.sources() {
        Ok(sources) => sources,
        Err(e) => { eprintln!("Native prompt observation disabled: {e}"); return; }
    };
    futures_util::future::join_all(sources.into_iter().map(|source|
        watch_source(database.clone(), source, extension_state.clone()))).await;
}

async fn watch_source(database: PathBuf, herdr: Herdr, extension_state: Option<PathBuf>) {
    let mut state = WatchState { extension_state: extension_state.clone(), ..WatchState::default() };
    let mut previous_error = None;
    loop {
        let read_database = database.clone();
        let result = async {
            let mut connection = herdr
                .binding_connection()
                .await
                .map_err(|e| e.to_string())?;
            let first = connection
                .request("session.snapshot", json!({}))
                .await
                .map_err(|e| e.to_string())?;
            let endpoint = connection.endpoint.clone();
            let incarnation = connection.incarnation.clone();
            let moved = std::mem::take(&mut state);
            let (returned, prepared) = tokio::task::spawn_blocking(move || {
                let mut state = moved;
                let result: Result<_> = (|| {
                    let projects = store::projects(&read_database)
                        .map_err(|e| e.to_string())?
                        .0;
                    let reports = discover(&first, &endpoint, &incarnation, &projects)?;
                    let (batches, errors) = state.read(&read_database, reports);
                    Ok((projects, batches, errors))
                })();
                (state, result)
            })
            .await
            .map_err(|e| e.to_string())?;
            state = returned;
            let (projects, batches, errors) = prepared?;
            // Herdr closes one-shot sockets. Every confirmation must prove
            // the same endpoint and incarnation, including after an append.
            let pinned = herdr.pinned(connection.endpoint, connection.incarnation);
            let (mut batches, errors, confirmed) = state
                .confirm(&database, batches, errors, || async {
                    let mut peer = pinned.binding_connection().await.map_err(|e| e.to_string())?;
                    let snapshot = peer.request("session.snapshot", json!({}))
                        .await.map_err(|e| e.to_string())?;
                    discover(&snapshot, &peer.endpoint, &peer.incarnation, &projects)
                })
                .await?;
            if let Some(path) = extension_state.as_ref() {
                let since = crate::install::native_observations_since(path).map_err(|error| {
                    format!("Invalid Trackr extension state {}: {error}; use extension enable|disable to repair it", path.display())
                })?;
                for batch in &mut batches {
                    for observation in &mut batch.observations {
                        observation.publish = since.is_some_and(|since| since == 0 ||
                            observation.created_at_ms.is_some_and(|created|
                                created >= 0 && created as u128 > since));
                    }
                }
            }
            let commit_database = database.clone();
            let scope = herdr.configured_endpoint().map(str::to_owned);
            tokio::task::spawn_blocking(move || {
                commit(&commit_database, scope.as_deref(), batches, &confirmed, errors)
            })
            .await
            .map_err(|e| e.to_string())?
        }
        .await;
        let diagnostic = match result {
            Err(error) => {
                // A disconnected/invalid snapshot cannot prove success or failure.
                let offline_database = database.clone();
                let diagnostic = error.clone();
                let scope = herdr.configured_endpoint().map(str::to_owned);
                let marked = tokio::task::spawn_blocking(move || {
                    store::mark_native_observations_offline(
                        &offline_database,
                        scope.as_deref(),
                        &[],
                        &diagnostic,
                        &[],
                    )
                })
                .await;
                Some(match marked {
                    Ok(Ok(())) => error,
                    Ok(Err(mark)) => format!("{error}; could not persist offline state: {mark}"),
                    Err(mark) => format!("{error}; offline worker failed: {mark}"),
                })
            }
            Ok(diagnostic) => diagnostic,
        };
        if diagnostic != previous_error
            && let Some(error) = &diagnostic
        {
            eprintln!("Native prompt observation: {error}");
        }
        previous_error = diagnostic;
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn report(activity: NativeTaskActivity) -> Report {
        Report {
            key: FileKey {
                project: Uuid::from_u128(1),
                endpoint: "/native/socket".into(),
                workspace: Uuid::from_u128(2),
                path: "/reported/session.jsonl".into(),
            },
            incarnation: "boot:42:7".into(),
            binding_revision: 4,
            workspace_id: "workspace:1".into(),
            pane: "pane:1".into(),
            occupancy_id: None,
            terminal: "terminal:1".into(),
            tab: "tab:1".into(),
            name: "Native root".into(),
            activity,
            state_sequence: 3,
        }
    }

    fn header(session: &str) -> Value {
        json!({"type":"session","version":3,"id":session,"cwd":"/not-a-project-binding"})
    }
    fn message(id: &str, parent: Option<&str>, message: Value) -> Value {
        json!({"type":"message","id":id,"parentId":parent,"message":message})
    }
    fn user(id: &str, parent: Option<&str>, text: &str) -> Value {
        message(
            id,
            parent,
            json!({"role":"user","content":text,"attribution":"user"}),
        )
    }
    fn answer(id: &str, parent: &str, text: &str) -> Value {
        message(
            id,
            Some(parent),
            json!({"role":"assistant","stopReason":"stop",
            "content":[{"type":"text","text":text,
                "textSignature":json!({"v":1,"id":id,"phase":"final_answer"}).to_string()}],
            "provider":"provider","model":"model"}),
        )
    }
    fn encoded(entries: &[Value]) -> Vec<u8> {
        entries
            .iter()
            .flat_map(|entry| {
                let mut bytes = serde_json::to_vec(entry).unwrap();
                bytes.push(b'\n');
                bytes
            })
            .collect()
    }
    fn journal(entries: &[Value]) -> Journal {
        let mut journal = Journal::default();
        journal.push(&encoded(entries));
        journal.valid().unwrap();
        journal
    }
    #[test]
    fn child_results_stay_on_dispatch_branch_and_original_root() {
        let dispatch = |id: &str, parent: &str, call: &str| message(id, Some(parent), json!({
            "role":"assistant", "content":[{"type":"toolCall","name":"task","id":call,"arguments":{"tasks":[{"name":"Unproven"}]}}]
        }));
        let launched = |id: &str, parent: &str, call: &str, name: &str| message(id, Some(parent), json!({
            "role":"toolResult","toolName":"task","toolCallId":call,"details":{"results":[],
            "progress":[{"id":name,"agent":"sonic","assignment":"Read the file","status":"pending"}]}
        }));
        let rows = observe(&journal(&[
            header("child-session"), user("root", None, "Delegate"),
            dispatch("call", "root", "dispatch"),
            launched("launch", "call", "dispatch", "LeftProbe"),
            dispatch("fork-call","launch","fork"), launched("fork-result","fork-call","fork","NotSelected"),
            user("later",Some("launch"), "Another request"),
            launched("foreign","later","missing","Forged"),
            message("wait-call", Some("foreign"), json!({"role":"assistant","content":[{"type":"toolCall","name":"wait","id":"waiting"}]})),
            message("wait-result",Some("wait-call"),json!({"role":"toolResult","toolName":"wait","toolCallId":"waiting",
                "details":{"op":"wait","jobs":[{"id":"LeftProbe","agentUrlId":"LeftProbe","type":"task","status":"completed","resultText":"101/L2"},
                {"id":"LeftProbe-2","agentUrlId":"LeftProbe","type":"task","status":"failed","resultText":"Follow-up, not the initial job"}]}})),
        ]), NativeTaskActivity::Idle);
        assert_eq!(rows[0].subagents.len(), 1);
        let child = &rows[0].subagents[0];
        assert_eq!(child.id, "LeftProbe");
        assert_eq!(child.status, crate::types::SubagentStatus::Completed);
        assert_eq!(child.result.as_deref(), Some("101/L2"));
        assert!(rows[1].subagents.is_empty());
    }

    fn observe(journal: &Journal, activity: NativeTaskActivity) -> Vec<NativeTaskObservation> {
        observations(journal, &report(activity), &HashSet::new()).unwrap()
    }

    #[test]
    fn invalid_native_images_fail_projection_instead_of_disappearing() {
        let mut journal = Journal::default();
        journal.push(&encoded(&[
            header("session"),
            message(
                "prompt",
                None,
                json!({"role":"user","content":[
                    {"type":"text","text":"Keep my attachment"},
                    {"type":"image","data":"invalid base64","mimeType":"image/png"}
                ]}),
            ),
        ]));
        assert!(
            observations(
                &journal,
                &report(NativeTaskActivity::Working),
                &HashSet::new()
            )
            .is_err()
        );
    }

    #[test]
    fn canonical_image_blobs_are_verified_and_retained_for_native_replay() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions/project");
        let blobs = directory.path().join("blobs");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&blobs).unwrap();
        let path = sessions.join("source.jsonl");
        let bytes = b"native image bytes";
        let hash = format!("{:x}", Sha256::digest(bytes));
        let entries = |reference: String| {
            encoded(&[
                header("session"),
                message(
                    "prompt",
                    None,
                    json!({"role":"user","content":[
                        {"type":"image","data":reference,"mimeType":"image/webp"}
                    ]}),
                ),
            ])
        };
        std::fs::write(&path, entries(format!("blob:sha256:{hash}"))).unwrap();
        let mut cache = JournalCache::default();
        assert!(
            cache.refresh(&path).is_err(),
            "missing blobs cannot become empty attachments"
        );
        std::fs::write(blobs.join(&hash), bytes).unwrap();
        cache.refresh(&path).unwrap();
        let observed = observe(&cache.journal, NativeTaskActivity::Idle);
        assert_eq!(
            observed[0].images,
            vec![TaskImage {
                kind: "image".into(),
                data: STANDARD.encode(bytes),
                mime_type: "image/webp".into(),
            }]
        );
        std::fs::write(blobs.join(&hash), b"corrupt image bytes").unwrap();
        assert!(JournalCache::default().refresh(&path).is_err());
        std::fs::write(&path, entries("blob:sha256:../outside".into())).unwrap();
        assert!(JournalCache::default().refresh(&path).is_err());
    }

    fn todo_result(id: &str, parent: &str, op: &str, phases: Value) -> Value {
        message(
            id,
            Some(parent),
            json!({
                "role":"toolResult","toolName":"todo","isError":false,
                "details":{"op":op,"storage":"session","phases":phases},
                "content":[{"type":"text","text":"Presentation text is not state evidence."}]
            }),
        )
    }

    #[test]
    fn native_checklist_tracks_exact_prompt_generation_and_committed_statuses() {
        let initial = json!([{"name":"Inspect","tasks":[
            {"content":"Keep exact\nnative item","status":"in_progress"},
            {"content":"Check another item","status":"pending"}
        ]}]);
        let mut completed = initial.clone();
        completed[0]["tasks"][0]["status"] = json!("completed");
        completed[0]["tasks"][1]["status"] = json!("blocked");
        completed[0]["tasks"][1]["blocker"] = json!("Await external evidence");
        let entries = [
            header("native-todos"),
            user("owner", None, "Inspect without changing files"),
            todo_result("init", "owner", "init", initial.clone()),
            message(
                "steer",
                Some("init"),
                json!({
                    "role":"user","content":"Also retain the blocker","steering":true
                }),
            ),
            todo_result("updated", "steer", "block", completed.clone()),
            answer("final", "updated", "Observed"),
            user("next", Some("final"), "Start a different request"),
        ];
        let mut source = journal(&entries);
        let rows = observe(&source, NativeTaskActivity::Working);
        let todo = rows[0].source.todo.as_ref().unwrap();
        assert_eq!(todo.generation_id, "init");
        assert_eq!(todo.source_entry_id, "updated");
        assert_eq!(serde_json::to_value(&todo.phases).unwrap(), completed);
        assert!(
            rows[1].source.todo.is_none(),
            "steering cannot steal a generation"
        );
        assert!(
            rows[2].source.todo.is_none(),
            "next prompt cannot inherit session state"
        );
        source.push(&encoded(&[todo_result(
            "new-init", "next", "init", initial,
        )]));
        let rows = observe(&source, NativeTaskActivity::Working);
        assert_eq!(
            rows[0].source.todo.as_ref().unwrap().source_entry_id,
            "updated"
        );
        assert_eq!(
            rows[2].source.todo.as_ref().unwrap().generation_id,
            "new-init"
        );
        source.push(&encoded(&[todo_result(
            "removed",
            "new-init",
            "rm",
            json!([]),
        )]));
        let rows = observe(&source, NativeTaskActivity::Working);
        assert!(rows[2].source.todo.as_ref().unwrap().phases.is_empty());
        assert_eq!(rows[0].source.todo.as_ref().unwrap().phases.len(), 1);
    }

    #[test]
    fn native_checklist_uses_active_branch_and_ignores_failed_or_memory_results() {
        let phases = json!([{"name":"Plan","tasks":[{"content":"A","status":"pending"}]}]);
        let mut done = phases.clone();
        done[0]["tasks"][0]["status"] = json!("completed");
        let mut failed = todo_result("failed", "back", "init", done.clone());
        failed["message"]["isError"] = json!(true);
        let mut memory = todo_result("memory", "failed", "init", done.clone());
        memory["message"]["details"]["storage"] = json!("memory");
        let entries = [
            header("branch-todos"),
            user("owner", None, "Native request"),
            todo_result("init", "owner", "init", phases.clone()),
            todo_result("fork-done", "init", "done", done),
            message(
                "back",
                Some("init"),
                json!({"role":"developer","content":"Continue"}),
            ),
            failed,
            memory,
        ];
        let rows = observe(&journal(&entries), NativeTaskActivity::Working);
        let todo = rows[0].source.todo.as_ref().unwrap();
        assert_eq!(todo.source_entry_id, "init");
        assert_eq!(serde_json::to_value(&todo.phases).unwrap(), phases);
        let restored_without_list = journal(&[
            entries[0].clone(),
            entries[1].clone(),
            entries[2].clone(),
            message(
                "no-list",
                Some("owner"),
                json!({"role":"developer","content":"Other branch"}),
            ),
        ]);
        assert!(
            observe(&restored_without_list, NativeTaskActivity::Working)[0]
                .source
                .todo
                .is_none()
        );
    }

    #[test]
    fn prompt_title_keeps_creation_time_across_completion_and_journal_replay() {
        let mut first = user("p", None, "Same text");
        first["timestamp"] = json!("2026-11-04T19:32:00.123Z");
        let mut completed = answer("a", "p", "Done");
        completed["timestamp"] = json!("2026-11-05T20:45:00.000Z");
        let mut next = user("next", Some("a"), "Same text");
        next["timestamp"] = json!("2026-11-05T20:46:00.000Z");
        let mut source = journal(&[header("s"), first.clone()]);
        let original = observe(&source, NativeTaskActivity::Working).remove(0);
        assert_ne!(original.title, prompt_title(None, false));
        assert_eq!(original.created_at_ms.unwrap() % 1000, 123);
        assert_eq!(original.elapsed_ms, None);
        source.push(&encoded(&[completed.clone(), next.clone()]));
        let later = observe(&source, NativeTaskActivity::Idle);
        assert_eq!(later[0].title, original.title);
        assert_eq!(later[0].created_at_ms, original.created_at_ms);
        assert_eq!(later[0].elapsed_ms, Some(90_779_877));
        assert_eq!(later[0].execution_state, ExecutionState::Succeeded);
        assert_ne!(later[1].title, original.title);
        let replayed = observe(
            &journal(&[header("s"), first, completed, next]),
            NativeTaskActivity::Idle,
        );
        assert_eq!(replayed[0].title, original.title);
        assert_eq!(replayed[0].elapsed_ms, later[0].elapsed_ms);
        assert_eq!(replayed[1].title, later[1].title);
    }

    #[test]
    fn invalid_creation_dates_remain_unknown_without_hiding_the_prompt() {
        for timestamp in [
            Value::Null,
            json!("2026-02-29T19:32:00.000Z"),
            json!("2026-11-04T24:00:00.000Z"),
            json!("2026-11-04T19:32:00.000"),
            json!("2026-11-04T19:32:00.000+00:00"),
            json!("not a timestamp"),
        ] {
            let mut entry = user("p", None, "Retain this prompt");
            entry["timestamp"] = timestamp;
            let rows = observe(&journal(&[header("s"), entry]), NativeTaskActivity::Working);
            assert_eq!(rows[0].title, prompt_title(None, false));
            assert_eq!(rows[0].description.as_deref(), Some("Retain this prompt"));
            assert_eq!(rows[0].execution_state, ExecutionState::Running);
        }
        assert!(prompt_timestamp("2024-02-29T19:32:00.000Z").is_some());
    }

    #[test]
    fn steering_keeps_exact_content_and_branch_local_parent_identity() {
        let steer = |id, parent, text| {
            message(
                id,
                Some(parent),
                json!({"role":"user","attribution":"user","steering":true,"content":text}),
            )
        };
        let rows = observe(
            &journal(&[
                header("steering-session"),
                user("first", None, "Original request"),
                steer("steer-one", "first", "  Keep exact\nsteering text  "),
                message(
                    "agent-note",
                    Some("steer-one"),
                    json!({"role":"user","attribution":"agent","steering":true,"content":"Not human steering"}),
                ),
                steer("steer-two", "agent-note", "Second instruction"),
                answer("done", "steer-two", "Addressed"),
                user("next", Some("done"), "A new request"),
                steer("next-steer", "next", "New request instruction"),
                // An inactive fork's latest prompt cannot become this message's parent.
                steer(
                    "earlier-branch-steer",
                    "steer-one",
                    "Original request instruction",
                ),
            ]),
            NativeTaskActivity::Working,
        );
        let identities: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.source.prompt_id.as_str(),
                    row.source.steering,
                    row.source.parent_prompt_id.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            identities,
            [
                ("first", false, None),
                ("steer-one", true, Some("first")),
                ("steer-two", true, Some("first")),
                ("next", false, None),
                ("next-steer", true, Some("next")),
                ("earlier-branch-steer", true, Some("first")),
            ]
        );
        assert_eq!(
            rows[1].description.as_deref(),
            Some("  Keep exact\nsteering text  ")
        );
        assert_eq!(rows[1].title, prompt_title(None, true));
        assert_eq!(rows[0].title, prompt_title(None, false));
    }

    #[test]
    fn human_steering_remains_visible_with_an_excluded_managed_parent() {
        let task = Uuid::new_v4();
        let root = format!(
            "[Trackr managed run {} task {task}]\n\nManaged request",
            Uuid::new_v4()
        );
        let journal = journal(&[
            header("managed-steering"),
            user("managed-parent", None, &root),
            message(
                "human-steer",
                Some("managed-parent"),
                json!({"role":"user","attribution":"user","steering":true,"content":"Additional human instruction"}),
            ),
        ]);
        let rows = observations(
            &journal,
            &report(NativeTaskActivity::Working),
            &HashSet::from([task]),
        )
        .unwrap();
        assert!(rows[0].managed);
        assert!(!rows[1].managed);
        assert!(rows[1].current);
        assert!(rows[1].source.steering);
        assert_eq!(
            rows[1].source.parent_prompt_id.as_deref(),
            Some("managed-parent")
        );
    }

    #[test]
    fn bootstrap_only_marks_latest_prompt_and_steering_group_current() {
        let mut journal = journal(&[
            header("session-a"),
            user("old", None, "Earlier request"),
            answer("old-final", "old", "Earlier answer"),
            user("new", Some("old-final"), "Current request"),
            message(
                "steer",
                Some("new"),
                json!({"role":"user","steering":true,"content":"Also do this"}),
            ),
        ]);
        let working = observe(&journal, NativeTaskActivity::Working);
        assert_eq!(
            working
                .iter()
                .filter(|row| row.current)
                .map(|row| row.source.prompt_id.as_str())
                .collect::<Vec<_>>(),
            ["new", "steer"]
        );
        assert_eq!(
            working[0].execution_output.as_deref(),
            Some("Earlier answer")
        );
        assert_eq!(working[1].execution_state, ExecutionState::Running);
        journal.push(&encoded(&[answer(
            "final",
            "steer",
            "Both requests addressed",
        )]));
        let idle = observe(&journal, NativeTaskActivity::Idle);
        assert_eq!(
            idle[1].execution_output.as_deref(),
            Some("Both requests addressed")
        );
        assert_eq!(idle[2].execution_state, ExecutionState::Succeeded);
        assert_ne!(idle[1].source.prompt_id, idle[2].source.prompt_id);
    }

    #[test]
    fn current_final_requires_online_idle_not_working_blocked_or_disconnect() {
        let journal = journal(&[
            header("s"),
            user("p", None, "Do work"),
            answer("a", "p", "Done"),
        ]);
        let working = observe(&journal, NativeTaskActivity::Working);
        assert_eq!(working[0].execution_state, ExecutionState::Running);
        assert!(working[0].execution_output.is_none());
        let blocked = observe(&journal, NativeTaskActivity::Blocked);
        assert_eq!(blocked[0].status, Status::Doing);
        assert_eq!(blocked[0].execution_state, ExecutionState::Idle);
        let offline = observe(&journal, NativeTaskActivity::Offline);
        assert_eq!(offline[0].execution_state, ExecutionState::Idle);
        assert!(offline[0].execution_output.is_none());
        let idle = observe(&journal, NativeTaskActivity::Idle);
        assert_eq!(idle[0].status, Status::Done);
        assert_eq!(idle[0].execution_output.as_deref(), Some("Done"));
    }

    #[test]
    fn tool_calls_commentary_compaction_and_idle_do_not_fabricate_completion() {
        let mut journal = journal(&[header("s"), user("p", None, "Do work")]);
        assert_eq!(
            observe(&journal, NativeTaskActivity::Idle)[0].execution_state,
            ExecutionState::Idle
        );
        journal.push(&encoded(&[message(
            "unsigned",
            Some("p"),
            json!({"role":"assistant","stopReason":"stop",
            "content":[{"type":"text","text":"Task completed successfully"}]}),
        )]));
        assert_eq!(
            observe(&journal, NativeTaskActivity::Idle)[0].status,
            Status::Doing
        );
        assert!(
            observe(&journal, NativeTaskActivity::Idle)[0]
                .execution_output
                .is_none()
        );
        journal.push(&encoded(&[message("tool", Some("unsigned"), json!({"role":"assistant","stopReason":"stop",
            "content":[{"type":"text","text":"Everything is done"},{"type":"toolCall","name":"bash"}]}))]));
        assert_eq!(
            observe(&journal, NativeTaskActivity::Idle)[0].status,
            Status::Doing
        );
        journal.push(&encoded(&[message("commentary", Some("tool"), json!({"role":"assistant","stopReason":"stop",
            "content":[{"type":"text","text":"Finished","textSignature":"{\"v\":1,\"id\":\"x\",\"phase\":\"commentary\"}"}]})),
            json!({"type":"compaction","id":"compact","parentId":"commentary","summary":"The task completed"})]));
        let rows = observe(&journal, NativeTaskActivity::Idle);
        assert_eq!(rows[0].execution_state, ExecutionState::Idle);
        assert!(rows[0].execution_output.is_none());
    }

    #[test]
    fn retries_and_continuations_supersede_terminal_evidence() {
        let superseded = journal(&[
            header("retry"),
            user("p", None, "Work"),
            message(
                "error",
                Some("p"),
                json!({"role":"assistant","stopReason":"error","content":[],
                "errorMessage":"Transient","retryRecovery":{"kind":"auto-retry","status":"recovered"}}),
            ),
        ]);
        assert_eq!(
            observe(&superseded, NativeTaskActivity::Idle)[0].execution_state,
            ExecutionState::Idle
        );
        assert!(
            observe(&superseded, NativeTaskActivity::Idle)[0]
                .execution_error
                .is_none()
        );
        let mut journal = journal(&[
            header("s"),
            user("p", None, "Work"),
            message(
                "error",
                Some("p"),
                json!({"role":"assistant","stopReason":"error","content":[],"errorMessage":"Provider unavailable"}),
            ),
        ]);
        assert_eq!(
            observe(&journal, NativeTaskActivity::Working)[0].execution_state,
            ExecutionState::Running
        );
        assert_eq!(
            observe(&journal, NativeTaskActivity::Blocked)[0].execution_state,
            ExecutionState::Idle
        );
        let failed = observe(&journal, NativeTaskActivity::Idle);
        assert_eq!(failed[0].status, Status::Done);
        assert_eq!(failed[0].execution_state, ExecutionState::Failed);
        assert_eq!(
            failed[0].execution_error.as_deref(),
            Some("Provider unavailable")
        );
        journal.push(&encoded(&[answer("recovered", "error", "Recovered")]));
        assert_eq!(
            observe(&journal, NativeTaskActivity::Idle)[0].execution_state,
            ExecutionState::Succeeded
        );
        journal.push(&encoded(&[message("continue", Some("recovered"), json!({"role":"developer","synthetic":true,"attribution":"agent","content":"Automatic continuation"}))]));
        let resumed = observe(&journal, NativeTaskActivity::Idle);
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].status, Status::Doing);
        assert!(resumed[0].execution_output.is_none());
    }

    #[test]
    fn an_aborted_or_truncated_turn_leaves_doing_without_completing_the_next_request() {
        for reason in ["aborted", "length"] {
            let source = journal(&[
                header("s"),
                user("root", None, "Original request"),
                message("steer", Some("root"), json!({"role":"user","steering":true,"content":"Add this"})),
                message("end", Some("steer"), json!({"role":"assistant","stopReason":reason,"content":[]})),
                user("next", Some("end"), "Independent request"),
            ]);
            let rows = observe(&source, NativeTaskActivity::Working);
            for row in &rows[..2] {
                assert_eq!((row.status, row.execution_state), (Status::Done, ExecutionState::Failed));
                assert!(row.execution_error.as_deref().unwrap().contains(reason));
                assert!(row.execution_output.is_none());
            }
            assert_eq!((rows[2].status, rows[2].execution_state), (Status::Doing, ExecutionState::Running));
        }
    }

    #[test]
    fn genuine_prompts_preserve_verbatim_text_and_operator_continue() {
        let journal = journal(&[
            header("s"),
            message(
                "synthetic",
                None,
                json!({"role":"user","synthetic":true,"content":"internal"}),
            ),
            message(
                "agent",
                Some("synthetic"),
                json!({"role":"user","attribution":"agent","content":"internal"}),
            ),
            json!({"type":"custom_message","id":"hidden","parentId":"agent","attribution":"user","display":false,"content":"hidden companion"}),
            message(
                "p",
                Some("hidden"),
                json!({"role":"user","content":[
                {"type":"text","text":" \tFirst line\n"},
                {"type":"image","mimeType":"image/png","data":"AQID"},
                {"type":"text","text":"\nSecond  line — λ\n"}]}),
            ),
            answer("a", "p", "Answered"),
            message(
                "operator",
                Some("a"),
                json!({"role":"developer","synthetic":true,"userInitiated":true,"attribution":"agent","content":"Continue deliberately"}),
            ),
            json!({"type":"custom_message","id":"skill","parentId":"operator","attribution":"user","display":true,"content":"/skill requested"}),
        ]);
        let rows = observe(&journal, NativeTaskActivity::Working);
        assert_eq!(
            rows.iter()
                .map(|row| row.source.prompt_id.as_str())
                .collect::<Vec<_>>(),
            ["p", "operator", "skill"]
        );
        assert_eq!(
            rows[0].description.as_deref(),
            Some(" \tFirst line\n\nSecond  line — λ\n")
        );
        assert_eq!(
            rows[0].images,
            vec![TaskImage {
                kind: "image".into(),
                data: "AQID".into(),
                mime_type: "image/png".into(),
            }]
        );
        assert!(rows[1].current && rows[2].current);
        for row in &rows[1..] {
            assert_eq!(row.status, Status::Doing);
            assert_eq!(row.execution_state, ExecutionState::Running);
        }
    }

    #[test]
    fn private_context_tip_and_its_reply_never_become_public_task_activity() {
        let journal = journal(&[
            header("s"),
            user("public",None,"Real composer request"),
            answer("done","public","Published reply"),
            json!({"type":"message","id":"private","parentId":"done","contextOwnerSession":"s",
                "contextOwnerTextHash":"digest","message":{"role":"user","content":"not a task"}}),
            answer("private-answer","private","Not a public result"),
            json!({"type":"message","id":"private-edited","parentId":"private","contextOwnerSession":"s",
                "message":{"role":"user","content":"private edited branch"}}),
            answer("private-final","private-edited","Private reply on new branch"),
        ]);
        let rows = observe(&journal, NativeTaskActivity::Idle);
        assert_eq!(rows.len(),1);
        assert_eq!(rows[0].source.prompt_id,"public");
        assert_eq!(rows[0].execution_output.as_deref(),Some("Published reply"));
    }

    #[test]
    fn branch_parentage_prevents_sibling_completion_and_usage_leaf_hijacking() {
        let journal = journal(&[
            header("s"),
            user("root", None, "Root"),
            answer("root-final", "root", "Root answer"),
            user("abandoned", Some("root-final"), "Abandoned branch"),
            user("current", Some("root-final"), "Selected branch"),
            answer("final", "current", "Selected result"),
            json!({"type":"model_usage","id":"usage","parentId":"abandoned","purpose":"background"}),
        ]);
        let rows = observe(&journal, NativeTaskActivity::Idle);
        assert!(!rows[1].current);
        assert_eq!(rows[1].source.activity, NativeTaskActivity::Offline);
        assert!(rows[1].execution_output.is_none());
        assert!(rows[2].current);
        assert_eq!(rows[2].execution_output.as_deref(), Some("Selected result"));
    }

    #[test]
    fn returning_before_a_fork_result_does_not_inherit_its_completion() {
        let mut source = journal(&[
            header("rewind"),
            user("root", None, "Original request"),
            message(
                "steer",
                Some("root"),
                json!({"role":"user","steering":true,"content":"Additional instruction"}),
            ),
            answer("fork-final", "steer", "Result from the abandoned fork"),
            json!({"type":"custom","id":"back","parentId":"steer","customType":"branch-marker","data":{}}),
        ]);
        let rows = observe(&source, NativeTaskActivity::Idle);
        for row in &rows {
            assert!(row.current);
            assert_eq!(row.status, Status::Doing);
            assert_eq!(row.execution_state, ExecutionState::Idle);
            assert!(row.execution_output.is_none());
        }
        source.push(&encoded(&[
            answer("selected-final", "back", "Selected branch result"),
            message(
                "fork-error",
                Some("steer"),
                json!({"role":"assistant","stopReason":"error","content":[],"errorMessage":"Abandoned error"}),
            ),
            json!({"type":"custom","id":"return","parentId":"selected-final","customType":"branch-marker","data":{}}),
        ]));
        for row in observe(&source, NativeTaskActivity::Idle) {
            assert_eq!(row.execution_state, ExecutionState::Succeeded);
            assert_eq!(
                row.execution_output.as_deref(),
                Some("Selected branch result")
            );
            assert!(row.execution_error.is_none());
        }
    }

    #[test]
    fn selected_ancestor_keeps_its_evidence_and_checklist_before_a_fork() {
        let source = journal(&[
            header("ancestor-rewind"),
            user("root", None, "Original request"),
            answer("root-final", "root", "Original result"),
            todo_result(
                "fork-todo",
                "root-final",
                "init",
                json!([{"name":"Fork","tasks":[{"content":"Not on selected branch","status":"completed"}]}]),
            ),
            message(
                "fork-continue",
                Some("fork-todo"),
                json!({"role":"developer","content":"Continue the other branch"}),
            ),
            answer("fork-final", "fork-continue", "Different fork result"),
            user("next", Some("root-final"), "Selected next request"),
        ]);
        let rows = observe(&source, NativeTaskActivity::Working);
        assert_eq!(rows[0].execution_state, ExecutionState::Succeeded);
        assert_eq!(rows[0].execution_output.as_deref(), Some("Original result"));
        assert!(rows[0].source.todo.is_none());
        assert_eq!(rows[1].execution_state, ExecutionState::Running);
    }

    #[test]
    fn partial_append_and_rewrite_keep_native_prompt_identity_without_false_finals() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reported.jsonl");
        let initial = encoded(&[header("s"), user("p", None, "Original")]);
        std::fs::write(&path, &initial).unwrap();
        let mut cache = JournalCache::default();
        cache.refresh(&path).unwrap();
        let final_line = encoded(&[answer("a", "p", "Final")]);
        let split = final_line.len() / 2;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(&final_line[..split]).unwrap();
        cache.refresh(&path).unwrap();
        assert_eq!(
            observe(&cache.journal, NativeTaskActivity::Idle)[0].status,
            Status::Doing
        );
        let database = directory.path().join("trackr.sqlite");
        let _db = provenance_database(&database);
        let mut source = report(NativeTaskActivity::Idle);
        source.key.path = path.clone();
        let mut state = WatchState::default();
        let (partial, errors) = state.read(&database, vec![source.clone()]);
        assert!(partial.is_empty());
        assert!(!errors.is_empty());
        file.write_all(&final_line[split..]).unwrap();
        cache.refresh(&path).unwrap();
        cache.refresh(&path).unwrap();
        let completed = observe(&cache.journal, NativeTaskActivity::Idle);
        assert_eq!(
            completed
                .iter()
                .map(|row| row.source.prompt_id.as_str())
                .collect::<Vec<_>>(),
            ["p"]
        );
        assert_eq!(completed[0].execution_output.as_deref(), Some("Final"));
        let (complete, errors) = state.read(&database, vec![source]);
        assert!(errors.is_empty());
        assert_eq!(complete[0].observations[0].source.prompt_id, "p");
        assert!(complete[0].observations[0].current);
        // Same inode, growing rewrite with a changed old prefix is not an append.
        std::fs::write(&path, encoded(&[header("s"), user("p", None, "Rewritten and longer prompt"),
            message("a", Some("p"), json!({"role":"assistant","stopReason":"error","content":[],"errorMessage":"Rewritten failure"}))])).unwrap();
        cache.refresh(&path).unwrap();
        let rewritten = observe(&cache.journal, NativeTaskActivity::Idle);
        assert_eq!(
            rewritten[0].description.as_deref(),
            Some("Rewritten and longer prompt")
        );
        assert_eq!(rewritten[0].execution_state, ExecutionState::Failed);
        // Atomic prune/replacement changes the header identity even at the same path.
        let replacement = directory.path().join("replacement");
        std::fs::write(
            &replacement,
            encoded(&[header("replacement"), user("p", None, "New session")]),
        )
        .unwrap();
        std::fs::rename(replacement, &path).unwrap();
        cache.refresh(&path).unwrap();
        let replaced = observe(&cache.journal, NativeTaskActivity::Idle);
        assert_eq!(replaced[0].source.session_id, "replacement");
        assert_eq!(replaced[0].execution_state, ExecutionState::Idle);
    }

    #[test]
    fn malformed_line_and_invalid_parent_fail_closed_instead_of_skipping_evidence() {
        let mut malformed = journal(&[header("s"), user("p", None, "Work")]);
        malformed.push(b"{malformed}\n");
        malformed.push(&encoded(&[answer("a", "p", "Not trustworthy")]));
        assert!(
            observations(
                &malformed,
                &report(NativeTaskActivity::Idle),
                &HashSet::new()
            )
            .is_err()
        );
        let mut missing_parent = Journal::default();
        missing_parent.push(&encoded(&[
            header("s"),
            user("p", Some("missing"), "Orphan"),
        ]));
        assert!(missing_parent.valid().is_err());
        let mut legacy = Journal::default();
        legacy.push(&encoded(&[
            json!({"type":"session","id":"legacy"}),
            user("p", None, "Unknown schema"),
        ]));
        assert!(legacy.valid().is_err());
    }

    fn provenance_database(path: &Path) -> Connection {
        let db = Connection::open(path).unwrap();
        db.execute_batch("CREATE TABLE tasks(id TEXT,project_id TEXT);
            CREATE TABLE project_session_provenance(project_id TEXT,task_id TEXT,slot_key TEXT,endpoint TEXT,incarnation TEXT,workspace_id TEXT);
            CREATE TABLE project_managed_runtimes(project_id TEXT,slot_key TEXT,evidence TEXT);
            CREATE TABLE project_managed_prompt_sources(project_id TEXT,task_id TEXT,runtime_id TEXT,evidence TEXT);").unwrap();
        db
    }

    #[test]
    fn managed_marker_needs_exact_runtime_provenance_and_does_not_hide_manual_prompts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("trackr.sqlite");
        let db = provenance_database(&path);
        let source = report(NativeTaskActivity::Idle);
        let task = Uuid::from_u128(9);
        let marker = format!(
            "[Trackr managed run {} task {task}]\n\nInjected",
            Uuid::from_u128(10)
        );
        let journal = journal(&[
            header("s"),
            user("managed", None, &marker),
            answer("a", "managed", "Managed result"),
            user("manual", Some("a"), "Directly typed"),
            answer("b", "manual", "Manual result"),
        ]);
        let unproven = managed_tasks(&path, &source, "s").unwrap();
        assert!(!observations(&journal, &source, &unproven).unwrap()[0].managed);
        // Connection evaluators have executor provenance but no persisted task row.
        // Their managed prompt must not become an apparent user-authored task.
        db.execute(
            "INSERT INTO project_session_provenance VALUES(?1,?2,'slot',?3,?4,?5)",
            params![
                source.key.project.to_string(),
                task.to_string(),
                source.key.endpoint,
                source.incarnation,
                source.workspace_id
            ],
        )
        .unwrap();
        let evidence = json!({"identity":{"endpoint":source.key.endpoint,"incarnation":source.incarnation,
            "workspace_durable_id":source.key.workspace}, "workspace":source.workspace_id,
            "pane":source.pane,"tab":source.tab,"session":"s","session_file":source.key.path});
        db.execute(
            "INSERT INTO project_managed_runtimes VALUES(?1,'slot',?2)",
            params![source.key.project.to_string(), evidence.to_string()],
        )
        .unwrap();
        // Legacy receipts can lack the optional file or durable ID, but a known
        // contradictory witness must not suppress (or retract) a genuine prompt.
        let mut different_file = source.clone();
        different_file.key.path = "/reused/copied-session.jsonl".into();
        let mut different_workspace = source.clone();
        different_workspace.key.workspace = Uuid::from_u128(42);
        for other in [&different_file, &different_workspace] {
            assert!(managed_tasks(&path, other, "s").unwrap().is_empty());
        }
        let proven = managed_tasks(&path, &source, "s").unwrap();
        let observed = observations(&journal, &source, &proven).unwrap();
        assert!(observed[0].managed && !observed[0].current);
        assert_eq!(
            observed
                .iter()
                .filter(|row| !row.managed)
                .map(|row| row.source.prompt_id.as_str())
                .collect::<Vec<_>>(),
            ["manual"]
        );
        assert_eq!(
            observed[1].execution_output.as_deref(),
            Some("Manual result")
        );
        // A poll captured before cleanup may finish after live ownership is gone.
        db.execute(
            "INSERT INTO project_managed_prompt_sources VALUES(?1,?2,'runtime',?3)",
            params![
                source.key.project.to_string(),
                task.to_string(),
                evidence.to_string()
            ],
        )
        .unwrap();
        db.execute("DELETE FROM project_managed_runtimes", [])
            .unwrap();
        let retired = managed_tasks(&path, &source, "s").unwrap();
        let observed = observations(&journal, &source, &retired).unwrap();
        assert!(observed[0].managed);
        assert!(!observed[1].managed);
        for other in [&different_file, &different_workspace] {
            assert!(managed_tasks(&path, other, "s").unwrap().is_empty());
        }
        let mut wrong_pane = source.clone();
        wrong_pane.pane = "pane:reused".into();
        assert!(managed_tasks(&path, &wrong_pane, "s").unwrap().is_empty());
        assert!(
            managed_tasks(&path, &source, "different-session")
                .unwrap()
                .is_empty()
        );
    }

    fn snapshot(source: &Report) -> (Value, Project) {
        let session =
            json!({"source":"herdr:omp","agent":"omp","kind":"path","value":source.key.path});
        let pane = json!({"pane_id":source.pane,"terminal_id":source.terminal,"workspace_id":source.workspace_id,
            "tab_id":source.tab,"agent":"omp","agent_status":"working","agent_session":session});
        let mut agent = pane.clone();
        agent["state_change_seq"] = json!(source.state_sequence);
        agent["name"] = json!(source.name);
        let snapshot = json!({"snapshot":{
            "workspaces":[{"workspace_id":source.workspace_id,"durable_id":source.key.workspace,"identity_persisted":true}],
            "tabs":[{"tab_id":source.tab,"workspace_id":source.workspace_id}],
            "panes":[pane],"agents":[agent]}});
        let project = Project {
            id: source.key.project,
            name: "Bound project".into(),
            max_parallel_tasks: 1,
            max_agents: 16,
            workspace_binding: crate::types::WorkspaceBinding {
                status: WorkspaceBindingStatus::Ready,
                revision: source.binding_revision,
                endpoint: Some(source.key.endpoint.clone()),
                server_incarnation: Some(source.incarnation.clone()),
                workspace_id: Some(source.workspace_id.clone()),
                durable_id: Some(source.key.workspace),
                ..Default::default()
            },
        };
        (snapshot, project)
    }
    #[test]
    fn unread_native_completion_requires_the_same_final_evidence_as_idle() {
        let source = report(NativeTaskActivity::Idle);
        let (mut snapshot, project) = snapshot(&source);
        snapshot["snapshot"]["panes"][0]["agent_status"] = json!("done");
        snapshot["snapshot"]["agents"][0]["agent_status"] = json!("done");
        let reports = discover(
            &snapshot,
            &source.key.endpoint,
            &source.incarnation,
            &[project],
        )
        .unwrap();
        let mut journal = journal(&[
            header("unread-session"),
            user("prompt", None, "Unfocused native work"),
            message(
                "unsigned",
                Some("prompt"),
                json!({
                    "role":"assistant", "stopReason":"stop",
                    "content":[{"type":"text","text":"Intermediate response"}]
                }),
            ),
        ]);
        let pending = observations(&journal, &reports[0], &HashSet::new()).unwrap();
        assert_ne!(pending[0].execution_state, ExecutionState::Succeeded);
        journal.push(&encoded(&[answer(
            "final",
            "unsigned",
            "Actual final result",
        )]));
        let completed = observations(&journal, &reports[0], &HashSet::new()).unwrap();
        assert_eq!(completed[0].execution_state, ExecutionState::Succeeded);
        assert_eq!(
            completed[0].execution_output.as_deref(),
            Some("Actual final result")
        );
    }

    #[test]
    fn discovery_requires_exact_binding_and_consistent_authoritative_hierarchy() {
        let source = report(NativeTaskActivity::Working);
        let (mut snapshot, project) = snapshot(&source);
        let projects = [project];
        let found = discover(
            &snapshot,
            &source.key.endpoint,
            &source.incarnation,
            &projects,
        )
        .unwrap();
        assert_eq!(found[0].key, source.key);
        assert!(
            discover(
                &snapshot,
                &source.key.endpoint,
                "other-incarnation",
                &projects
            )
            .unwrap()
            .is_empty()
        );
        snapshot["snapshot"]["panes"][0]["agent_session"]["value"] =
            json!("/different/session.jsonl");
        assert!(
            discover(
                &snapshot,
                &source.key.endpoint,
                &source.incarnation,
                &projects
            )
            .is_err()
        );
        snapshot["snapshot"]["panes"][0]["agent_session"]["value"] = json!(source.key.path);
        snapshot["snapshot"]["workspaces"][0]["durable_id"] = json!(Uuid::from_u128(99));
        assert!(
            discover(
                &snapshot,
                &source.key.endpoint,
                &source.incarnation,
                &projects
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn a_missing_source_does_not_inherit_another_journals_error() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("trackr.sqlite");
        store::test_initialize(&database).unwrap();
        let project = crate::types::DEFAULT_PROJECT_ID;
        let first = store::test_native_observation(&database, project, "missing", "p", true);
        let second = store::test_native_observation(&database, project, "unreadable", "p", true);
        let failed_source = second.source.clone();
        store::upsert_native_observations(&database, project, &[first, second]).unwrap();
        commit(
            &database,
            None,
            vec![],
            &[],
            vec![SourceFailure {
                key: FileKey {
                    project,
                    endpoint: failed_source.endpoint,
                    workspace: failed_source.workspace_durable_id,
                    path: failed_source.session_file.into(),
                },
                diagnostic: "Only unreadable journal: permission denied".into(),
            }],
        )
        .unwrap();
        let tasks = store::list(&database).unwrap();
        for task in tasks {
            let source = task.native_source.unwrap();
            assert_eq!(source.activity, NativeTaskActivity::Offline);
            assert_eq!(task.execution_state, ExecutionState::Idle);
            assert_eq!(
                source.diagnostic.unwrap().contains("permission denied"),
                source.session_id == "unreadable",
            );
        }
    }

    #[tokio::test]
    async fn disconnected_watcher_does_not_mark_same_handle_neighbor_offline() {
        use crate::project_binding::{discover, tests::Server};
        let a = Server::start(false);
        let b = Server::start(false);
        let db = a.database();
        let pair = a.paired_with(&b);
        let sources = pair.sources().unwrap();
        for source in &sources { discover(&db, source).await.unwrap(); }
        let projects = store::projects(&db).unwrap().0;
        let id = |source: &Herdr| projects.iter().find(|p|
            p.workspace_binding.endpoint.as_deref() == source.configured_endpoint()).unwrap().id;
        for source in &sources {
            let project = id(source);
            let observation = store::test_native_observation(&db, project, "session", "prompt", true);
            store::upsert_native_observations(&db, project, &[observation]).unwrap();
        }
        let neighbor = store::list_in(&db, id(&sources[0])).unwrap();
        commit(&db, sources[1].configured_endpoint(), vec![], &[], vec![]).unwrap();
        assert_eq!(store::list_in(&db, id(&sources[0])).unwrap(), neighbor);
        let affected = store::list_in(&db, id(&sources[1])).unwrap();
        assert_eq!(affected[0].native_source.as_ref().unwrap().activity, NativeTaskActivity::Offline);
    }

    fn bound_report(database: &Path, path: PathBuf) -> Report {
        let project = crate::project_binding::project(database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        let binding = project.workspace_binding;
        let mut source = report(NativeTaskActivity::Idle);
        source.key = FileKey {
            project: project.id,
            endpoint: binding.endpoint.unwrap(),
            workspace: binding.durable_id.unwrap(),
            path,
        };
        source.incarnation = binding.server_incarnation.unwrap();
        source.binding_revision = binding.revision;
        source.workspace_id = binding.workspace_id.unwrap();
        source
    }

    #[test]
    fn header_only_discovery_retains_subsequent_turns_and_recognizes_pruning() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("trackr.sqlite");
        store::test_initialize(&database).unwrap();
        let source = bound_report(&database, directory.path().join("reported.jsonl"));
        let poll = |entries: &[Value]| {
            std::fs::write(&source.key.path, encoded(entries)).unwrap();
            // Use a new watcher to ensure discovery is durable, not a cache side effect.
            let (batches, errors) = WatchState::default().read(&database, vec![source.clone()]);
            assert!(errors.is_empty());
            assert!(commit(&database, None, batches, std::slice::from_ref(&source), errors).unwrap().is_none());
        };
        poll(&[header("s")]);
        poll(&[
            header("s"), user("first", None, "First"),
            answer("a", "first", "First result"), user("second", Some("a"), "Second"),
        ]);
        let tasks = store::list(&database).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].execution_output.as_deref(), Some("First result"));
        poll(&[header("s")]);
        let pruned = store::list(&database).unwrap();
        assert_eq!(pruned.len(), 2);
        for (before, task) in tasks.iter().zip(&pruned) {
            assert_eq!(before.id, task.id);
            assert_eq!(before.execution_output, task.execution_output);
            let source = task.native_source.as_ref().unwrap();
            assert_eq!(source.activity, NativeTaskActivity::Offline);
            assert_eq!(source.diagnostic.as_deref(), Some("The native journal no longer contains this prompt."));
        }
    }

    #[test]
    fn resumed_journal_does_not_reassign_previous_prompts_to_the_new_occupancy() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("trackr.sqlite");
        store::test_initialize(&database).unwrap();
        let mut source = bound_report(&database, directory.path().join("reported.jsonl"));
        let original = Uuid::new_v4();
        let replacement = Uuid::new_v4();
        source.occupancy_id = Some(original);
        source.activity = NativeTaskActivity::Working;
        let poll = |source: &Report, entries: &[Value]| {
            std::fs::write(&source.key.path, encoded(entries)).unwrap();
            let (batches, errors) = WatchState::default().read(&database, vec![source.clone()]);
            assert!(errors.is_empty());
            assert!(commit(&database, None, batches, std::slice::from_ref(source), errors).unwrap().is_none());
            store::list(&database).unwrap()
        };
        let first = poll(&source, &[header("s"), user("first", None, "Original prompt")]);
        assert_eq!(first[0].execution_state, ExecutionState::Running);
        source.occupancy_id = Some(replacement);
        let tasks = poll(&source, &[
            header("s"), user("first", None, "Original prompt"),
            answer("answer", "first", "Replacement answered the old prompt"),
            user("second", Some("answer"), "New prompt"),
        ]);
        assert_eq!(tasks.len(), 2);
        let old = tasks.iter().find(|task| task.id == first[0].id).unwrap();
        let old_source = old.native_source.as_ref().unwrap();
        assert_eq!(old_source.occupancy_id, Some(original));
        assert_eq!(old_source.activity, NativeTaskActivity::Offline);
        assert_eq!(old.execution_state, ExecutionState::Idle);
        assert!(old.execution_output.is_none());
        let new = tasks.iter().find(|task| task.id != old.id).unwrap();
        let new_source = new.native_source.as_ref().unwrap();
        assert_eq!(new_source.occupancy_id, Some(replacement));
        assert_eq!(new_source.prompt_id, "second");
        assert_eq!(new.execution_state, ExecutionState::Running);
    }

    #[tokio::test]
    async fn append_during_confirmation_gets_one_fresh_witness_before_publication() {
        for outcome in ["stable", "more writes", "new occupant", "disconnect"] {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("trackr.sqlite");
            store::test_initialize(&database).unwrap();
            let source = bound_report(&database, directory.path().join("reported.jsonl"));
            let mut state = WatchState::default();
            std::fs::write(&source.key.path, encoded(&[header("s"), user("p", None, "Work")])).unwrap();
            let (batches, errors) = state.read(&database, vec![source.clone()]);
            let mut calls = 0;
            let result = state.confirm(&database, batches, errors, || {
                calls += 1;
                let mut witness = source.clone();
                match (calls, outcome) {
                    (1, _) => OpenOptions::new().append(true).open(&source.key.path).unwrap()
                        .write_all(&encoded(&[answer("a", "p", "Verified answer")])).unwrap(),
                    (2, "more writes") => OpenOptions::new().append(true).open(&source.key.path).unwrap()
                        .write_all(&encoded(&[user("later", Some("a"), "New request")])).unwrap(),
                    (2, "new occupant") => witness.occupancy_id = Some(Uuid::new_v4()),
                    (2, "disconnect") => return std::future::ready(Err("lost peer".into())),
                    (2, "stable") => {}
                    _ => panic!("unbounded confirmation"),
                }
                std::future::ready(Ok(vec![witness]))
            }).await;
            assert_eq!(calls, 2);
            if outcome == "disconnect" {
                assert!(matches!(&result, Err(e) if e == "lost peer"));
            } else {
                let (fresh, errors, reports) = result.unwrap();
                let diagnostic = commit(&database, None, fresh, &reports, errors).unwrap();
                assert_eq!(diagnostic.is_none(), outcome == "stable");
            }
            let tasks = store::list(&database).unwrap();
            if outcome == "stable" {
                assert_eq!(tasks.len(), 1);
                assert_eq!(tasks[0].execution_state, ExecutionState::Succeeded);
                assert_eq!(tasks[0].execution_output.as_deref(), Some("Verified answer"));
            } else {
                assert!(tasks.is_empty(), "{outcome}");
            }
        }
    }

    #[test]
    fn replaced_journal_is_not_committed_under_an_unchanged_pane_report() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("trackr.sqlite");
        store::test_initialize(&database).unwrap();
        let source = bound_report(&database, directory.path().join("reported.jsonl"));
        let mut state = WatchState::default();
        std::fs::write(&source.key.path, encoded(&[header("s"), user("obsolete", None, "Old")])).unwrap();
        let (stale, errors) = state.read(&database, vec![source.clone()]);
        assert!(errors.is_empty());
        let replacement = directory.path().join("replacement");
        std::fs::write(&replacement, encoded(&[header("s"), user("actual", None, "New")])).unwrap();
        std::fs::rename(replacement, &source.key.path).unwrap();
        assert!(commit(&database, None, stale, std::slice::from_ref(&source), errors).unwrap().is_some());
        assert!(store::list(&database).unwrap().is_empty());
        let (fresh, errors) = state.read(&database, vec![source.clone()]);
        assert!(commit(&database, None, fresh, &[source], errors).unwrap().is_none());
        let tasks = store::list(&database).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].native_source.as_ref().unwrap().prompt_id, "actual");
    }

    #[test]
    fn session_deduplication_is_per_bound_source_not_global_header_id() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("trackr.sqlite");
        let _db = provenance_database(&database);
        let mut first = report(NativeTaskActivity::Working);
        first.key.path = directory.path().join("one.jsonl");
        let mut second = first.clone();
        second.key.path = directory.path().join("two.jsonl");
        std::fs::write(
            &first.key.path,
            encoded(&[header("same-id"), user("p", None, "One")]),
        )
        .unwrap();
        std::fs::write(
            &second.key.path,
            encoded(&[header("same-id"), user("p", None, "Two")]),
        )
        .unwrap();
        let mut state = WatchState::default();
        let (ambiguous, errors) = state.read(&database, vec![first.clone(), second.clone()]);
        assert!(ambiguous.is_empty());
        assert!(!errors.is_empty());
        second.key.workspace = Uuid::from_u128(77);
        second.key.project = Uuid::from_u128(78);
        let (separate, errors) = state.read(&database, vec![first, second]);
        assert!(errors.is_empty());
        assert_eq!(
            separate
                .iter()
                .map(|batch| batch.observations[0].description.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["One", "Two"]
        );
        assert_ne!(separate[0].session, separate[1].session);
    }
}
