//! Private operator intent. A document is independent of tasks and never part of a board save.
use std::{borrow::Cow, path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params, types::ValueRef};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use super::{ContextCategory, ContextEntry, ContextWindow, InspectionError};
use crate::executor::inspection::{self as seats, OwnerProof};

pub const MAX_NOTE_BYTES: usize = super::MAX_TEXT;
pub const MAX_LIVE_BYTES: usize = 16 * 1024;
pub(crate) const ROOT_SAMPLE_FRAME: usize = 8 * 1024 * 1024;
// Also carries the stored policy and already-authorized origin projection.
pub(crate) const OPERATOR_REPLY_LIMIT: usize = ROOT_SAMPLE_FRAME + 1024 * 1024;
const MAX_DOCUMENT: usize = 48 * 1024;
const MAX_NOTES: usize = 32;
const MAX_EXCLUSIONS: usize = 64;
const MAX_ID: usize = 256;

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerKey {
    Managed { agent_id: Uuid },
    Native { agent_id: String, occupancy_id: Uuid },
}

// Deliberately no Debug on types containing authored or runtime-disclosed text.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Read,
    ReadSince { session_id: String, stamp: String, epoch: Uuid },
    Add { text: String },
    Replace { id: Uuid, text: String },
    Remove { id: Uuid },
    Exclude { session_id: String, origin_id: String },
    Restore { session_id: String, origin_id: String },
    ListPresets,
    SavePreset { name: String, session_id: String, stamp: String },
    LoadPreset { name: String, session_id: String, stamp: String },
    SaveLive {
        session_id: String, stamp: String,
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] text: Option<String>,
    },
}
impl Operation {
    pub(crate) fn is_preset(&self) -> bool {
        matches!(self, Self::ListPresets | Self::SavePreset { .. } | Self::LoadPreset { .. })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "RequestFields")]
pub struct OwnerRequest {
    pub project_id: Uuid,
    pub owner: OwnerKey,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    #[serde(flatten)]
    pub action: Operation,
}

// Check the entire flat frame, including unused fields on the unit Read variant.
// Flattening a tagged enum alone doesn't reject all unexpected keys on that variant.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestFields {
    project_id: Uuid,
    owner: OwnerKey,
    #[serde(default, deserialize_with = "present")]
    expected_revision: Option<Option<u64>>,
    op: String,
    #[serde(default, deserialize_with = "present")] id: Option<String>,
    #[serde(default, deserialize_with = "present")] text: Option<String>,
    #[serde(default, deserialize_with = "present")] session_id: Option<String>,
    #[serde(default, deserialize_with = "present")] origin_id: Option<String>,
    #[serde(default, deserialize_with = "present")] stamp: Option<String>,
    #[serde(default, deserialize_with = "present")] epoch: Option<Uuid>,
    #[serde(default, deserialize_with = "present")] name: Option<String>,
}
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}
impl TryFrom<RequestFields> for OwnerRequest {
    type Error = &'static str;
    fn try_from(r: RequestFields) -> Result<Self, Self::Error> {
        let note_id = |s: String| Uuid::parse_str(&s).map_err(|_| "Invalid note ID");
        if r.op != "read_since" && r.epoch.is_some() { return Err("Unexpected live epoch"); }
        let named = matches!(r.op.as_str(), "save_preset" | "load_preset");
        if named != r.name.is_some() { return Err("Unexpected or missing preset name"); }
        let action = match (r.op.as_str(), r.id, r.text, r.session_id, r.origin_id, r.stamp) {
            ("read", None, None, None, None, None) => Operation::Read,
            ("list_presets", None, None, None, None, None) if r.expected_revision.is_none() => Operation::ListPresets,
            ("save_preset" | "load_preset", None, None, Some(session_id), None, Some(stamp))
                if r.expected_revision.is_none() && valid_id(&session_id) && valid_id(&stamp) => {
                    let name = r.name.filter(|n| super::presets::valid_name(n)).ok_or("Invalid preset name")?;
                    if r.op == "save_preset" { Operation::SavePreset { name, session_id, stamp } }
                    else { Operation::LoadPreset { name, session_id, stamp } }
                }
            ("read_since", None, None, Some(session_id), None, Some(stamp))
                if r.expected_revision.is_none() && valid_id(&session_id) && valid_id(&stamp) =>
                    Operation::ReadSince { session_id, stamp, epoch: r.epoch.filter(|e| !e.is_nil()).ok_or("Missing live epoch")? },
            ("add", None, Some(text), None, None, None) => Operation::Add { text },
            ("replace", Some(id), Some(text), None, None, None) => Operation::Replace { id: note_id(id)?, text },
            ("remove", Some(id), None, None, None, None) => Operation::Remove { id: note_id(id)? },
            ("exclude", None, None, Some(session_id), Some(origin_id), None) => Operation::Exclude { session_id, origin_id },
            ("restore", None, None, Some(session_id), Some(origin_id), None) => Operation::Restore { session_id, origin_id },
            ("save_live", id, text, Some(session_id), None, Some(stamp))
                if r.expected_revision.is_none() && valid_edit(&session_id, &stamp, id.as_deref(), text.as_deref()) =>
                    Operation::SaveLive { session_id, stamp, id, text },
            _ => return Err("Invalid owner operation fields"),
        };
        Ok(Self { project_id: r.project_id, owner: r.owner, expected_revision: r.expected_revision.flatten(), action })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Note { pub id: Uuid, pub text: String }
#[derive(Clone, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exclusion { pub session_id: String, pub origin_id: String }
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerOrigin { pub session_id: String, pub origin_id: String, pub text: String }
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveContext {
    pub session_id: String, pub stamp: String,
    /// Writable host targets only. Not the inspector's category tree.
    pub entries: Vec<LiveEntry>,
    pub edit_guards: Vec<EditGuard>,
    pub snapshot: LoadedSnapshot,
}
/// Equality witnesses for one host-authorized target, not write credentials.
/// A different fence means the draft no longer addresses the original target.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditGuard { pub id: String, pub category_stamp: String, pub fence: String }
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoadedSnapshot {
    #[serde(deserialize_with="Option::deserialize")] pub window: Option<ContextWindow>,
    pub categories: Vec<ContextCategory>, pub entries: Vec<ContextEntry>,
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveScope { pub session_id: String, pub epoch: Uuid }

/// Only created after a private sample of this exact uniquely attested root.
#[derive(Default)]
pub(crate) struct SampledLive {
    pub scope: Option<LiveScope>, pub context: Option<LiveContext>, pub unchanged: bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveEntry { pub id: String, pub label: String, pub text: String }
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerDocument {
    pub revision: u64,
    pub notes: Vec<Note>,
    pub exclusions: Vec<Exclusion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presets: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// Transient, attested operator projection. Never persist or deliver to a runtime.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub origins: Vec<OwnerOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<LiveContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_scope: Option<LiveScope>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live_unchanged: bool,
}

// An allowlist shared by SQLite persistence and the normal owner-policy wire.
// Never serialize the operator document itself to either of these surfaces.
#[derive(Serialize)]
pub(crate) struct Policy<'a> { revision: u64, notes: &'a [Note], exclusions: &'a [Exclusion] }
impl OwnerDocument {
    pub(crate) fn policy(&self) -> Policy<'_> {
        Policy { revision: self.revision, notes: &self.notes, exclusions: &self.exclusions }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Error { Conflict, Denied, Unavailable, Invalid, Nonportable, Unknown }
impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self { Self::Unavailable }
}
impl From<Error> for InspectionError {
    fn from(error: Error) -> Self {
        match error { Error::Denied => Self::Denied, _ => Self::Internal }
    }
}

pub(crate) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS owner_context_documents (
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            agent_id TEXT NOT NULL, occupancy TEXT NOT NULL,
            endpoint TEXT NOT NULL, durable TEXT NOT NULL,
            tab TEXT NOT NULL, session_file TEXT NOT NULL,
            document TEXT NOT NULL CHECK(length(CAST(document AS BLOB)) <= 49152
                AND json_type(document,'$.origins') IS NULL AND json_type(document,'$.applied_revision') IS NULL
                AND json_type(document,'$.connected') IS NULL AND json_type(document,'$.live') IS NULL),
            PRIMARY KEY(project_id,agent_id,occupancy,endpoint,durable)
        ) WITHOUT ROWID;
        CREATE TRIGGER IF NOT EXISTS owner_context_retire_managed
        AFTER UPDATE OF deleted,project_id,id ON managed_agents
        WHEN NEW.deleted != 0 OR OLD.project_id != NEW.project_id OR OLD.id != NEW.id BEGIN
            DELETE FROM owner_context_documents WHERE project_id=OLD.project_id AND agent_id=OLD.id AND occupancy='';
        END;
        CREATE TRIGGER IF NOT EXISTS owner_context_delete_managed AFTER DELETE ON managed_agents BEGIN
            DELETE FROM owner_context_documents WHERE project_id=OLD.project_id AND agent_id=OLD.id AND occupancy='';
        END;
        CREATE TRIGGER IF NOT EXISTS owner_context_insert_managed AFTER INSERT ON managed_agents BEGIN
            DELETE FROM owner_context_documents WHERE project_id=NEW.project_id AND agent_id=NEW.id AND occupancy='';
        END;
        CREATE TRIGGER IF NOT EXISTS owner_context_delete_native AFTER INSERT ON native_agent_deletions BEGIN
            DELETE FROM owner_context_documents WHERE project_id=NEW.project_id AND agent_id=NEW.agent_id
                AND occupancy!='' AND endpoint=NEW.endpoint AND durable=NEW.workspace_durable_id
                AND tab=NEW.tab_id AND session_file=NEW.session_file;
        END;"
    )
}

struct Scope<'a> {
    project: String,
    agent: Cow<'a, str>,
    occupancy: String,
    endpoint: &'a str,
    durable: String,
    tab: &'a str,
    file: &'a str,
}

pub(crate) fn valid_id(s: &str) -> bool { !s.is_empty() && s.len() <= MAX_ID && !s.chars().any(char::is_control) }
pub(crate) fn valid_body(s: &str, max_bytes: usize) -> bool {
    !s.trim().is_empty() && s.len() <= max_bytes && !s.chars().any(|c| c.is_control() && !matches!(c, '\r'|'\n'|'\t'))
}
fn valid_text(s: &str) -> bool { valid_body(s, MAX_NOTE_BYTES) }
fn valid_edit(session: &str, stamp: &str, id: Option<&str>, text: Option<&str>) -> bool {
    valid_id(session) && valid_id(stamp) && (id.is_some() || text.is_some()) && id.is_none_or(valid_id)
        && text.is_none_or(|s| valid_body(s, MAX_LIVE_BYTES))
}

impl LiveContext {
    pub(crate) fn valid(&self) -> bool {
        if !valid_id(&self.session_id) || !valid_id(&self.stamp) || self.entries.len() > 2 { return false; }
        let mut targets = 0;
        for e in &self.entries {
            let (bit, max) = match e.id.as_str() {
                "message_tip" => (1, super::MAX_PUBLISHED_TEXT), "context_notes" => (2, MAX_LIVE_BYTES), _ => return false,
            };
            if targets & bit != 0 || !valid_id(&e.label) || !valid_body(&e.text, max) { return false; }
            targets |= bit;
        }
        // An unavailable/locked writer may still supply a readable snapshot but no guards.
        // Otherwise every reported writable selector, and the actual add destination, must be covered.
        if self.edit_guards.len() > 3 { return false; }
        let digest = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        let mut covered = 0;
        for guard in &self.edit_guards {
            let bit = match guard.id.as_str() { "message_tip" => 1, "context_notes" => 2, "add" => 4, _ => return false };
            if covered & bit != 0 || !digest(&guard.category_stamp) || !digest(&guard.fence) { return false; }
            covered |= bit;
        }
        if covered != (targets | 4) && (covered != 0 || targets != 0) {
            return false;
        }
        // A writable tip is an active message. A journal notebook, however,
        // can be writable before it is materialized in the loaded context.
        self.snapshot.valid() && (targets & 1 == 0 ||
            self.snapshot.categories.iter().any(|c| matches!(c.id.as_str(), "user" | "assistant")))
    }
}

impl LoadedSnapshot {
    fn valid(&self) -> bool {
        // These are the existing inspector source IDs. Reserve/free are window
        // metrics, not bodies. No synthetic category for empty or absent content.
        const IDS: [&str; 12] = ["system", "instructions", "skills", "builtin", "custom", "user",
            "assistant", "reasoning", "tool_calls", "tool_results", "tool_definitions", "system_context"];
        let number = |v: Option<u64>| v.is_none_or(|v| v < 1u64 << 53);
        if let Some(w) = &self.window {
            if ![w.capacity,w.used,w.threshold,w.headroom,w.reserve,w.free].into_iter().all(number) { return false; }
            if w.headroom != w.threshold.zip(w.used).map(|(threshold,used)| threshold.saturating_sub(used)) { return false; }
        }
        let bit = |id: &str| IDS.iter().position(|&known| known == id).map(|i| 1u16 << i);
        if self.categories.len() > IDS.len() || self.entries.len() > 4096 { return false; }
        let mut listed = 0;
        for c in &self.categories {
            let Some(b) = bit(&c.id) else { return false };
            if listed & b != 0 || !number(c.estimate) { return false; }
            listed |= b;
        }
        let mut present = 0;
        let mut bytes = 0;
        for e in &self.entries {
            let Some(b) = bit(&e.category) else { return false };
            if listed & b == 0 || e.truncated || !valid_id(&e.label) || !number(e.estimate) || !number(e.timestamp_ms)
                || e.tool.as_deref().is_some_and(|s| !valid_id(s)) { return false; }
            if let Some(raw) = &e.raw {
                bytes += raw.len();
                if bytes > 4 * 1024 * 1024 || e.category == "reasoning"
                    || raw.chars().any(|c| c.is_control() && !matches!(c, '\r'|'\n'|'\t')) { return false; }
            }
            present |= b;
        }
        present == listed
    }
}

fn check_proof(db: &Connection, project: &str, proof: &OwnerProof) -> Result<(), Error> {
    // Captured identity, current ledger and current ready binding must all agree
    // in this same SQLite snapshot. A stale/imported ledger row alone is never proof.
    let matches: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_managed_runtimes r JOIN project_workspace_bindings b USING(project_id)
         WHERE r.project_id=?1 AND r.slot_key=?2 AND r.runtime_id=?3 AND b.endpoint=?4 AND b.incarnation=?5
         AND b.workspace_id=?6 AND json_extract(b.binding,'$.durable_id')=?7 AND json_extract(b.binding,'$.status')='ready'
         AND json_extract(r.evidence,'$.phase')='running' AND json_extract(r.evidence,'$.identity.project')=?1
         AND json_extract(r.evidence,'$.identity.slot')=?2 AND json_extract(r.evidence,'$.identity.id')=?3
         AND json_extract(r.evidence,'$.identity.endpoint')=?4 AND json_extract(r.evidence,'$.identity.incarnation')=?5
         AND json_extract(r.evidence,'$.workspace')=?6 AND json_extract(r.evidence,'$.identity.workspace_durable_id')=?7
         AND json_extract(r.evidence,'$.pane')=?8 AND json_extract(r.evidence,'$.tab')=?9
         AND json_extract(r.evidence,'$.session')=?10 AND json_extract(r.evidence,'$.session_file')=?11
         AND EXISTS(SELECT 1 FROM question_sessions q WHERE q.session_id=?10 AND q.instance_id=?12
            AND q.active=1 AND q.heartbeat_ms>=?13)
         AND NOT EXISTS(SELECT 1 FROM pending_native_exits x WHERE x.runtime_id=r.runtime_id)
         AND NOT EXISTS(SELECT 1 FROM native_agent_deletions d WHERE d.project_id=r.project_id AND d.endpoint=?4
            AND d.workspace_durable_id=?7 AND d.agent_id=?8 AND d.tab_id=?9 AND d.session_file=?11))",
        params![project,proof.slot,proof.runtime.to_string(),proof.endpoint,proof.incarnation,proof.workspace,
            proof.durable.to_string(),proof.pane,proof.tab,proof.session,proof.file,proof.instance.to_string(),
            crate::execution_support::now_ms().saturating_sub(crate::questions::SESSION_LEASE_MS)], |r| r.get(0))?;
    if matches && proof.current() { Ok(()) } else { Err(Error::Denied) }
}

fn authorize<'a>(db: &Connection, project: Uuid, owner: &'a OwnerKey, proof: Option<&'a OwnerProof>) -> Result<Scope<'a>, Error> {
    if super::requires_private_owner() {
        let p = proof.ok_or(Error::Denied)?;
        super::require_editor_source(&p.endpoint, &p.incarnation).map_err(|_| Error::Denied)?;
    }
    if proof.is_some_and(|p| p.project != project || &p.owner != owner) { return Err(Error::Denied); }
    let project = project.to_string();
    if let Some(proof) = proof { check_proof(db, &project, proof)?; }
    match owner {
        OwnerKey::Managed { agent_id } if !agent_id.is_nil() => {
            let agent = agent_id.to_string();
            let exists: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM managed_agents WHERE project_id=?1 AND id=?2 AND deleted=0)",
                params![project,agent], |r| r.get(0))?;
            if !exists { return Err(Error::Denied); }
            if let Some(p) = proof {
                let slot = format!("agent:{agent}");
                if p.slot != slot && !p.slot.strip_prefix(&slot).and_then(|s| s.strip_prefix(":task:"))
                    .is_some_and(|s| Uuid::parse_str(s).is_ok_and(|id| !id.is_nil())) { return Err(Error::Denied); }
            }
            Ok(Scope { project, agent: agent.into(), occupancy: String::new(), endpoint:"", durable:String::new(), tab:"", file:"" })
        }
        OwnerKey::Native { agent_id, occupancy_id } if valid_id(agent_id) && !occupancy_id.is_nil() => {
            let p = proof.filter(|p| p.pane == *agent_id).ok_or(Error::Denied)?;
            Ok(Scope { project, agent: agent_id.as_str().into(), occupancy: occupancy_id.to_string(), endpoint:&p.endpoint,
                durable:p.durable.to_string(), tab:&p.tab, file:&p.file })
        }
        _ => Err(Error::Denied),
    }
}

fn load(db: &Connection, s: &Scope<'_>) -> Result<OwnerDocument, Error> {
    let row = db.query_row(
        "SELECT document FROM owner_context_documents WHERE project_id=?1 AND agent_id=?2 AND occupancy=?3 AND endpoint=?4 AND durable=?5",
        params![s.project,s.agent,s.occupancy,s.endpoint,s.durable], |row| Ok(match row.get_ref(0)? {
            ValueRef::Text(bytes) if bytes.len() <= MAX_DOCUMENT => serde_json::from_slice::<OwnerDocument>(bytes).ok(),
            _ => None,
        })).optional()?;
    match row {
        None => Ok(OwnerDocument::default()),
        Some(Some(doc)) if doc.origins.is_empty() && doc.applied_revision.is_none() && doc.connected.is_none()
            && doc.live.is_none() && doc.live_scope.is_none() && !doc.live_unchanged
            && doc.presets.is_none() && doc.preset.is_none() => Ok(doc),
        _ => Err(Error::Unavailable),
    }
}

fn change(doc: &mut OwnerDocument, action: Operation, proof: Option<&OwnerProof>) -> Result<(), Error> {
    match action {
        Operation::Read => return Err(Error::Invalid),
        Operation::Add { text } if valid_text(&text) && doc.notes.len() < MAX_NOTES => {
            doc.notes.push(Note { id: Uuid::new_v4(), text });
        }
        Operation::Replace { id, text } if valid_text(&text) => {
            doc.notes.iter_mut().find(|n| n.id == id).ok_or(Error::Invalid)?.text = text;
        }
        Operation::Remove { id } => {
            let index = doc.notes.iter().position(|n| n.id == id).ok_or(Error::Invalid)?;
            doc.notes.remove(index);
        }
        Operation::Exclude { session_id, origin_id } if valid_id(&session_id) && valid_id(&origin_id) => {
            // verify_owner selected this exact safely disclosed origin, not just a session.
            if proof.is_none() { return Err(Error::Denied); }
            let exclusion = Exclusion { session_id, origin_id };
            if doc.exclusions.len() >= MAX_EXCLUSIONS || doc.exclusions.contains(&exclusion) { return Err(Error::Invalid); }
            doc.exclusions.push(exclusion);
        }
        Operation::Restore { session_id, origin_id } => {
            let index = doc.exclusions.iter().position(|e| e.session_id == session_id && e.origin_id == origin_id).ok_or(Error::Invalid)?;
            doc.exclusions.remove(index);
        }
        _ => return Err(Error::Invalid),
    }
    doc.revision = doc.revision.checked_add(1).ok_or(Error::Unavailable)?;
    Ok(())
}

fn transact(path: &Path, project: Uuid, owner: &OwnerKey, expected: Option<u64>, action: Operation, proof: Option<&OwnerProof>) -> Result<OwnerDocument, Error> {
    let read = matches!(action, Operation::Read);
    if read == expected.is_some() { return Err(Error::Invalid); }
    let mut db = Connection::open_with_flags(path, if read { OpenFlags::SQLITE_OPEN_READ_ONLY } else { OpenFlags::SQLITE_OPEN_READ_WRITE })?;
    db.busy_timeout(Duration::from_millis(400))?;
    let tx = db.transaction_with_behavior(if read { TransactionBehavior::Deferred } else { TransactionBehavior::Immediate })?;
    let s = authorize(&tx, project, owner, proof)?;
    let mut doc = load(&tx, &s)?;
    if let Some(expected) = expected {
        if doc.revision != expected { return Err(Error::Conflict); }
        change(&mut doc, action, proof)?;
        store_policy(&tx, &s, &doc)?;
    }
    if proof.is_some_and(|p| !p.current()) { return Err(Error::Denied); }
    tx.commit()?;
    Ok(doc)
}

fn store_policy(tx: &Connection, s: &Scope<'_>, doc: &OwnerDocument) -> Result<(), Error> {
    let encoded = serde_json::to_string(&doc.policy()).map_err(|_| Error::Unavailable)?;
    if encoded.len() > MAX_DOCUMENT { return Err(Error::Invalid); }
    tx.execute(
        "INSERT INTO owner_context_documents(project_id,agent_id,occupancy,endpoint,durable,tab,session_file,document)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(project_id,agent_id,occupancy,endpoint,durable)
         DO UPDATE SET tab=excluded.tab,session_file=excluded.session_file,document=excluded.document",
        params![s.project,s.agent,s.occupancy,s.endpoint,s.durable,s.tab,s.file,encoded])?;
    Ok(())
}

/// An idle managed owner needs membership, not a running task. A native caller
/// without a fresh proof is always rejected (use the proof-taking entry below).
pub(crate) fn runtime_document(database: &Path, project_id: Uuid, owner: &OwnerKey) -> Result<OwnerDocument, InspectionError> {
    Ok(transact(database, project_id, owner, None, Operation::Read, None)?)
}

pub(crate) fn runtime_document_for_proof(database: &Path, project_id: Uuid, owner: &OwnerKey, proof: &OwnerProof) -> Result<OwnerDocument, InspectionError> {
    Ok(transact(database, project_id, owner, None, Operation::Read, Some(proof))?)
}

fn sole_candidate(db: &Connection, scope: &Scope<'_>, runtime: Uuid) -> rusqlite::Result<bool> {
    if scope.occupancy.is_empty() {
        db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM project_managed_runtimes
             WHERE project_id=?1 AND runtime_id!=?2 AND (slot_key=?3 OR slot_key GLOB (?3 || ':task:*'))
               AND COALESCE(json_extract(evidence,'$.phase'),'') NOT IN ('cleaned','externally_closed'))",
            params![scope.project, runtime.to_string(), format!("agent:{}",scope.agent)], |r| r.get(0))
    } else {
        db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM project_managed_runtimes
             WHERE project_id=?1 AND runtime_id!=?2 AND json_extract(evidence,'$.pane')=?3
               AND json_extract(evidence,'$.identity.endpoint')=?4 AND json_extract(evidence,'$.identity.workspace_durable_id')=?5
               AND COALESCE(json_extract(evidence,'$.phase'),'') NOT IN ('cleaned','externally_closed'))",
            params![scope.project, runtime.to_string(), scope.agent, scope.endpoint, scope.durable], |r| r.get(0))
    }
}

/// A live body may not be selected from several plausible sessions. An
/// unsupported or not-yet-enrolled sibling has no socket but still counts.
pub(crate) fn sample_scope(database: &Path, proof: &OwnerProof, request_live: bool) -> Result<bool, Error> {
    let mut db = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_millis(400))?;
    let tx = db.transaction()?;
    let scope = authorize(&tx, proof.project, &proof.owner, Some(proof))?;
    let unique = request_live && sole_candidate(&tx, &scope, proof.runtime)?;
    tx.commit()?;
    Ok(unique)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedPolicy { revision: u64, notes: Vec<String> }

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortableContext { format: String, native: serde_json::Value, notes: Vec<String> }

fn target_notes(notes: Vec<String>) -> Result<Vec<Note>, Error> {
    if notes.len() > MAX_NOTES || notes.iter().any(|s| !valid_text(s)) { return Err(Error::Invalid); }
    let notes: Vec<_> = notes.into_iter().map(|text| Note { text, id: Uuid::new_v4() }).collect();
    let encoded = serde_json::to_vec(&Policy { revision: u64::MAX, notes: &notes, exclusions: &[] }).map_err(|_| Error::Invalid)?;
    if encoded.len() > MAX_DOCUMENT { return Err(Error::Invalid); }
    Ok(notes)
}

fn replace_policy(database: &Path, proof: &OwnerProof, notes: Vec<Note>) -> Result<(), Error> {
    let mut db = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_millis(400))?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let scope = authorize(&tx, proof.project, &proof.owner, Some(proof))?;
    let mut doc = load(&tx, &scope)?;
    doc.revision = doc.revision.checked_add(1).ok_or(Error::Unavailable)?;
    doc.notes = notes;
    doc.exclusions.clear(); // Source exclusions are already materialized in the imported working context.
    store_policy(&tx, &scope, &doc)?;
    if !proof.current() { return Err(Error::Denied); }
    tx.commit()?;
    Ok(())
}

// The private broker serializes operator mutations. Native journaling and the
// policy DB are separate durability domains: never acknowledge an import if
// either confirmation is lost, and never replay it on an ambiguous response.
pub(super) async fn preset_operation(database: &Path, workdir: &Path, request: OwnerRequest) -> Result<OwnerDocument, Error> {
    use super::presets;
    use serde_json::from_value;
    const FORMAT: &str = "trackr.context-preset/1";
    let OwnerRequest { project_id, owner, expected_revision, action } = request;
    if expected_revision.is_some() { return Err(Error::Invalid); }
    let dir = workdir.to_owned();
    let mut receipt = OwnerDocument::default();
    match action {
        Operation::ListPresets => {
            let proof = if matches!(owner, OwnerKey::Native { .. }) || super::requires_private_owner() {
                Some(seats::verify_owner(database, project_id, &owner, None).await.ok_or(Error::Unavailable)?.0)
            } else { None };
            transact(database, project_id, &owner, None, Operation::Read, proof.as_ref())?;
            receipt.presets = Some(tokio::task::spawn_blocking(move || presets::list(&dir)).await.map_err(|_| Error::Unavailable)??);
        }
        Operation::SavePreset { name, session_id, stamp } => {
            if !presets::valid_name(&name) { return Err(Error::Invalid); }
            let mut native = seats::export_preset(database, project_id, &owner, &session_id, &stamp).await?;
            let policy: CapturedPolicy = from_value(native.as_object_mut().and_then(|o| o.remove("ownerPolicy")).ok_or(Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            // A revision belongs to the captured owner only. Never write it into another owner's policy.
            let CapturedPolicy { revision: _source_revision, notes } = policy;
            let filename = format!("{name}.zip");
            tokio::task::spawn_blocking(move || {
                presets::save(&dir, &name, &PortableContext { format: FORMAT.into(), native, notes })
            }).await.map_err(|_| Error::Unknown)??;
            receipt.preset = Some(filename);
        }
        Operation::LoadPreset { name, session_id, stamp } => {
            if !presets::valid_name(&name) { return Err(Error::Invalid); }
            let filename = format!("{name}.zip");
            let context: PortableContext = tokio::task::spawn_blocking(move || {
                from_value(presets::load(&dir, &name)?).map_err(|_| Error::Invalid)
            }).await.map_err(|_| Error::Unavailable)??;
            if context.format != FORMAT || !context.native.is_object() { return Err(Error::Invalid); }
            let notes = target_notes(context.notes)?;
            let proof = seats::import_preset(database, project_id, &owner, &session_id, &stamp, &context.native).await?;
            replace_policy(database, &proof, notes).map_err(|_| Error::Unknown)?;
            receipt.preset = Some(filename);
        }
        _ => return Err(Error::Invalid),
    }
    Ok(receipt)
}

pub(super) async fn operate(database: &Path, request: OwnerRequest) -> Result<OwnerDocument, Error> {
    let OwnerRequest { project_id, owner, expected_revision, action } = request;
    let live_edit = matches!(action, Operation::SaveLive { .. });
    let following = matches!(action, Operation::ReadSince { .. });
    let reading = matches!(action, Operation::Read) || following;
    if (reading || live_edit) == expected_revision.is_some() { return Err(Error::Invalid); }
    let origin = match &action {
        Operation::Exclude { session_id, origin_id } => {
            if !valid_id(session_id) || !valid_id(origin_id) { return Err(Error::Invalid); }
            Some((session_id.as_str(),origin_id.as_str()))
        }
        _ => None,
    };
    // Capture only the operator view; the durable transaction and all seat reads
    // are independent of this ephemeral projection. Never hold SQLite across await.
    let (proof, connected, mut origins, applied_revision, live) = if let Operation::SaveLive { session_id, stamp, id, text } = &action {
        if !valid_edit(session_id, stamp, id.as_deref(), text.as_deref()) { return Err(Error::Invalid); }
        let (proof, origins, applied, live) = seats::save_live(database, project_id, &owner, session_id, stamp, id.as_deref(), text.as_deref()).await?;
        (Some(proof), Some(true), origins, applied, live)
    } else if let Operation::ReadSince { session_id, stamp, epoch } = &action {
        if !valid_id(session_id) || !valid_id(stamp) || epoch.is_nil() { return Err(Error::Invalid); }
        let (proof, origins, applied, live) = seats::follow(database,project_id,&owner,session_id,stamp,*epoch).await?;
        (Some(proof), Some(true), origins, applied, live)
    } else if matches!(owner, OwnerKey::Native { .. }) || origin.is_some() || super::requires_private_owner() {
        let (proof, origins, applied, live) = seats::verify_owner(database, project_id, &owner, origin).await.ok_or(Error::Unavailable)?;
        (Some(proof), Some(true), origins, applied, live)
    } else {
        // No session is required for an authored managed note. An unresponsive
        // projection is unknown, not a reason to lose the edit or invent a receipt.
        let budget = if reading { Duration::from_secs(5) } else { Duration::from_millis(1500) };
        match tokio::time::timeout(budget, seats::operator_view(database, project_id, &owner)).await {
            Ok((connected, origins, applied, live, proof)) => (proof, Some(connected), origins, applied, live),
            Err(_) => (None, None, Vec::new(), None, SampledLive::default()),
        }
    };
    // The root projection already checked the exact approved bytes and text safety.
    // MAX_NOTE_BYTES limits authored edits, not reading an intact original.
    origins.retain(|o| valid_id(&o.session_id) && valid_id(&o.origin_id));
    origins.truncate(32);
    let mut doc = if reading && proof.is_none() {
        runtime_document(database, project_id, &owner).map_err(|e| match e {
            InspectionError::Denied | InspectionError::NotFound => Error::Denied, InspectionError::Internal => Error::Unavailable,
        })?
    } else if live_edit {
        // The root, not SQLite, committed the edit. Refresh the stored policy
        // under the same proof, never write live text or advance its revision.
        transact(database, project_id, &owner, None, Operation::Read, proof.as_ref()).map_err(|_| Error::Unknown)?
    } else if reading {
        transact(database, project_id, &owner, None, Operation::Read, proof.as_ref())?
    } else {
        // An ordinary managed policy CAS does not depend on a connected root.
        let required = matches!(owner, OwnerKey::Native { .. }) || origin.is_some() || super::requires_private_owner();
        transact(database, project_id, &owner, expected_revision, action, proof.as_ref().filter(|_| required))?
    };
    if live.scope.is_some() {
        if proof.as_ref().is_some_and(|p| p.uniquely_current() && sample_scope(database,p,true).unwrap_or(false)) {
            doc.live = live.context;
            doc.live_scope = live.scope;
            doc.live_unchanged = live.unchanged;
        } else if following { return Err(Error::Denied); }
        else if live_edit { return Err(Error::Unknown); }
    }
    doc.origins = origins;
    doc.connected = connected;
    doc.applied_revision = applied_revision.filter(|r| *r <= doc.revision);
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{project_saves, store, types::{CreateManagedAgent, DEFAULT_PROJECT_ID}};
    use std::{fs, path::PathBuf};

    struct Fixture {
        root: tempfile::TempDir,
        path: PathBuf,
        a: OwnerKey,
        b: OwnerKey,
    }
    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("owner.sqlite");
            store::test_initialize(&path).unwrap();
            let agent = || {
                let row = store::create_managed_agent_in(&path, DEFAULT_PROJECT_ID, CreateManagedAgent {
                    name: "same name".into(), model: "provider/model".into(), color: "#abcdef".into(),
                }).unwrap();
                OwnerKey::Managed { agent_id: row.id }
            };
            let (a, b) = (agent(), agent());
            Self { root, path, a, b }
        }
        fn apply(&self, owner: &OwnerKey, revision: u64, action: Operation) -> Result<OwnerDocument, Error> {
            transact(&self.path, DEFAULT_PROJECT_ID, owner, Some(revision), action, None)
        }
        fn read(&self, owner: &OwnerKey) -> OwnerDocument {
            runtime_document(&self.path, DEFAULT_PROJECT_ID, owner).unwrap()
        }
    }

    #[tokio::test]
    async fn a_foreign_owner_cannot_list_presets_or_redirect_the_library() {
        use serde_json::{Value, json};
        let f = Fixture::new();
        let req = json!({"project_id":DEFAULT_PROJECT_ID, "owner":f.a, "op":"list_presets"});
        let parse = |value| serde_json::from_value::<OwnerRequest>(value);
        let list = |value| preset_operation(&f.path, f.root.path(), parse(value).unwrap());
        let mut foreign = req.clone();
        foreign["project_id"] = json!(Uuid::new_v4());
        assert!(matches!(list(foreign).await, Err(Error::Denied)));
        assert!(!f.root.path().join("ContextPresets").exists());
        assert_eq!(list(req.clone()).await.unwrap().presets, Some(Vec::new()));
        for fields in [json!({"op":"read","name":"archive"}), json!({"op":"list_presets","name":null}),
            json!({"op":"load_preset","name":"../escape","session_id":"here","stamp":"now"}),
            json!({"op":"save_preset","name":"Lean","session_id":"here","stamp":"now","expected_revision":null}),
            json!({"op":"load_preset","name":"Lean","session_id":"here"})] {
            let mut bad: Value = req.clone();
            bad.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
            assert!(parse(bad).is_err());
        }
    }

    #[test]
    fn nonterminal_ledger_sibling_is_ambiguous_without_a_second_registered_socket() {
        let f = Fixture::new();
        let db = Connection::open(&f.path).unwrap();
        let s = authorize(&db, DEFAULT_PROJECT_ID, &f.a, None).unwrap();
        let other = authorize(&db, DEFAULT_PROJECT_ID, &f.b, None).unwrap();
        let runtime = Uuid::new_v4();
        let slot = format!("agent:{}:task:{}", s.agent, Uuid::new_v4());
        let insert = |project: &str, slot: &str, id: Uuid| {
            db.execute("INSERT INTO project_managed_runtimes VALUES(?1,?2,?3,'{\"phase\":\"running\"}','[]')",
                params![project,slot,id.to_string()]).unwrap();
        };
        insert(&s.project,&format!("agent:{}",s.agent),runtime);
        insert(&Uuid::new_v4().to_string(),&slot,Uuid::new_v4());
        insert(&s.project,&format!("agent:{}:task:{}",other.agent,Uuid::new_v4()),Uuid::new_v4());
        assert!(sole_candidate(&db,&s,runtime).unwrap());
        let sibling = Uuid::new_v4();
        insert(&s.project,&slot,sibling);
        assert!(!sole_candidate(&db,&s,runtime).unwrap());
        db.execute("UPDATE project_managed_runtimes SET evidence='{\"phase\":\"externally_closed\"}' WHERE runtime_id=?1",
            [sibling.to_string()]).unwrap();
        assert!(sole_candidate(&db,&s,runtime).unwrap());
    }

    #[test]
    fn live_requests_require_exact_scope_and_distinguish_omission_from_null() {
        use serde_json::{Value, json};
        let base = json!({"op":"save_live","project_id":DEFAULT_PROJECT_ID,"owner":{"kind":"managed","agent_id":Uuid::new_v4()},
            "session_id":"root","stamp":"actual-stamp"});
        let request = |fields: Value| {
            let mut wire = base.clone();
            wire.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
            serde_json::from_value::<OwnerRequest>(wire)
        };
        for fields in [json!({"text":"append"}), json!({"id":"context_notes","text":"replace"}), json!({"id":"context_notes"})] {
            let wire = serde_json::to_value(request(fields.clone()).unwrap()).unwrap();
            assert!(!wire.as_object().unwrap().contains_key("expected_revision"));
            for key in ["id", "text"] { assert_eq!(wire.get(key), fields.get(key)); }
            assert!(serde_json::from_value::<OwnerRequest>(wire).is_ok());
        }
        for bad in [json!({}), json!({"id":null,"text":"add"}), json!({"id":"a","text":null}),
            json!({"text":"x","expected_revision":null}), json!({"id":"x","expected_revision":0}),
            json!({"id":"","text":"a"}), json!({"text":"x","stamp":""}), json!({"id":"x","session_id":null}),
            json!({"text":"\u{001b}"}), json!({"text":"x".repeat(MAX_LIVE_BYTES + 1)}),
            json!({"id":"a","origin_id":"unrelated"}), json!({"grant":"wrong channel","text":"x"})] {
            assert!(request(bad).is_err());
        }
        for missing in ["stamp","session_id"] {
            let mut wire = base.clone();
            wire["text"] = json!("test");
            wire.as_object_mut().unwrap().remove(missing);
            assert!(serde_json::from_value::<OwnerRequest>(wire).is_err());
        }
        assert!(request(json!({"text":"x".repeat(MAX_LIVE_BYTES)})).is_ok());
    }

    #[tokio::test]
    async fn follow_request_is_read_only_and_never_selects_another_root() {
        use serde_json::json;
        let f = Fixture::new();
        let base = json!({"op":"read_since","project_id":DEFAULT_PROJECT_ID,"owner":f.a,"session_id":"root","stamp":"rev","epoch":Uuid::new_v4()});
        let request: OwnerRequest = serde_json::from_value(base.clone()).unwrap();
        assert!(matches!(operate(&f.path,request).await,Err(Error::Denied)));
        for field in ["session_id","stamp","epoch"] {
            let mut wire = base.clone();
            wire.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<OwnerRequest>(wire).is_err());
        }
        for (key, value) in [("epoch",json!(Uuid::nil())),("id",json!("message_tip")),("expected_revision",json!(null)),
            ("op",json!("save_live")),("op",json!("read"))] {
            let mut wire = base.clone();
            wire[key] = value;
            assert!(serde_json::from_value::<OwnerRequest>(wire).is_err());
        }
    }

    #[test]
    fn private_loaded_snapshot_rejects_partial_unbounded_and_protected_data() {
        use serde_json::{Value,json};
        let row = |category: &str, raw: Value| json!({"category":category,"label":"Loaded","raw":raw,
            "timestamp_ms":null,"estimate":null,"tool":null,"truncated":false});
        let body = json!({"session_id":"a","stamp":"s","entries":[],"edit_guards":[],"snapshot":{
            "categories":[{"id":"user","estimate":null},{"id":"reasoning","estimate":9}],
            "entries":[row("user",json!("private")),row("reasoning",Value::Null)], "window":{
            "capacity":90,"used":10,"threshold":80,"headroom":70,"reserve":10,"free":80}}});
        let valid = |v: Value| serde_json::from_value::<LiveContext>(v).is_ok_and(|s| s.valid());
        assert!(valid(body.clone()));
        for (path, key) in [("","edit_guards"), ("","snapshot"), ("/snapshot","entries"), ("/snapshot","categories"), ("/snapshot","window"),
            ("/snapshot/categories/0","estimate"), ("/snapshot/window","headroom"),
            ("/snapshot/entries/0","raw"), ("/snapshot/entries/0","estimate"), ("/snapshot/entries/0","tool"),
            ("/snapshot/entries/0","timestamp_ms"), ("/snapshot/entries/0","truncated")] {
            let mut bad = body.clone();
            bad.pointer_mut(path).unwrap().as_object_mut().unwrap().remove(key);
            assert!(!valid(bad), "accepted missing {path}/{key}");
        }
        for (path,value) in [("/snapshot/entries/0/truncated",json!(true)),("/snapshot/entries/1/raw",json!("provider hidden")),
            ("/snapshot/categories/1/id",json!("user")),("/snapshot/categories/1/id",json!("missing")),
            ("/snapshot/entries/1/category",json!("user")),("/snapshot/entries/0/category",json!("free")),
            ("/snapshot/entries/0/raw",json!("x".repeat(4 * 1024 * 1024 + 1))),("/snapshot/window/used",json!(-1)),
            ("/snapshot/window/headroom",json!(900)),("/snapshot/entries/0/timestamp_ms",json!(u64::MAX)),
            ("/snapshot/entries/0/raw",json!("unsafe\u{001b}raw")),("/snapshot/entries/1/label",json!(""))] {
            let mut bad = body.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(!valid(bad), "accepted invalid {path}");
        }
        let mut oversized = body;
        oversized["snapshot"]["entries"] = Value::Array(vec![row("user",Value::Null);4097]);
        assert!(!valid(oversized));
    }

    #[tokio::test]
    async fn missing_live_root_never_writes_policy_and_public_grant_cannot_request_it() {
        use serde_json::json;
        let f = Fixture::new();
        let doc = f.apply(&f.a, 0, Operation::Add { text:"policy".into() }).unwrap();
        let request = OwnerRequest { project_id:DEFAULT_PROJECT_ID, owner:f.a.clone(), expected_revision:None,
            action:Operation::SaveLive { session_id:"absent".into(), stamp:"old".into(), id:None, text:Some("private notebook".into()) } };
        assert!(matches!(operate(&f.path,request).await, Err(Error::Unavailable)));
        let mut reopened = f.read(&f.a);
        assert_eq!(reopened.revision, doc.revision);
        assert_eq!(reopened.notes.len(), 1);
        assert!(reopened.live.is_none());
        reopened.live = Some(LiveContext { session_id:"s".into(), stamp:"private stamp".into(),
            entries:vec![LiveEntry { id:"context_notes".into(), label:"Notebook".into(), text:"private notebook".into() }],
            edit_guards:vec![EditGuard { id:"context_notes".into(), category_stamp:"ab".repeat(32), fence:"cd".repeat(32) },
                EditGuard { id:"add".into(), category_stamp:"ab".repeat(32), fence:"ef".repeat(32) }],
            snapshot: LoadedSnapshot { window: None, categories: vec![ContextCategory { id:"system_context".into(), estimate:None }],
                entries:vec![ContextEntry { category:"system_context".into(), label:"Notebook".into(), raw:Some("private snapshot".into()),
                    timestamp_ms:None, estimate:None, tool:None, truncated:false }] } });
        assert_eq!(serde_json::to_value(reopened.policy()).unwrap(), serde_json::to_value(doc).unwrap());
        let read = json!({"owner":f.a,"grant":"scoped-public-grant"});
        assert!(serde_json::from_value::<crate::inspection::ContextReadRequest>(read.clone()).is_ok());
        for field in [json!({"live":true}), json!({"op":"read_live"}), json!({"op":"save_live","stamp":"s","text":"other"})] {
            let mut value = read.clone();
            value.as_object_mut().unwrap().extend(field.as_object().unwrap().clone());
            assert!(serde_json::from_value::<crate::inspection::ContextReadRequest>(value).is_err());
        }
    }

    #[test]
    fn taskless_notes_survive_reopen_not_export_or_deletion() {
        let f = Fixture::new();
        let text = "private synthetic note — \r\n**raw**\t";
        let saved = f.apply(&f.a, 0, Operation::Add { text: text.into() }).unwrap();
        assert_eq!(saved.revision, 1);
        let id = saved.notes[0].id;
        store::initialize(&f.path).unwrap();
        let reopened = f.read(&f.a);
        assert_eq!((reopened.notes[0].id, reopened.notes[0].text.as_str()), (id, text));
        assert!(reopened.origins.is_empty() && reopened.applied_revision.is_none() && reopened.connected.is_none());
        assert!(f.read(&f.b).notes.is_empty());
        let saves = f.root.path().join("saves");
        let archive = project_saves::save(&f.path, &saves, DEFAULT_PROJECT_ID).unwrap();
        assert!(!fs::read_to_string(saves.join(&archive.filename)).unwrap().contains("private synthetic"));
        let copy = project_saves::load(&f.path, &saves, &archive.filename).unwrap().project.id;
        assert!(matches!(runtime_document(&f.path, copy, &f.a), Err(InspectionError::Denied)));
        for agent in store::list_managed_agents_in(&f.path, copy).unwrap().agents {
            assert_eq!(runtime_document(&f.path, copy, &OwnerKey::Managed { agent_id: agent.id }).unwrap().revision, 0);
        }
        let OwnerKey::Managed { agent_id } = f.a else { unreachable!() };
        store::delete_managed_agent_in(&f.path, DEFAULT_PROJECT_ID, agent_id).unwrap();
        assert!(matches!(runtime_document(&f.path, DEFAULT_PROJECT_ID, &f.a), Err(InspectionError::Denied)));
        let db = Connection::open(&f.path).unwrap();
        assert_eq!(db.query_row("SELECT COUNT(*) FROM owner_context_documents", [], |r| r.get::<_,u64>(0)).unwrap(), 0);
    }

    #[test]
    fn concurrent_expected_revision_has_one_winner_and_empty_revisions_persist() {
        use std::sync::Barrier;
        let f = Fixture::new();
        let doc = f.apply(&f.a, 0, Operation::Add { text: "initial".into() }).unwrap();
        let id = doc.notes[0].id;
        let start = Barrier::new(2);
        let replace = |text: &str| {
            start.wait();
            f.apply(&f.a, 1, Operation::Replace { id, text: text.into() })
                .map(|d| (d.revision,d.notes.into_iter().next().unwrap().text))
        };
        let results = std::thread::scope(|scope| {
            let other = scope.spawn(|| replace("first"));
            let second = replace("second");
            [other.join().unwrap(), second]
        });
        assert_eq!(results.iter().filter(|r| matches!(r, Err(Error::Conflict))).count(), 1);
        let winner = results.into_iter().find_map(Result::ok).unwrap();
        assert_eq!(winner.0, 2);
        let doc = f.read(&f.a);
        assert_eq!(doc.notes[0].text, winner.1);
        assert!(matches!(f.apply(&f.b, 0, Operation::Remove { id }), Err(Error::Invalid)));
        let doc = f.apply(&f.a, 2, Operation::Remove { id }).unwrap();
        assert!(doc.notes.is_empty());
        assert_eq!(f.read(&f.a).revision, 3);
        assert!(matches!(f.apply(&f.a, 2, Operation::Add { text: "stale".into() }), Err(Error::Conflict)));
    }

    #[test]
    fn rejects_over_limit_and_unattested_originals_without_advancing() {
        let f = Fixture::new();
        for text in ["".into(), "\x1b[2J".into(), "x".repeat(MAX_NOTE_BYTES + 1)] {
            assert!(matches!(f.apply(&f.a, 0, Operation::Add { text }), Err(Error::Invalid)));
        }
        assert!(matches!(f.apply(&f.a, 0, Operation::Exclude { session_id: "session".into(), origin_id: "origin".into() }), Err(Error::Denied)));
        let native = OwnerKey::Native { agent_id: "p1".into(), occupancy_id: Uuid::new_v4() };
        assert!(matches!(runtime_document(&f.path, DEFAULT_PROJECT_ID, &native), Err(InspectionError::Denied)));
        assert!(matches!(f.apply(&native, 0, Operation::Add { text: "no proof".into() }), Err(Error::Denied)));
        assert!(matches!(transact(&f.path, DEFAULT_PROJECT_ID, &f.a, None, Operation::Remove { id: Uuid::new_v4() }, None), Err(Error::Invalid)));
        assert_eq!(f.read(&f.a).revision, 0);
        // Encoded JSON can reach the document limit before the count/UTF-8 limits.
        let text = "\"".repeat(MAX_NOTE_BYTES);
        for rev in 0..5 { f.apply(&f.a, rev, Operation::Add { text: text.clone() }).unwrap(); }
        assert!(matches!(f.apply(&f.a, 5, Operation::Add { text }), Err(Error::Invalid)));
        assert_eq!(f.read(&f.a).revision, 5);
    }

    #[tokio::test]
    async fn peer_checked_frames_pin_origin_and_separate_mint_from_owner_cas() {
        use tokio::{io::AsyncWriteExt, net::UnixStream};
        let f = Fixture::new();
        let uid = unsafe { libc::geteuid() };
        let url = "http://127.0.0.1:12345";
        async fn exchange(f: &Fixture, uid: u32, url: &str, payload: &serde_json::Value) -> Option<serde_json::Value> {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            let mut request = serde_json::to_vec(payload).unwrap();
            request.push(b'\n');
            client.write_all(&request).await.unwrap();
            crate::inspection::handle_operator_peer(&mut server, crate::inspection::PeerAccess::Operator(uid), &f.path, f.path.parent().unwrap(), url, Some(url)).await?;
            serde_json::from_slice(&seats::frame(&mut client, 128 * 1024).await.unwrap()).ok()
        }
        let mut payload = serde_json::json!({"v":"trackr.owner/1","api_url":url,
            "request":{"project_id":DEFAULT_PROJECT_ID,"owner":f.a,"expected_revision":0,"op":"add","text":"synthetic marker"}});
        assert!(exchange(&f, uid.wrapping_add(1), url, &payload).await.is_none());
        assert_eq!(exchange(&f, uid, "http://127.0.0.1:1", &payload).await.unwrap()["error"], "denied");
        let saved = exchange(&f, uid, url, &payload).await.unwrap();
        assert_eq!(saved["document"]["revision"], 1);
        assert_eq!(saved["document"]["connected"], false);
        assert_eq!(exchange(&f, uid, url, &payload).await.unwrap(), serde_json::json!({"v":"trackr.owner/1","error":"conflict"}));
        payload["request"]["op"] = "read".into(); // extra `text` is not allowed
        assert_eq!(exchange(&f, uid, url, &payload).await.unwrap()["error"], "invalid");
        let mint = serde_json::json!({"project_id":DEFAULT_PROJECT_ID,"task_id":Uuid::new_v4(),"owner":f.a});
        assert_eq!(exchange(&f, uid, url, &mint).await.unwrap(), serde_json::json!({"status":"denied"}));
    }

    #[test]
    fn native_namespace_and_tombstone_do_not_follow_a_recycled_pane() {
        let f = Fixture::new();
        let db = Connection::open(&f.path).unwrap();
        let scope = Scope { project: DEFAULT_PROJECT_ID.to_string(), agent: "p1".into(),
            occupancy: Uuid::new_v4().to_string(), endpoint: "/synthetic/socket", durable: Uuid::new_v4().to_string(),
            tab: "t1", file: "/synthetic/old-session" };
        let doc = OwnerDocument { revision: 7, notes: vec![Note { id: Uuid::new_v4(), text: "before replacement".into() }],
            ..OwnerDocument::default() };
        db.execute("INSERT INTO owner_context_documents VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![scope.project,scope.agent,scope.occupancy,scope.endpoint,scope.durable,scope.tab,scope.file,
                    serde_json::to_string(&doc).unwrap()]).unwrap();
        let mut other = Scope { project: scope.project.clone(), agent: scope.agent.clone(), occupancy: Uuid::new_v4().to_string(),
            endpoint: scope.endpoint, durable: scope.durable.clone(), tab: scope.tab, file: "/synthetic/replacement" };
        assert_eq!(load(&db, &other).unwrap().revision, 0);
        other.occupancy.clone_from(&scope.occupancy);
        other.durable = Uuid::new_v4().to_string();
        assert_eq!(load(&db, &other).unwrap().revision, 0);
        let tombstone = |file| db.execute("INSERT INTO native_agent_deletions VALUES(?1,?2,?3,?4,?5,?6)",
            params![scope.project,scope.endpoint,scope.durable,scope.agent,scope.tab,file]).unwrap();
        tombstone(other.file);
        assert_eq!(load(&db, &scope).unwrap().revision, 7);
        tombstone(scope.file);
        assert_eq!(load(&db, &scope).unwrap().revision, 0);
    }
}
