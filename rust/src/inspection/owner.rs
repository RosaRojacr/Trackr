//! Private operator intent. A document is independent of tasks and never part of a board save.
pub mod authored;
mod request;
mod category_preset;

pub use request::{Media, RequestAction, RequestEdit, RequestEffect, RequestInputs, RequestKind, RequestRow, MAX_REQUEST_MEDIA, MAX_REQUEST_TEXT};

use std::{borrow::Cow, collections::BTreeMap, path::{Path, PathBuf}, time::Duration};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params, types::ValueRef};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use super::{ContextCategory, ContextEntry, ContextWindow, InspectionError, OperatorProjection};
use crate::executor::inspection::{self as seats, OwnerProof};
use super::presets::Collection;

pub const MAX_NOTE_BYTES: usize = super::MAX_TEXT;
pub const MAX_LIVE_BYTES: usize = 16 * 1024;
pub(crate) const ROOT_SAMPLE_FRAME: usize = 8 * 1024 * 1024;
// Also carries the stored policy and already-authorized origin projection.
pub(crate) const OPERATOR_REPLY_LIMIT: usize = ROOT_SAMPLE_FRAME + 1024 * 1024;
const MAX_DOCUMENT: usize = 48 * 1024;
const MAX_NOTES: usize = 32;
const MAX_EXCLUSIONS: usize = 64;
const MAX_ID: usize = 256;
const LOADED_CATEGORY_IDS: [&str; 12] = ["system", "instructions", "skills", "builtin", "custom", "user",
    "assistant", "reasoning", "tool_calls", "tool_results", "tool_definitions", "system_context"];

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerKey {
    Managed { agent_id: Uuid },
    Native { agent_id: String, occupancy_id: Uuid },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CategoryDestination { Root, Category { id: Uuid } }

impl<'de> Deserialize<'de> for CategoryDestination {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // A struct variant also checks unexpected fields on the virtual root.
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
        enum Wire { Root {}, Category { id: Uuid } }
        match Wire::deserialize(d)? {
            Wire::Root {} => Ok(Self::Root),
            Wire::Category { id } if !id.is_nil() => Ok(Self::Category { id }),
            _ => Err(serde::de::Error::custom("Invalid category destination")),
        }
    }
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
    Author { change: authored::Change },
    RenameBuiltinCategory { category: String, name: String },
    ListPresets,
    SavePreset { name: String, session_id: String, stamp: String },
    LoadPreset { name: String, session_id: String, stamp: String },
    ListCategoryPresets,
    SaveCategoryPreset { name: String, category_id: Uuid, session_id: String, stamp: String },
    LoadCategoryPreset { name: String, destination: CategoryDestination, session_id: String, stamp: String },
    EditRequestInput { session_id: String, stamp: String, request_edit: RequestEdit },
    SaveLive {
        session_id: String, stamp: String,
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")] text: Option<String>,
    },
}
impl Operation {
    pub(crate) fn operator_wire(&self) -> &'static str {
        match self {
            Self::SaveLive { .. } => "trackr.owner.live-write/2",
            Self::EditRequestInput { .. } => "trackr.owner.request-write/1",
            _ => super::OWNER_WIRE,
        }
    }
    pub(crate) fn is_preset(&self) -> bool {
        self.list_collection().is_some() || matches!(self, Self::SavePreset { .. } | Self::LoadPreset { .. }
            | Self::SaveCategoryPreset { .. } | Self::LoadCategoryPreset { .. })
    }
    pub(super) fn list_collection(&self) -> Option<Collection> {
        match self {
            Self::ListPresets => Some(Collection::Session),
            Self::ListCategoryPresets => Some(Collection::Category),
            _ => None,
        }
    }
    pub(crate) fn preset_listing_directory(&self) -> Option<&'static str> { self.list_collection().map(Collection::dirname) }
    pub(crate) fn paper_read(&self) -> bool { matches!(self, Self::Read | Self::ReadSince { .. }) }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "RequestFields")]
pub struct OwnerRequest {
    pub project_id: Uuid,
    pub owner: OwnerKey,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    /// A durable edit opened on a live paper must not follow a replacement root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_scope: Option<LiveScope>,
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
    expected_revision: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    expected_scope: Option<LiveScope>,
    op: String,
    #[serde(default, deserialize_with = "present")] id: Option<String>,
    #[serde(default, deserialize_with = "present")] text: Option<String>,
    #[serde(default, deserialize_with = "present")] session_id: Option<String>,
    #[serde(default, deserialize_with = "present")] origin_id: Option<String>,
    #[serde(default, deserialize_with = "present")] stamp: Option<String>,
    #[serde(default, deserialize_with = "present")] epoch: Option<Uuid>,
    #[serde(default, deserialize_with = "present")] name: Option<String>,
    #[serde(default, deserialize_with = "present")] category: Option<String>,
    #[serde(default, deserialize_with = "present")] category_id: Option<Uuid>,
    #[serde(default, deserialize_with = "present")] destination: Option<CategoryDestination>,
    #[serde(default, deserialize_with = "present")] change: Option<authored::Change>,
    #[serde(default, deserialize_with = "present")] request_edit: Option<RequestEdit>,
}
pub(crate) fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}
impl TryFrom<RequestFields> for OwnerRequest {
    type Error = &'static str;
    fn try_from(r: RequestFields) -> Result<Self, Self::Error> {
        let note_id = |s: String| Uuid::parse_str(&s).map_err(|_| "Invalid note ID");
        if r.op != "read_since" && r.epoch.is_some() { return Err("Unexpected live epoch"); }
        let named = matches!(r.op.as_str(), "save_preset" | "load_preset" | "save_category_preset" | "load_category_preset"
            | "rename_builtin_category");
        if (r.op == "save_category_preset") != r.category_id.is_some() ||
            (r.op == "load_category_preset") != r.destination.is_some() { return Err("Unexpected or missing category selector"); }
        if (r.op == "rename_builtin_category") != r.category.is_some() { return Err("Unexpected or missing built-in category"); }
        if named != r.name.is_some() { return Err("Unexpected or missing name"); }
        if (r.op == "author") != r.change.is_some() { return Err("Unexpected or missing authored change"); }
        if (r.op == "edit_request_input") != r.request_edit.is_some() { return Err("Unexpected or missing request edit"); }
        let action = match (r.op.as_str(), r.id, r.text, r.session_id, r.origin_id, r.stamp) {
            ("read", None, None, None, None, None) => Operation::Read,
            ("list_presets", None, None, None, None, None) => Operation::ListPresets,
            ("list_category_presets", None, None, None, None, None) => Operation::ListCategoryPresets,
            ("save_category_preset" | "load_category_preset", None, None, Some(session_id), None, Some(stamp))
                if valid_id(&session_id) && valid_id(&stamp) && r.expected_scope.as_ref().is_some_and(|s| s.session_id == session_id) => {
                    let name = r.name.filter(|n| super::presets::valid_name(n)).ok_or("Invalid preset name")?;
                    if r.op == "save_category_preset" {
                        let category_id = r.category_id.filter(|id| !id.is_nil()).ok_or("Invalid category ID")?;
                        Operation::SaveCategoryPreset { name, category_id, session_id, stamp }
                    } else {
                        Operation::LoadCategoryPreset { name, destination: r.destination.ok_or("Missing destination")?, session_id, stamp }
                    }
                }
            ("save_preset" | "load_preset", None, None, Some(session_id), None, Some(stamp))
                if valid_id(&session_id) && valid_id(&stamp) => {
                    let name = r.name.filter(|n| super::presets::valid_name(n)).ok_or("Invalid preset name")?;
                    if r.op == "save_preset" { Operation::SavePreset { name, session_id, stamp } }
                    else { Operation::LoadPreset { name, session_id, stamp } }
                }
            ("read_since", None, None, Some(session_id), None, Some(stamp))
                if valid_id(&session_id) && valid_id(&stamp) =>
                    Operation::ReadSince { session_id, stamp, epoch: r.epoch.filter(|e| !e.is_nil()).ok_or("Missing live epoch")? },
            ("author", None, None, None, None, None) =>
                Operation::Author { change: r.change.ok_or("Missing authored change")? },
            ("rename_builtin_category", None, None, None, None, None) => {
                let category = r.category.ok_or("Missing built-in category")?;
                let name = r.name.ok_or("Missing name")?;
                if !valid_builtin_category_name(&category, &name) { return Err("Invalid built-in category or name"); }
                Operation::RenameBuiltinCategory { category, name }
            }
            ("add", None, Some(text), None, None, None) => Operation::Add { text },
            ("replace", Some(id), Some(text), None, None, None) => Operation::Replace { id: note_id(id)?, text },
            ("remove", Some(id), None, None, None, None) => Operation::Remove { id: note_id(id)? },
            ("exclude", None, None, Some(session_id), Some(origin_id), None) => Operation::Exclude { session_id, origin_id },
            ("restore", None, None, Some(session_id), Some(origin_id), None) => Operation::Restore { session_id, origin_id },
            ("edit_request_input", None, None, Some(session_id), None, Some(stamp))
                if valid_id(&session_id) && valid_id(&stamp) && r.expected_scope.as_ref().is_some_and(|s| s.session_id == session_id) =>
                    Operation::EditRequestInput { session_id, stamp, request_edit: r.request_edit.filter(RequestEdit::valid).ok_or("Invalid request edit")? },
            ("save_live", id, text, Some(session_id), None, Some(stamp))
                if valid_edit(&session_id, &stamp, id.as_deref(), text.as_deref()) =>
                    Operation::SaveLive { session_id, stamp, id, text },
            _ => return Err("Invalid owner operation fields"),
        };
        let unguarded = action.list_collection().is_some() || matches!(action, Operation::Read | Operation::ReadSince { .. } | Operation::SaveLive { .. } | Operation::EditRequestInput { .. });
        if unguarded == r.expected_revision.is_some() { return Err("Unexpected or missing owner revision"); }
        if r.expected_scope.as_ref().is_some_and(|s| !valid_id(&s.session_id) || s.epoch.is_nil() ||
            !matches!(action, Operation::Author { .. } | Operation::Add { .. } | Operation::Replace { .. } |
                Operation::Remove { .. } | Operation::Exclude { .. } | Operation::Restore { .. } | Operation::EditRequestInput { .. }
                | Operation::RenameBuiltinCategory { .. } | Operation::SaveCategoryPreset { .. } | Operation::LoadCategoryPreset { .. })) {
            return Err("Invalid durable edit scope");
        }
        Ok(Self { project_id: r.project_id, owner: r.owner, expected_revision: r.expected_revision, expected_scope: r.expected_scope, action })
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
#[serde(from = "LiveFields")]
pub struct LiveContext {
    pub session_id: String, pub stamp: String,
    /// Independent host bodies. Without a matching edit guard they are inert bytes.
    pub entries: Vec<LiveEntry>,
    pub edit_guards: Vec<EditGuard>,
    /// Producer-attested within this snapshot only. Never join separately sampled rows.
    pub leaf_bindings: Vec<LeafBinding>,
    pub snapshot: LoadedSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_inputs: Option<RequestInputs>,
    // Solely for the old storage-client read shape; never consulted for mutation.
    #[serde(skip)] storage_read_guards: Option<Vec<EditGuard>>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeafBinding { pub entry_index: usize, pub target_id: String }

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LiveFields {
    session_id: String, stamp: String, entries: Vec<LiveEntry>, edit_guards: Vec<EditGuard>, snapshot: LoadedSnapshot,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")] leaf_bindings: Option<Vec<LeafBinding>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")] request_inputs: Option<RequestInputs>,
}
impl From<LiveFields> for LiveContext {
    fn from(f: LiveFields) -> Self {
        // Legacy hosts (and older operator brokers) have readable snapshots but no
        // versioned leaf capability. Do not promote even their "add" selector.
        let mut live = Self::from_projection(f.session_id, f.stamp, f.snapshot, f.entries, f.edit_guards, Vec::new());
        live.request_inputs = f.request_inputs;
        if let Some(bindings) = f.leaf_bindings { live.leaf_bindings = bindings; }
        else { live.storage_read_guards = Some(std::mem::take(&mut live.edit_guards)); }
        live
    }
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
    /// Only the attested owner sample may return these. Older hosts omit the
    /// field: an empty list is no disclosed file, not proof that no file exists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_sources: Vec<LocalSource>,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalSourceKind { CurrentFile, BundledTemplate }

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalSource {
    /// Opaque source identity for selection; not a path, capability, or write target.
    pub id: String,
    pub kind: LocalSourceKind,
    pub category: String,
    pub label: String,
    pub raw: String,
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveScope { pub session_id: String, pub epoch: Uuid }

/// A read-only receipt from the selected root's active turn, never a live edit cursor.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestObservation { pub session_id: String, pub request_inputs: RequestInputs }
impl RequestObservation {
    pub(crate) fn valid_for(&self, session: &str) -> bool {
        self.session_id == session && valid_id(session) && self.request_inputs.valid_observation()
    }
}

/// Only created after a private sample of this exact uniquely attested root.
#[derive(Default)]
pub(crate) struct SampledLive {
    pub scope: Option<LiveScope>, pub context: Option<LiveContext>, pub unchanged: bool,
    /// Bound to the policy revision the producer checked against the dispatch.
    pub observation: Option<(u64, RequestObservation)>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveEntry { pub id: String, pub label: String, pub text: String }
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerDocument {
    pub revision: u64,
    /// Last revision that changed runtime policy; display-only edits do not invalidate a provider request.
    pub policy_revision: u64,
    pub notes: Vec<Note>,
    pub exclusions: Vec<Exclusion>,
    pub authored: authored::Authored,
    /// Operator-only display overrides. Keys are stable category IDs, not provider names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "deserialize_category_names")]
    pub category_names: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presets: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub preset_directory: Option<PathBuf>,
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
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub request_observation: Option<RequestObservation>,
}

pub(crate) fn readonly_stamp(bound: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("read:{:x}", Sha256::new().chain_update(b"trackr.storage-view/1\0").chain_update(bound).finalize())
}

/// The storage-slice client denies unknown live fields and requires complete genuine
/// witnesses for nonempty independent rows. Don't invent a loaded row or a guard.
pub(super) fn storage_read_view(mut document: OwnerDocument) -> impl Serialize {
    #[derive(Serialize)]
    struct View {
        #[serde(flatten)] document: OwnerDocument,
        #[serde(skip_serializing_if="Option::is_none")] live: Option<LiveFields>,
    }
    let live = document.live.take().map(|l| {
        let guards = l.storage_read_guards.unwrap_or(l.edit_guards);
        // Opaque nonhex cursor: not the bound CAS stamp. A same-epoch follow
        // won't match the write cursor and receives a fresh complete read.
        let stamp = readonly_stamp(&l.stamp);
        LiveFields { session_id:l.session_id, stamp, snapshot:l.snapshot,
            entries:if guards.is_empty() { Vec::new() } else { l.entries }, edit_guards:guards, leaf_bindings:None, request_inputs:None }
    });
    View { document, live }
}

// Distinct allowlists. The private operator reads the tree; the attested root
// receives only contributing entry bodies as ordinary notes. Neither gets a
// capability for changing an OMP target merely because text matches.
#[derive(Serialize)]
pub(crate) struct Policy<'a> { revision: u64, notes: EffectiveNotes<'a>, exclusions: &'a [Exclusion] }
struct EffectiveNotes<'a>(&'a OwnerDocument);
impl Serialize for EffectiveNotes<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        #[derive(Serialize)]
        struct BorrowedNote<'a> { id: Uuid, text: &'a str }
        let mut seq = serializer.serialize_seq(None)?;
        for (id, text) in self.0.effective_notes() { seq.serialize_element(&BorrowedNote { id, text })?; }
        seq.end()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredDocument {
    revision: u64, notes: Vec<Note>, exclusions: Vec<Exclusion>,
    // The original persisted row had just revision, notes and exclusions.
    // This is the only representation that accepts a missing authored tree.
    #[serde(default, deserialize_with = "present")] authored: Option<authored::Authored>,
    #[serde(default, deserialize_with = "present")] policy_revision: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_category_names")] category_names: BTreeMap<String, String>,
}
#[derive(Serialize)]
struct StoredFields<'a> {
    revision: u64, policy_revision: u64, notes: &'a [Note], exclusions: &'a [Exclusion], authored: &'a authored::Authored,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")] category_names: &'a BTreeMap<String, String>,
}
impl OwnerDocument {
    fn effective_notes(&self) -> impl Iterator<Item = (Uuid, &str)> {
        self.notes.iter().map(|n| (n.id, n.text.as_str())).chain(self.authored.future_notes())
    }
    fn same_policy(&self, other: &Self) -> bool {
        self.exclusions == other.exclusions && self.effective_notes().eq(other.effective_notes())
    }
    pub(crate) fn policy(&self) -> Policy<'_> {
        Policy { revision: self.policy_revision, notes: EffectiveNotes(self), exclusions: &self.exclusions }
    }
    fn stored(&self) -> StoredFields<'_> {
        StoredFields { revision: self.revision, policy_revision: self.policy_revision,
            notes: &self.notes, exclusions: &self.exclusions, authored: &self.authored, category_names: &self.category_names }
    }
    fn counts_fit(&self) -> bool {
        self.notes.len() + self.authored.future_notes().count() <= MAX_NOTES
    }
    fn policy_fits(&self) -> bool {
        self.counts_fit() && serde_json::to_vec(&self.stored()).is_ok_and(|b| b.len() <= MAX_DOCUMENT)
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
fn valid_builtin_category_name(category: &str, name: &str) -> bool {
    (LOADED_CATEGORY_IDS.contains(&category) || matches!(category, "reserve" | "free")) && authored::valid_name(name)
}
fn deserialize_category_names<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, String>, D::Error> {
    let names = BTreeMap::<String, String>::deserialize(d)?;
    if !names.iter().all(|(category, name)| valid_builtin_category_name(category, name)) {
        return Err(serde::de::Error::custom("Invalid built-in category or name"));
    }
    Ok(names)
}
fn valid_edit(session: &str, stamp: &str, id: Option<&str>, text: Option<&str>) -> bool {
    valid_id(session) && valid_id(stamp) && (id.is_some() || text.is_some()) && id.is_none_or(valid_id)
        && text.is_none_or(|s| valid_body(s, MAX_LIVE_BYTES))
}

impl LiveContext {
    pub fn from_projection(session_id: String, stamp: String, snapshot: LoadedSnapshot, entries: Vec<LiveEntry>,
        edit_guards: Vec<EditGuard>, leaf_bindings: Vec<LeafBinding>) -> Self {
        Self { session_id, stamp, snapshot, entries, edit_guards, leaf_bindings, request_inputs: None, storage_read_guards: None }
    }
    pub(crate) fn bound_protocol(&self) -> bool { self.storage_read_guards.is_none() }
    pub(crate) fn valid(&self) -> bool {
        if !valid_id(&self.session_id) || !valid_id(&self.stamp) || self.entries.len() > 2 { return false; }
        if self.request_inputs.as_ref().is_some_and(|r| !self.bound_protocol() || !r.valid()) { return false; }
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
        if !self.edit_guards.is_empty() && self.storage_read_guards.is_some() { return false; }
        let witnesses = self.storage_read_guards.as_ref().unwrap_or(&self.edit_guards);
        if witnesses.len() > 3 { return false; }
        let digest = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        let mut covered = 0;
        for guard in witnesses {
            let bit = match guard.id.as_str() { "message_tip" => 1, "context_notes" => 2, "add" => 4, _ => return false };
            if covered & bit != 0 || !digest(&guard.category_stamp) || !digest(&guard.fence) { return false; }
            covered |= bit;
        }
        if covered != 0 && covered != (targets | 4) { return false; }
        if self.leaf_bindings.len() > self.entries.len() || !self.leaf_bindings.is_empty() && self.edit_guards.is_empty() { return false; }
        for (i, binding) in self.leaf_bindings.iter().enumerate() {
            if self.leaf_bindings[..i].iter().any(|b| b.target_id == binding.target_id || b.entry_index == binding.entry_index) { return false; }
            let Some(row) = self.snapshot.entries.get(binding.entry_index) else { return false; };
            let Some(target) = self.entries.iter().find(|e| e.id == binding.target_id) else { return false; };
            // Origin is attested by the producer, not discovered by this equality check.
            // The cursor addresses exact disclosed bytes, not their rendered approximation.
            if !matches!((target.id.as_str(), row.category.as_str()), ("message_tip", "user" | "assistant") | ("context_notes", "system_context"))
                || row.tool.is_some() || row.raw.as_deref() != Some(target.text.as_str()) { return false; }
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
        let number = |v: Option<u64>| v.is_none_or(|v| v < 1u64 << 53);
        if let Some(w) = &self.window {
            if ![w.capacity,w.used,w.threshold,w.headroom,w.reserve,w.free].into_iter().all(number) { return false; }
            if w.headroom != w.threshold.zip(w.used).map(|(threshold,used)| threshold.saturating_sub(used)) { return false; }
        }
        let bit = |id: &str| LOADED_CATEGORY_IDS.iter().position(|&known| known == id).map(|i| 1u16 << i);
        if self.categories.len() > LOADED_CATEGORY_IDS.len() || self.entries.len().saturating_add(self.local_sources.len()) > 4096 { return false; }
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
        // Files are not entries in the model's context and contribute no token estimates.
        // A private response must never reinterpret a journal or reasoning row as a file.
        let bidi_control = |c| matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        if self.local_sources.len() > 128 { return false; }
        let mut files = std::collections::HashSet::with_capacity(self.local_sources.len());
        for file in &self.local_sources {
            bytes += file.raw.len();
            if bytes > 4 * 1024 * 1024
                || file.raw.len() > 128 * 1024 || file.label.len() > 128
                || !match file.kind {
                    LocalSourceKind::BundledTemplate => matches!(file.category.as_str(), "system" | "builtin"),
                    LocalSourceKind::CurrentFile => matches!(file.category.as_str(), "system" | "instructions" | "skills"),
                }
                || file.id.len() != 64 || !file.id.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                || !files.insert(file.id.as_str()) || !valid_id(&file.label) || file.label.chars().any(bidi_control)
                || file.raw.chars().any(|c| bidi_control(c) || c.is_control() && !matches!(c, '\r'|'\n'|'\t')) { return false; }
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
            ValueRef::Text(bytes) if bytes.len() <= MAX_DOCUMENT => serde_json::from_slice::<StoredDocument>(bytes).ok(),
            _ => None,
        })).optional()?;
    match row {
        None => Ok(OwnerDocument::default()),
        Some(Some(row)) => {
            let (authored, policy_revision) = match (row.authored, row.policy_revision) {
                (None, None) => (authored::Authored::default(), row.revision),
                (Some(tree), Some(rev)) if rev <= row.revision && tree.valid() => (tree, rev),
                _ => return Err(Error::Unavailable),
            };
            let doc = OwnerDocument { revision: row.revision, policy_revision, notes: row.notes, exclusions: row.exclusions,
                authored, category_names: row.category_names, ..OwnerDocument::default() };
            if !doc.counts_fit() { return Err(Error::Unavailable); }
            Ok(doc)
        }
        _ => Err(Error::Unavailable),
    }
}

fn change(doc: &mut OwnerDocument, action: Operation, proof: Option<&OwnerProof>) -> Result<(), Error> {
    let mut policy_changed = true;
    match action {
        Operation::Read => return Err(Error::Invalid),
        Operation::Author { change } => policy_changed = doc.authored.apply(change)?,
        Operation::RenameBuiltinCategory { category, name } if valid_builtin_category_name(&category, &name) => {
            policy_changed = false;
            doc.category_names.insert(category, name);
        }
        Operation::Add { text } if valid_text(&text) && doc.notes.len() < MAX_NOTES => {
            doc.notes.push(Note { id: Uuid::new_v4(), text });
        }
        Operation::Replace { id, text } if valid_text(&text) => {
            let note = doc.notes.iter_mut().find(|n| n.id == id).ok_or(Error::Invalid)?;
            policy_changed = note.text != text;
            note.text = text;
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
    if policy_changed { doc.policy_revision = doc.revision; }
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
    write_stored(tx, s, &encode_stored(doc)?)
}

fn encode_stored(doc: &OwnerDocument) -> Result<String, Error> {
    if !doc.counts_fit() { return Err(Error::Invalid); }
    let encoded = serde_json::to_string(&doc.stored()).map_err(|_| Error::Unavailable)?;
    if encoded.len() > MAX_DOCUMENT { return Err(Error::Invalid); }
    Ok(encoded)
}

fn write_stored(tx: &Connection, s: &Scope<'_>, encoded: &str) -> Result<(), Error> {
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
enum PresetFormat {
    #[serde(rename = "trackr.context-preset/1")]
    Legacy,
    #[serde(rename = "trackr.context-preset/2")]
    Authored,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortableContext {
    format: PresetFormat,
    native: serde_json::Value,
    notes: Vec<String>,
    #[serde(default, deserialize_with = "present_authored", skip_serializing_if = "Option::is_none")]
    authored: Option<authored::Authored>,
}

fn present_authored<'de, D: Deserializer<'de>>(d: D) -> Result<Option<authored::Authored>, D::Error> {
    // Omission is meaningful in v1; explicit null is not a hierarchy in either format.
    authored::Authored::deserialize(d).map(Some)
}

impl PortableContext {
    fn captured(mut native: serde_json::Value, source: OwnerDocument, expected: u64) -> Result<Self, Error> {
        let capture = native.as_object_mut().and_then(|o| o.remove("ownerPolicy")).ok_or(Error::Invalid)?;
        let captured: CapturedPolicy = serde_json::from_value(capture).map_err(|_| Error::Invalid)?;
        if captured.revision != source.policy_revision || source.revision != expected
            || !source.effective_notes().map(|(_, text)| text).eq(captured.notes.iter().map(String::as_str)) {
            return Err(Error::Conflict);
        }
        // Never infer ownership from the echoed text: duplicate independent/entry texts are legal.
        Ok(Self { format: PresetFormat::Authored, native, notes: source.notes.into_iter().map(|n| n.text).collect(),
            authored: Some(source.authored) })
    }

    fn into_target(self, expected: u64) -> Result<(serde_json::Value, OwnerDocument), Error> {
        if !self.native.is_object() || self.notes.len() > MAX_NOTES || self.notes.iter().any(|n| !valid_text(n)) {
            return Err(Error::Invalid);
        }
        let authored = match (self.format, self.authored) {
            // Full replacement: an old preset represents an empty authored tree, never "keep destination".
            (PresetFormat::Legacy, None) => authored::Authored::default(),
            (PresetFormat::Authored, Some(tree)) => tree.remap()?,
            _ => return Err(Error::Invalid),
        };
        let revision = expected.checked_add(1).ok_or(Error::Invalid)?;
        let notes = self.notes.into_iter().map(|text| Note { text, id: Uuid::new_v4() }).collect();
        // Source exclusions are already materialized in native; do not inherit destination exclusions.
        // Reserve the largest policy_revision for archive-only validation. The
        // destination preflight keeps its previous revision if the policy is unchanged.
        let target = OwnerDocument { revision, policy_revision: revision, notes, authored, ..OwnerDocument::default() };
        if !target.policy_fits() { return Err(Error::Invalid); }
        Ok((self.native, target))
    }
}

fn at_preset_revision<T>(database: &Path, proof: &OwnerProof, expected: u64,
    commit: impl FnOnce(rusqlite::Transaction<'_>, &Scope<'_>, OwnerDocument) -> Result<T, Error>) -> Result<T, Error> {
    let mut db = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_millis(400))?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let scope = authorize(&tx, proof.project, &proof.owner, Some(proof))?;
    let previous = load(&tx, &scope)?;
    if previous.revision != expected { return Err(Error::Conflict); }
    if !sole_candidate(&tx, &scope, proof.runtime)? || !proof.uniquely_current() { return Err(Error::Denied); }
    commit(tx, &scope, previous)
}

fn prepare_preset_policy(previous: OwnerDocument, mut target: OwnerDocument) -> Result<String, Error> {
    if target.same_policy(&previous) { target.policy_revision = previous.policy_revision; }
    // Full replacement covers authored content and policy, not destination labels.
    target.category_names = previous.category_names;
    encode_stored(&target)
}

// The private broker serializes operator mutations. Native journaling and the
// policy DB are separate durability domains: never acknowledge an import if
// either confirmation is lost, and never replay it on an ambiguous response.
pub(super) async fn preset_operation(database: &Path, workdir: &Path, request: OwnerRequest) -> Result<OwnerDocument, Error> {
    use super::presets;
    if matches!(request.action, Operation::SaveCategoryPreset { .. } | Operation::LoadCategoryPreset { .. }) {
        return category_preset::apply(database, workdir, request).await;
    }
    let OwnerRequest { project_id, owner, expected_revision, action, expected_scope } = request;
    if expected_scope.is_some() { return Err(Error::Invalid); }
    if action.list_collection().is_some() && expected_revision.is_some() { return Err(Error::Invalid); }
    let dir = workdir.to_owned();
    let mut receipt = OwnerDocument::default();
    match action {
        Operation::ListPresets | Operation::ListCategoryPresets => {
            let collection = action.list_collection().expect("preset listing");
            let proof = if matches!(owner, OwnerKey::Native { .. }) || super::requires_private_owner() {
                Some(seats::verify_owner(database, project_id, &owner, None, OperatorProjection::Paper).await.ok_or(Error::Unavailable)?.0)
            } else { None };
            transact(database, project_id, &owner, None, Operation::Read, proof.as_ref())?;
            receipt.presets = Some(tokio::task::spawn_blocking(move || presets::list(&dir, collection)).await.map_err(|_| Error::Unavailable)??);
            receipt.preset_directory = Some(workdir.join(collection.dirname()));
        }
        Operation::SavePreset { name, session_id, stamp } => {
            if !presets::valid_name(&name) { return Err(Error::Invalid); }
            let expected = expected_revision.ok_or(Error::Invalid)?;
            let (proof, native) = seats::export_preset(database, project_id, &owner, &session_id, &stamp).await?;
            let source = transact(database, project_id, &owner, None, Operation::Read, Some(&proof))?;
            let context = PortableContext::captured(native, source, expected)?;
            let path = database.to_owned();
            let filename = format!("{name}.zip");
            tokio::task::spawn_blocking(move || {
                let staged = presets::stage(&dir, Collection::Session, &name, &context)?;
                // Keep the SQLite write reservation only across publication, not ZIP encoding.
                at_preset_revision(&path, &proof, expected, |tx, _, _| {
                    staged.publish()?;
                    tx.commit().map_err(|_| Error::Unknown)
                })
            }).await.map_err(|_| Error::Unknown)??;
            receipt.preset = Some(filename);
        }
        Operation::LoadPreset { name, session_id, stamp } => {
            if !presets::valid_name(&name) { return Err(Error::Invalid); }
            let filename = format!("{name}.zip");
            let expected = expected_revision.ok_or(Error::Invalid)?;
            let (native, target) = tokio::task::spawn_blocking(move || {
                presets::load::<PortableContext>(&dir, Collection::Session, &name)?.into_target(expected)
            }).await.map_err(|_| Error::Unavailable)??;
            let (proof, _, _, sample) = seats::verify_owner(database, project_id, &owner, None, OperatorProjection::Paper)
                .await.ok_or(Error::Unavailable)?;
            if proof.session != session_id || sample.context.ok_or(Error::Unavailable)?.stamp != stamp {
                return Err(Error::Conflict);
            }
            // Encode at the destination CAS revision before native can commit. The
            // checked stamp binds the same root; the broker serializes owner mutations.
            let encoded = at_preset_revision(database, &proof, expected, |_, _, previous| prepare_preset_policy(previous, target))?;
            let proof = seats::import_preset(database, project_id, &owner, &session_id, &stamp, &native, expected).await?;
            // Native already committed. A conflicting DB write must survive; a partial import is unknown.
            at_preset_revision(database, &proof, expected, |tx, scope, _| {
                write_stored(&tx, scope, &encoded)?;
                if !proof.current() { return Err(Error::Denied); }
                tx.commit().map_err(Error::from)
            }).map_err(|_| Error::Unknown)?;
            receipt.preset = Some(filename);
        }
        _ => return Err(Error::Invalid),
    }
    Ok(receipt)
}

pub(super) async fn operate(database: &Path, request: OwnerRequest, projection: OperatorProjection) -> Result<OwnerDocument, Error> {
    let OwnerRequest { project_id, owner, expected_revision, expected_scope, action } = request;
    let live_edit = matches!(action, Operation::SaveLive { .. } | Operation::EditRequestInput { .. });
    let following = matches!(action, Operation::ReadSince { .. });
    let reading = action.paper_read();
    if !reading && projection == OperatorProjection::RequestObservation { return Err(Error::Invalid); }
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
        let (proof, origins, applied, live) = seats::save_live(database, project_id, &owner, session_id, stamp, id.as_deref(), text.as_deref(), projection.inputs()).await?;
        (Some(proof), Some(true), origins, applied, live)
    } else if let Operation::EditRequestInput { session_id, stamp, request_edit } = &action {
        if !projection.inputs() { return Err(Error::Denied); }
        let scope = expected_scope.as_ref().filter(|s| !s.epoch.is_nil() && s.session_id == *session_id).ok_or(Error::Invalid)?;
        if !valid_id(session_id) || !valid_id(stamp) || !request_edit.valid() { return Err(Error::Invalid); }
        let (proof, origins, applied, live) = seats::edit_request_input(database, project_id, &owner, scope, stamp, request_edit).await?;
        (Some(proof), Some(true), origins, applied, live)
    } else if let Operation::ReadSince { session_id, stamp, epoch } = &action {
        if !valid_id(session_id) || !valid_id(stamp) || epoch.is_nil() { return Err(Error::Invalid); }
        let (proof, origins, applied, live) = seats::follow(database,project_id,&owner,session_id,stamp,*epoch,projection).await?;
        (Some(proof), Some(true), origins, applied, live)
    } else if expected_scope.is_some() || matches!(owner, OwnerKey::Native { .. }) || origin.is_some() || super::requires_private_owner() {
        let (proof, origins, applied, live) = seats::verify_owner(database, project_id, &owner, origin, projection).await.ok_or(Error::Unavailable)?;
        (Some(proof), Some(true), origins, applied, live)
    } else {
        // No session is required for an authored managed note. An unresponsive
        // projection is unknown, not a reason to lose the edit or invent a receipt.
        let budget = if reading { Duration::from_secs(5) } else { Duration::from_millis(1500) };
        match tokio::time::timeout(budget, seats::operator_view(database, project_id, &owner, projection)).await {
            Ok((connected, origins, applied, live, proof)) => (proof, Some(connected), origins, applied, live),
            Err(_) => (None, None, Vec::new(), None, SampledLive::default()),
        }
    };
    if let Some(expected) = &expected_scope
        && (live.scope.as_ref() != Some(expected) || !proof.as_ref().is_some_and(OwnerProof::uniquely_current)) {
        return Err(if live_edit { Error::Unknown } else { Error::Conflict });
    }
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
        let required = expected_scope.is_some() || matches!(owner, OwnerKey::Native { .. }) || origin.is_some() || super::requires_private_owner();
        transact(database, project_id, &owner, expected_revision, action, proof.as_ref().filter(|_| required))?
    };
    if live.scope.is_some() {
        if proof.as_ref().is_some_and(|p| p.uniquely_current() && sample_scope(database,p,true).unwrap_or(false)) {
            doc.live = live.context;
            doc.live_scope = live.scope;
            doc.live_unchanged = live.unchanged;
            doc.request_observation = live.observation.and_then(|(policy_revision, observation)|
                (policy_revision == doc.policy_revision).then_some(observation));
        } else if following { return Err(Error::Denied); }
        else if live_edit { return Err(Error::Unknown); }
    }
    doc.origins = origins;
    doc.connected = connected;
    doc.applied_revision = applied_revision.filter(|r| *r <= doc.policy_revision);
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

    #[test]
    fn old_policy_rows_keep_exact_notes_and_only_effective_edits_reach_the_root() {
        use authored::{Change, Effect};
        use serde_json::json;
        let f = Fixture::new();
        let db = Connection::open(&f.path).unwrap();
        let s = authorize(&db, DEFAULT_PROJECT_ID, &f.a, None).unwrap();
        let note = Uuid::new_v4();
        let old = json!({"revision":7,"notes":[{"id":note,"text":" legacy\t\r\n"}],"exclusions":[]});
        db.execute("INSERT INTO owner_context_documents VALUES(?1,?2,'','','','','',?3)",
            params![s.project,s.agent,serde_json::to_string(&old).unwrap()]).unwrap();
        let apply = |rev, change| f.apply(&f.a, rev, Operation::Author { change }).unwrap();
        let policy = |doc: &OwnerDocument| serde_json::to_value(doc.policy()).unwrap();
        assert_eq!(policy(&f.read(&f.a)), old);
        let doc = apply(7, Change::CreateEntry { parent_id: None, name:"private title".into(),
            text:"private reference".into(), effect:Effect::Reference });
        assert_eq!((doc.revision, doc.policy_revision), (8, 7));
        assert_eq!(policy(&doc), old);
        let id = doc.authored.entries[0].id;
        let body = " exact\r\n\t世界  ";
        let active = apply(8, Change::EditEntry { id, text:body.into(), effect:Effect::NextRequest });
        let wire = json!({"revision":9,"notes":[{"id":note,"text":" legacy\t\r\n"},{"id":id,"text":body}],"exclusions":[]});
        assert_eq!(policy(&active), wire);
        assert_eq!(policy(&apply(9, Change::Rename { id, name:"renamed".into() })), wire);
        assert_eq!(policy(&f.read(&f.a)), wire);
        assert_eq!(f.read(&f.a).notes.len(), 1);
        let removed = apply(10, Change::Delete { id });
        assert_eq!(removed.policy_revision, 11);
        assert_eq!(policy(&removed)["notes"], old["notes"]);
        assert_eq!(f.read(&f.b).revision, 0);
    }

    #[test]
    fn authored_subtree_removal_commits_once_and_only_removed_future_notes_advance_policy() {
        use authored::{Change, Effect};
        let f = Fixture::new();
        let apply = |rev, change| f.apply(&f.a, rev, Operation::Author { change });
        let category = |rev, parent_id| apply(rev, Change::CreateCategory { parent_id, name: "same".into() })
            .unwrap().authored.categories.last().unwrap().id;
        let active = category(0, None);
        let nested = category(1, Some(active));
        let reference = category(2, None);
        let entry = |parent, effect| Change::CreateEntry {
            parent_id: Some(parent), name: "same".into(), text: "same".into(), effect,
        };
        apply(3, entry(nested, Effect::NextRequest)).unwrap();
        let prior = apply(4, entry(reference, Effect::Reference)).unwrap();
        assert!(matches!(apply(4, Change::DeleteSubtree { id: active }), Err(Error::Conflict)));
        assert!(matches!(apply(5, Change::Delete { id: active }), Err(Error::Invalid)));
        assert!(matches!(apply(5, Change::DeleteSubtree { id: prior.authored.entries[0].id }), Err(Error::Invalid)));
        assert!(serde_json::to_vec(&f.read(&f.a).stored()).unwrap() == serde_json::to_vec(&prior.stored()).unwrap());

        apply(5, Change::DeleteSubtree { id: reference }).unwrap();
        let kept = f.read(&f.a);
        assert_eq!((kept.revision, kept.policy_revision), (6, 4));
        assert!(kept.authored.entries == prior.authored.entries[..1]);
        assert!(kept.authored.categories == prior.authored.categories[..2]);

        apply(6, Change::DeleteSubtree { id: active }).unwrap();
        let empty = f.read(&f.a);
        assert_eq!((empty.revision, empty.policy_revision), (7, 7));
        assert!(empty.authored.categories.is_empty() && empty.authored.entries.is_empty());
        assert!(serde_json::to_value(empty.policy()).unwrap()["notes"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn builtin_category_names_are_owner_scoped_and_do_not_advance_policy() {
        use serde_json::{Value, json};
        let f = Fixture::new();
        let prior = f.apply(&f.a, 0, Operation::Add { text: " unchanged\r\npolicy ".into() }).unwrap();
        assert!(serde_json::to_value(prior.stored()).unwrap().get("category_names").is_none());
        let wire = json!({"project_id":DEFAULT_PROJECT_ID,"owner":f.a,"expected_revision":1,
            "op":"rename_builtin_category","category":"system","name":" Shared notes — 私用 "});
        let parse = |v| serde_json::from_value::<OwnerRequest>(v);
        for category in LOADED_CATEGORY_IDS.into_iter().chain(["reserve", "free"]) {
            let mut request = wire.clone();
            request["category"] = json!(category);
            assert!(parse(request).is_ok());
        }
        for (field, invalid) in [
            ("category", json!("System")), ("category", Value::Null), ("name", json!(" \t")),
            ("name", json!("two\u{2028}lines")), ("name", json!("bad\u{001b}")),
            ("name", json!("界".repeat(43))), ("expected_revision", Value::Null),
            ("expected_scope", json!({"session_id":"retired","epoch":Uuid::nil()})),
        ] {
            let mut request = wire.clone();
            request[field] = invalid;
            assert!(parse(request).is_err());
        }
        let parsed = parse(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), wire);
        assert!(matches!(f.apply(&f.a, 1, Operation::RenameBuiltinCategory {
            category: "unknown".into(), name: "valid title".into()
        }), Err(Error::Invalid)));
        let renamed = operate(&f.path, parsed, OperatorProjection::Paper).await.unwrap();
        assert_eq!((renamed.revision, renamed.policy_revision), (2, 1));
        let mut pinned = wire.clone();
        pinned["expected_revision"] = json!(2);
        pinned["name"] = json!("not the destination");
        pinned["expected_scope"] = json!({"session_id":"retired","epoch":Uuid::new_v4()});
        assert!(matches!(operate(&f.path, parse(pinned).unwrap(), OperatorProjection::Paper).await, Err(Error::Unavailable)));
        assert!(matches!(operate(&f.path, parse(wire.clone()).unwrap(), OperatorProjection::Paper).await, Err(Error::Conflict)));
        let reopened = f.read(&f.a);
        assert_eq!(serde_json::to_value(reopened.stored()).unwrap()["category_names"], json!({"system":wire["name"]}));
        assert_eq!(serde_json::to_vec(&reopened.policy()).unwrap(), serde_json::to_vec(&prior.policy()).unwrap());
        assert!(f.read(&f.b).category_names.is_empty());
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
        for op in ["save_preset", "load_preset"] {
            let mut named = req.clone();
            named.as_object_mut().unwrap().extend(json!({"op":op,"name":"Archive","session_id":"root","stamp":"now"}).as_object().unwrap().clone());
            assert!(parse(named.clone()).is_err());
            named["expected_revision"] = json!(12);
            assert_eq!(parse(named).unwrap().expected_revision, Some(12));
        }
        for fields in [json!({"op":"read","name":"archive"}), json!({"op":"list_presets","name":null}),
            json!({"op":"load_preset","name":"../escape","session_id":"here","stamp":"now","expected_revision":0}),
            json!({"op":"save_preset","name":"Lean","session_id":"here","stamp":"now","expected_revision":null}),
            json!({"op":"load_preset","name":"Lean","session_id":"here"})] {
            let mut bad: Value = req.clone();
            bad.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
            assert!(parse(bad).is_err());
        }
    }

    #[tokio::test]
    async fn category_wire_requires_precise_scope_and_destination_and_refuses_an_offline_owner() {
        use serde_json::{Value,json};
        let f = Fixture::new();
        let key = Uuid::new_v4();
        let request = json!({"project_id":DEFAULT_PROJECT_ID,"owner":f.a,"name":"Group","session_id":"first",
            "stamp":"observed","expected_revision":0,"expected_scope":{"session_id":"first","epoch":key}});
        let parse = |v| serde_json::from_value::<OwnerRequest>(v);
        for (op,field,value) in [("save_category_preset","category_id",json!(key)),
            ("load_category_preset","destination",json!({"kind":"root"})),
            ("load_category_preset","destination",json!({"kind":"category","id":key}))] {
            let mut full = request.clone();
            full["op"] = json!(op);
            full[field] = value;
            let parsed = parse(full.clone()).unwrap();
            assert_eq!(serde_json::to_value(&parsed).unwrap(),full);
            assert!(matches!(preset_operation(&f.path,f.root.path(),parsed).await, Err(Error::Denied)));
            assert!(!f.root.path().join("CategoryPresets").exists());
            for omitted in ["session_id","stamp","expected_scope","expected_revision","name",field] {
                let mut bad = full.clone(); bad.as_object_mut().unwrap().remove(omitted);
                assert!(parse(bad).is_err());
            }
            for (extra,value) in [("expected_scope",json!({"session_id":"other","epoch":key})),
                ("expected_scope",json!({"session_id":"first","epoch":Uuid::nil()})), ("stamp",Value::Null),
                ("name",json!("../Group")), ("file",json!("/tmp/other")), ("op",json!("save_preset")),
                ("op",json!("list_category_presets"))] {
                let mut bad = full.clone(); bad[extra] = value;
                assert!(parse(bad).is_err());
            }
            let mut bad = full.clone();
            if field == "destination" {
                for dest in [Value::Null,json!({"kind":"root","id":key}),json!({"kind":"category"}),
                    json!({"kind":"category","id":Uuid::nil()}),json!({"kind":"root","path":"alias"})] {
                    bad[field] = dest;
                    assert!(parse(bad.clone()).is_err());
                }
                bad = full; bad["category_id"] = json!(key);
            } else {
                bad[field] = json!(Uuid::nil());
                assert!(parse(bad.clone()).is_err());
                bad = full; bad["destination"] = json!({"kind":"root"});
            }
            assert!(parse(bad).is_err());
        }
        let foreign = parse(json!({"op":"list_category_presets","project_id":Uuid::new_v4(),"owner":f.a})).unwrap();
        assert!(matches!(preset_operation(&f.path,f.root.path(),foreign).await,Err(Error::Denied)));
    }

    fn preset_source() -> OwnerDocument {
        use serde_json::json;
        let root = Uuid::new_v4();
        let child = Uuid::new_v4();
        OwnerDocument {
            revision: 6,
            policy_revision: 4,
            notes: vec![Note { id: Uuid::new_v4(), text: "duplicate".into() }],
            authored: serde_json::from_value(json!({"version":1, "categories":[
                {"id":root,"name":"Group","parent_id":null}, {"id":child,"name":"Nested","parent_id":root}
            ], "entries":[
                {"id":Uuid::new_v4(),"parent_id":child,"name":"Same","text":"duplicate","effect":"next_request"},
                {"id":Uuid::new_v4(),"parent_id":null,"name":"Reference","text":"private\nreference","effect":"reference"},
                {"id":Uuid::new_v4(),"parent_id":root,"name":"Last","text":"final","effect":"next_request"}
            ]})).unwrap(),
            exclusions: vec![Exclusion { session_id: "s".into(), origin_id: "o".into() }],
            ..OwnerDocument::default()
        }
    }

    #[test]
    fn preset_capture_requires_matching_revision_and_every_effective_note_in_order() {
        use serde_json::json;
        let source = preset_source();
        for (revision, expected, notes) in [
            (6, 6, json!(["duplicate", "duplicate", "final"])),
            (4, 5, json!(["duplicate", "duplicate", "final"])),
            (4, 6, json!(["duplicate", "final"])),
            (4, 6, json!(["duplicate", "final", "duplicate"])),
            (4, 6, json!(["duplicate", "duplicate", "private\nreference", "final"])),
        ] {
            assert!(matches!(PortableContext::captured(json!({"ownerPolicy":{"revision":revision,"notes":notes}}),
                source.clone(), expected), Err(Error::Conflict)));
        }
    }

    #[test]
    fn full_preset_roundtrip_separates_duplicate_text_remaps_tree_and_reads_back_exact_policy() {
        use super::super::presets;
        use serde_json::{Value, json};
        let f = Fixture::new();
        let store = |owner, doc: OwnerDocument| {
            let mut db = Connection::open(&f.path).unwrap();
            let tx = db.transaction().unwrap();
            let scope = authorize(&tx, DEFAULT_PROJECT_ID, owner, None).unwrap();
            let previous = load(&tx, &scope).unwrap();
            let encoded = prepare_preset_policy(previous, doc).unwrap();
            write_stored(&tx, &scope, &encoded).unwrap();
            tx.commit().unwrap();
        };
        let source = preset_source();
        store(&f.a, source.clone());
        let source = f.apply(&f.a, 6, Operation::RenameBuiltinCategory { category: "system".into(), name: "Source UI label".into() }).unwrap();
        let mut native = json!({"version":"trackr.context-preset/1","history":[],"notebook":"native notebook"});
        let original = native.clone();
        native["ownerPolicy"] = json!({"revision":4,"notes":["duplicate","duplicate","final"]});
        let context = PortableContext::captured(native, f.read(&f.a), 7).unwrap();
        let root = f.root.path();
        presets::stage(root, Collection::Session, "Mixed", &context).unwrap().publish().unwrap();
        let bytes: Value = presets::load(root, Collection::Session, "Mixed").unwrap();
        assert_eq!(bytes, json!({"format":"trackr.context-preset/2","native":original,
            "notes":["duplicate"],"authored":source.authored}));
        f.apply(&f.b, 0, Operation::Add { text: "old destination".into() }).unwrap();
        let destination = f.apply(&f.b, 1, Operation::RenameBuiltinCategory { category: "system".into(), name: "Destination UI label".into() }).unwrap();
        let (native, mut target) = presets::load::<PortableContext>(root, Collection::Session, "Mixed").unwrap().into_target(2).unwrap();
        assert!(target.category_names.is_empty());
        assert_eq!(native, original);
        store(&f.b, target.clone());
        target.category_names = destination.category_names;
        let readback = f.read(&f.b);
        assert_eq!(serde_json::to_value(readback.stored()).unwrap(), serde_json::to_value(target.stored()).unwrap());
        assert_eq!(readback.revision, 3);
        assert_ne!(readback.notes[0].id, source.notes[0].id);
        assert_eq!(readback.authored.categories[1].parent_id, Some(readback.authored.categories[0].id));
        assert_eq!(readback.authored.entries[0].parent_id, Some(readback.authored.categories[1].id));
        assert_ne!(readback.authored.entries[0].id, source.authored.entries[0].id);
        assert_eq!(readback.authored.entries[1].text, "private\nreference");
        assert_eq!(readback.authored.future_notes().map(|(_, s)| s).collect::<Vec<_>>(), ["duplicate","final"]);
        assert!(readback.exclusions.is_empty());

        let legacy = json!({"format":"trackr.context-preset/1","native":original,"notes":["v1 note"]});
        presets::stage(root, Collection::Session, "Legacy", &legacy).unwrap().publish().unwrap();
        let (_, target) = presets::load::<PortableContext>(root, Collection::Session, "Legacy").unwrap().into_target(3).unwrap();
        store(&f.b, target);
        let v1 = f.read(&f.b);
        assert!(v1.authored.categories.is_empty() && v1.authored.entries.is_empty());
        assert_eq!(v1.revision, 4);
        assert_eq!(v1.notes.len(), 1);
        assert_eq!(v1.notes[0].text, "v1 note");
        assert_eq!(v1.category_names, readback.category_names);
        assert_eq!(serde_json::to_value(f.read(&f.a).stored()).unwrap(), serde_json::to_value(source.stored()).unwrap());
    }

    #[test]
    fn reference_only_preset_replaces_tree_without_changing_effective_policy_revision() {
        let f = Fixture::new();
        let mut tree = preset_source().authored;
        tree.entries.retain(|e| e.effect == authored::Effect::Reference);
        let context = PortableContext { format: PresetFormat::Authored, native: serde_json::json!({}),
            notes: Vec::new(), authored: Some(tree) };
        let (_, target) = context.into_target(0).unwrap();
        let mut db = Connection::open(&f.path).unwrap();
        let tx = db.transaction().unwrap();
        let scope = authorize(&tx, DEFAULT_PROJECT_ID, &f.b, None).unwrap();
        let previous = load(&tx, &scope).unwrap();
        let encoded = prepare_preset_policy(previous, target).unwrap();
        write_stored(&tx, &scope, &encoded).unwrap();
        tx.commit().unwrap();
        let readback = f.read(&f.b);
        assert_eq!((readback.revision, readback.policy_revision), (1, 0));
        assert_eq!(readback.authored.entries[0].text, "private\nreference");
        assert!(readback.effective_notes().next().is_none());
    }

    #[test]
    fn preset_preflight_rejects_mixed_versions_bad_links_and_combined_budget() {
        use serde_json::{Value, json};
        let base = json!({"format":"trackr.context-preset/2","native":{},"notes":[],"authored":preset_source().authored});
        let prepare = |v: Value, revision| serde_json::from_value::<PortableContext>(v)
            .map_err(|_| Error::Invalid)?.into_target(revision);
        for (key, value) in [
            ("format", json!("trackr.context-preset/1")), ("format", json!("trackr.context-preset/3")),
            ("authored", Value::Null), ("native", json!([])), ("unexpected", json!(true)),
            ("category_names", json!({"system":"source UI label"})),
            ("notes", json!(vec!["a"; MAX_NOTES - 1])), ("notes", json!(vec!["\"".repeat(MAX_NOTE_BYTES); 6])),
        ] {
            let mut bad = base.clone();
            bad[key] = value;
            assert!(matches!(prepare(bad, 0), Err(Error::Invalid)), "accepted {key}");
        }
        let mut missing = base.clone();
        missing.as_object_mut().unwrap().remove("authored");
        assert!(matches!(prepare(missing, 0), Err(Error::Invalid)));
        let mut dangling = base.clone();
        dangling["authored"]["entries"][0]["parent_id"] = json!(Uuid::new_v4());
        assert!(matches!(prepare(dangling, 0), Err(Error::Invalid)));
        assert!(matches!(prepare(base.clone(), u64::MAX), Err(Error::Invalid)));

        let mut large_archive = base;
        let mut notes = vec!["\"".repeat(MAX_NOTE_BYTES); 5];
        notes.push("a".into());
        large_archive["notes"] = json!(notes);
        let (_, mut target) = prepare(large_archive, 1).unwrap();
        let remaining = MAX_DOCUMENT - encode_stored(&target).unwrap().len();
        let text = "\"".repeat((remaining + 1) / 2);
        assert!(valid_text(&text));
        target.notes.last_mut().unwrap().text = text;
        let mut destination = OwnerDocument { revision: 1, ..OwnerDocument::default() };
        assert!(prepare_preset_policy(destination.clone(), target.clone()).is_ok());
        destination.category_names.insert("system".into(), "destination label".into());
        assert!(matches!(prepare_preset_policy(destination, target), Err(Error::Invalid)));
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

    #[test]
    fn request_edits_require_one_scope_and_type_correct_bounded_payload() {
        use serde_json::json;
        let mut base = json!({"op":"edit_request_input","project_id":DEFAULT_PROJECT_ID,
            "owner":{"kind":"managed","agent_id":Uuid::new_v4()}, "session_id":"pinned", "stamp":"one",
            "expected_scope":{"session_id":"pinned","epoch":Uuid::new_v4()},
            "request_edit":{"revision":"r","id":"source","action":"replace","media":{"mime":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="}}});
        assert!(serde_json::from_value::<OwnerRequest>(base.clone()).is_ok());
        for key in ["expected_scope","session_id","stamp","request_edit"] {
            let mut v=base.clone(); v.as_object_mut().unwrap().remove(key);
            assert!(serde_json::from_value::<OwnerRequest>(v).is_err(),"{key}");
        }
        for (field,value) in [("session_id",json!("another")),("op",json!("read")),("expected_revision",json!(0))] {
            let mut v=base.clone(); v[field]=value; assert!(serde_json::from_value::<OwnerRequest>(v).is_err());
        }
        for (field,value) in [("action",json!("exclude")),("action",json!("restore")),("text",json!("also text")),("media",json!(null)),
            ("media",json!({"mime":"image/png","data":"R0lGODlh"})), ("media",json!({"mime":"image/gif","data":"R0lGODlhAB=="})),
            ("media",json!({"path":"/untrusted.gif"}))] {
            let mut v=base.clone(); v["request_edit"][field]=value; assert!(serde_json::from_value::<OwnerRequest>(v).is_err());
        }
        let data=base["request_edit"]["media"]["data"].as_str().unwrap().to_owned();
        base["request_edit"]["media"]["data"]=json!(format!("{}{}",data,"A".repeat(MAX_REQUEST_MEDIA * 2)));
        assert!(serde_json::from_value::<OwnerRequest>(base).is_err());
    }

    #[tokio::test]
    async fn follow_request_is_read_only_and_never_selects_another_root() {
        use serde_json::json;
        let f = Fixture::new();
        let base = json!({"op":"read_since","project_id":DEFAULT_PROJECT_ID,"owner":f.a,"session_id":"root","stamp":"rev","epoch":Uuid::new_v4()});
        let request: OwnerRequest = serde_json::from_value(base.clone()).unwrap();
        assert!(matches!(operate(&f.path,request,OperatorProjection::Paper).await,Err(Error::Denied)));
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

    #[test]
    fn private_current_files_cannot_be_mistaken_for_conversations_or_write_targets() {
        let file = LocalSource { id: "ab".repeat(32), kind: LocalSourceKind::CurrentFile,
            category: "skills".into(), label: "Skill source".into(), raw: String::new() };
        let mut snapshot = LoadedSnapshot { local_sources: vec![file], ..Default::default() };
        assert!(snapshot.valid(), "zero bytes is a complete authorized file");
        snapshot.local_sources[0].raw = "\u{feff}line\r\n\t \n".into();
        assert!(snapshot.valid());
        snapshot.local_sources.push(snapshot.local_sources[0].clone());
        assert!(!snapshot.valid(), "duplicate source ID is an ambiguous selection");
        snapshot.local_sources.pop();
        for category in ["user", "assistant", "reasoning", "tool_results", "context_notes"] {
            snapshot.local_sources[0].category = category.into();
            assert!(!snapshot.valid(), "a private source must not add {category} bodies");
        }
        snapshot.local_sources[0].kind = LocalSourceKind::BundledTemplate;
        snapshot.local_sources[0].category = "skills".into();
        assert!(!snapshot.valid(), "a skill is not a packaged prompt template");
        snapshot.local_sources[0].category = "system".into();
        assert!(snapshot.valid());
        snapshot.local_sources[0].category = "builtin".into();
        assert!(snapshot.valid(), "literal package help is not an executable implementation");
        snapshot.local_sources[0].kind = LocalSourceKind::CurrentFile;
        assert!(!snapshot.valid(), "a builtin tool name is not an authority over files");
    }

    #[test]
    fn storage_reader_gets_prior_shape_and_read_only_cursor_without_discarding_the_notebook() {
        use serde_json::{json, to_value};
        let rows = json!([{"id":"context_notes","label":"Independent notebook","text":" exact\r\nbytes "}]);
        let guards = json!([{"id":"context_notes","category_stamp":"ab".repeat(32),"fence":"cd".repeat(32)},
            {"id":"add","category_stamp":"ef".repeat(32),"fence":"01".repeat(32)}]);
        let wire = json!({"session_id":"session","stamp":"native","snapshot":{"window":null,"categories":[],"entries":[]},
            "entries":rows,"edit_guards":guards});
        for capable in [false,true] {
            let mut sample = wire.clone();
            if capable { sample["leaf_bindings"] = json!([]); }
            let live: LiveContext = serde_json::from_value(sample).unwrap();
            assert!(live.valid());
            let paper = to_value(&live).unwrap();
            assert_eq!(paper["entries"], rows);
            assert_eq!(paper["edit_guards"], if capable { guards.clone() } else { json!([]) });
            assert_eq!(paper["leaf_bindings"], json!([]));
            assert!(paper.get("storage_read_guards").is_none());
            let document = OwnerDocument { live:Some(live), ..Default::default() };
            let storage = to_value(storage_read_view(document)).unwrap();
            let mut expected = wire.clone();
            expected["stamp"] = json!(readonly_stamp("native"));
            assert_eq!(storage["live"], expected);
            assert!(storage["live"]["stamp"].as_str().unwrap().starts_with("read:"));
        }
        // The supported old validator rejects nonempty entries without complete
        // guards. Keep these bytes in paper, but never synthesize a v1 guard for them.
        let mut inert = wire;
        inert["edit_guards"] = json!([]);
        let live: LiveContext = serde_json::from_value(inert).unwrap();
        assert!(live.valid() && live.entries[0].text == " exact\r\nbytes ");
        let storage = to_value(storage_read_view(OwnerDocument {live:Some(live), ..Default::default()})).unwrap();
        assert_eq!(storage["live"]["entries"], json!([]));
        assert_eq!(storage["live"]["edit_guards"], json!([]));
    }

    #[tokio::test]
    async fn missing_live_root_never_writes_policy_and_public_grant_cannot_request_it() {
        use serde_json::json;
        let f = Fixture::new();
        let doc = f.apply(&f.a, 0, Operation::Add { text:"policy".into() }).unwrap();
        let request = OwnerRequest { project_id:DEFAULT_PROJECT_ID, owner:f.a.clone(), expected_revision:None, expected_scope:None,
            action:Operation::SaveLive { session_id:"absent".into(), stamp:"old".into(), id:None, text:Some("private notebook".into()) } };
        assert!(matches!(operate(&f.path,request,OperatorProjection::Paper).await, Err(Error::Unavailable)));
        let pinned = OwnerRequest { project_id:DEFAULT_PROJECT_ID, owner:f.a.clone(), expected_revision:Some(doc.revision),
            expected_scope:Some(LiveScope { session_id:"retired".into(), epoch:Uuid::new_v4() }),
            action:Operation::Add { text:"must not follow the replacement".into() } };
        assert!(matches!(operate(&f.path,pinned,OperatorProjection::Paper).await, Err(Error::Unavailable)));
        let mut reopened = f.read(&f.a);
        assert_eq!(reopened.revision, doc.revision);
        assert_eq!(reopened.notes.len(), 1);
        assert!(reopened.live.is_none());
        reopened.live = Some(LiveContext { session_id:"s".into(), stamp:"private stamp".into(),
            entries:vec![LiveEntry { id:"context_notes".into(), label:"Notebook".into(), text:"private notebook".into() }],
            leaf_bindings:vec![], storage_read_guards:None, request_inputs:None,
            edit_guards:vec![EditGuard { id:"context_notes".into(), category_stamp:"ab".repeat(32), fence:"cd".repeat(32) },
                EditGuard { id:"add".into(), category_stamp:"ab".repeat(32), fence:"ef".repeat(32) }],
            snapshot: LoadedSnapshot { window: None, categories: vec![ContextCategory { id:"system_context".into(), estimate:None }],
                local_sources:vec![LocalSource { id:"12".repeat(32), kind:LocalSourceKind::CurrentFile,
                    category:"skills".into(), label:"Sample skill".into(), raw:"private local file\r\n".into() }],
                entries:vec![ContextEntry { category:"system_context".into(), label:"Notebook".into(), raw:Some("private snapshot".into()),
                    timestamp_ms:None, estimate:None, tool:None, truncated:false }] } });
        assert_eq!(serde_json::to_value(reopened.policy()).unwrap(), serde_json::to_value(doc.policy()).unwrap());
        let read = json!({"owner":f.a,"grant":"scoped-public-grant"});
        assert!(serde_json::from_value::<crate::inspection::ContextReadRequest>(read.clone()).is_ok());
        for field in [json!({"live":true}), json!({"local_sources":true}), json!({"source_path":"/tmp/example"}),
            json!({"op":"read_live"}), json!({"op":"save_live","stamp":"s","text":"other"})] {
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
            let serial = tokio::sync::Mutex::new(());
            crate::inspection::handle_operator_peer(&mut server, crate::inspection::PeerAccess::Operator(uid),
                &f.path, f.path.parent().unwrap(), url, Some(url), &serial).await?;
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
        let mut write = serde_json::json!({"v":"trackr.owner/1","api_url":url,
            "request":{"project_id":DEFAULT_PROJECT_ID,"owner":f.a,"op":"save_live","session_id":"s","stamp":"sample","text":"legacy writer"}});
        assert_eq!(exchange(&f, uid, url, &write).await.unwrap(), serde_json::json!({"v":"trackr.owner/1","error":"invalid"}));
        write["v"] = "trackr.owner.live-write/2".into();
        assert_eq!(exchange(&f, uid, url, &write).await.unwrap()["error"], "unavailable");
        for op in ["save_preset","load_preset"] {
            let legacy = serde_json::json!({"v":"trackr.owner/1","api_url":url,
                "request":{"project_id":DEFAULT_PROJECT_ID,"owner":f.a,"op":op,"name":"Guarded","session_id":"s",
                    "stamp":"read:legacy","expected_revision":1}});
            assert!(serde_json::from_value::<OwnerRequest>(legacy["request"].clone()).is_ok());
            assert_eq!(exchange(&f, uid, url, &legacy).await.unwrap()["error"], "invalid");
        }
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
