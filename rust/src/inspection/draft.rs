//! Private working copies. Source metadata is captured once; neither source
//! text nor credentials enter this store. Only explicit edits write Markdown.
use super::{
    ContextBasis, ContextOwner, ContextReport, InspectionError, Mode, REGISTRY, Registry, Target,
    database_id, digest, read_authorized, resolve_db,
};
use crate::executor::VerifiedOmpExecutor;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{path::Path, time::{Duration, Instant}};
use uuid::Uuid;

pub(crate) const BODY_LIMIT: usize = 256 * 1024;
const MAX_CATEGORIES: usize = 32;
const MAX_CHANGES: usize = 64;
pub const MAX_ENTRY_BYTES: usize = 16 * 1024;
pub const MAX_MARKDOWN_BYTES: usize = 64 * 1024;
pub const UNCATEGORIZED: &str = "uncategorized";

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub struct DraftPresentation {
    pub name: String,
    pub symbol: String,
    pub color: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub struct DraftCategory {
    pub id: String,
    /// ID of the immediate parent. Null or omitted (in older documents) means root.
    #[serde(default)]
    pub parent_id: Option<String>,
    pub presentation: DraftPresentation,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub struct DraftSource {
    pub basis: ContextBasis,
    pub session_id: String,
    pub attempt: Option<Uuid>,
    pub sampled_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub struct DraftEntry {
    pub id: Uuid,
    pub category_id: String,
    pub source_category_id: String,
    pub source_label: String,
    pub source_timestamp_ms: Option<u64>,
    /// Null until explicitly edited; empty string is an intentional empty document.
    pub markdown: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub struct ContextDraft {
    pub id: Uuid,
    pub project_id: Uuid,
    pub task_id: Uuid,
    pub owner: ContextOwner,
    pub revision: i64,
    pub source: DraftSource,
    pub categories: Vec<DraftCategory>,
    /// Immutable source order; an entry is present exactly once.
    pub entries: Vec<DraftEntry>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub struct DraftSlot {
    pub draft: Option<ContextDraft>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub enum DraftEdit {
    AddCategory { id: Uuid, presentation: DraftPresentation },
    /// Create a child of a category that already exists at this point in the batch.
    AddSubcategory { id: Uuid, parent_id: String, presentation: DraftPresentation },
    EditCategory { id: String, presentation: DraftPresentation },
    DeleteCategory { id: String },
    MoveEntry { entry_id: Uuid, category_id: String },
    SetMarkdown { entry_id: Uuid, markdown: String },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub enum DraftChange {
    Start,
    Edit { draft_id: Uuid, expected_revision: i64, edits: Vec<DraftEdit> },
}

// Do not implement Debug for bodies carrying a capability.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub(crate) struct DraftSaveRequest {
    pub owner: ContextOwner,
    #[cfg_attr(feature = "openapi", schemars(extend("writeOnly"=true,"format"="password","minLength"=64,"maxLength"=64,"pattern"="^[0-9a-f]{64}$")))]
    pub grant: String,
    pub change: DraftChange,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DraftError {
    #[error("Context draft is not authorized for this selection.")]
    Denied,
    #[error("The draft revision or its source scope changed, or no verified source is available. Reopen the exact selection.")]
    Conflict,
    #[error("{0}")]
    Invalid(&'static str),
    #[error("Context draft storage unavailable.")]
    Internal,
}

impl From<InspectionError> for DraftError {
    fn from(value: InspectionError) -> Self {
        match value {
            InspectionError::Denied | InspectionError::NotFound => Self::Denied,
            InspectionError::Internal => Self::Internal,
        }
    }
}
impl From<rusqlite::Error> for DraftError {
    fn from(_: rusqlite::Error) -> Self { Self::Internal }
}

type Result<T, E = DraftError> = std::result::Result<T, E>;

pub(crate) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS context_inspector_drafts (
            task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            operator_uid INTEGER NOT NULL,
            owner TEXT NOT NULL,
            attempt TEXT NOT NULL,
            document TEXT NOT NULL,
            PRIMARY KEY(task_id, project_id, operator_uid, owner, attempt)
        );",
    )
}

fn authenticated(registry: &Registry, key: &[u8; 32], project: Uuid, task: Uuid,
    owner: &ContextOwner) -> Result<(u32, Instant)> {
    registry.grants.get(key).filter(|grant| {
        let s = &grant.target.key.selection;
        grant.expires > Instant::now() && grant.entries && s.project == project && s.task == task && &s.owner == owner
    }).and_then(|grant| Some((grant.draft_uid?, grant.expires))).ok_or(DraftError::Denied)
}

fn session<'a>(target: &'a Target, reg: &'a Registry) -> Option<&'a str> {
    match &target.mode {
        Mode::Live { session, .. } => Some(session),
        Mode::Completed(Some(stamp)) => reg.frozen.get(&target.key)
            .filter(|f| &f.stamp == stamp && f.expires > Instant::now())
            .and_then(|f| f.report.session_id.as_deref()),
        _ => target.key.native.as_ref().map(|n| n.session.as_str()),
    }
}

fn seed(report: ContextReport, target: &Target, reg: &Registry) -> Result<ContextDraft> {
    let Some(session_id) = report.session_id.filter(|s| Some(s.as_str()) == session(target, reg)) else {
        return Err(DraftError::Conflict);
    };
    if report.basis == ContextBasis::Unavailable { return Err(DraftError::Conflict); }
    let categories = [
        (UNCATEGORIZED, "Uncategorized", "◇", "#a6adc8"),
        ("user", "User Messages", "◌", "#2992a6"),
        ("assistant", "Assistant Messages", "✧", "#7948ca"),
        ("tool_calls", "Tool Calls", "▱", "#b572a9"),
        ("tool_results", "Tool Output", "⬡", "#a53e7d"),
    ].into_iter().map(|(id, name, symbol, color)| DraftCategory {
        id: id.into(), parent_id: None, presentation: DraftPresentation { name: name.into(), symbol: symbol.into(), color: color.into() },
    }).collect();
    let entries = report.entries.into_iter().map(|entry| DraftEntry {
        id: Uuid::new_v4(), category_id: entry.category.clone(), source_category_id: entry.category,
        source_label: entry.label, source_timestamp_ms: entry.timestamp_ms, markdown: None,
    }).collect();
    Ok(ContextDraft {
        id: Uuid::new_v4(), project_id: report.project_id, task_id: report.task_id, owner: report.owner,
        revision: 1, source: DraftSource { basis: report.basis, session_id, attempt: report.attempt, sampled_at_ms: report.sampled_at_ms },
        categories, entries,
    })
}

fn validate_presentation(p: &DraftPresentation) -> Result<()> {
    let valid = |s: &str, max| !s.is_empty() && s.len() <= max && s.trim() == s && !s.chars().any(char::is_control);
    if !valid(&p.name, 128) || !valid(&p.symbol, 32) || p.symbol.chars().any(char::is_whitespace)
        || p.color.len() != 7 || !p.color.starts_with('#') || !p.color.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit) {
        return Err(DraftError::Invalid("Expected a nonempty name (up to 128 UTF-8 bytes), a non-whitespace symbol (up to 32 bytes), and #RRGGBB color."));
    }
    Ok(())
}

fn apply(document: &mut ContextDraft, edits: Vec<DraftEdit>) -> Result<()> {
    if edits.is_empty() || edits.len() > MAX_CHANGES {
        return Err(DraftError::Invalid("A draft save requires 1–64 ordered edits."));
    }
    for edit in edits {
        edit_rows(&mut document.categories, &mut document.entries, edit)?;
    }
    if document.entries.iter().filter_map(|e| e.markdown.as_ref()).map(String::len).sum::<usize>() > MAX_MARKDOWN_BYTES {
        return Err(DraftError::Invalid("Draft Markdown exceeds 64 KiB across all entries."));
    }
    Ok(())
}

/// Apply one working-copy edit without persistence or access to a provider/session.
pub fn edit_draft_rows(categories: &mut Vec<DraftCategory>, entries: &mut [DraftEntry], edit: DraftEdit) -> std::result::Result<(), String> {
    edit_rows(categories, entries, edit).map_err(|err| err.to_string())
}

fn add_category(categories: &mut Vec<DraftCategory>, id: Uuid, parent_id: Option<String>, presentation: DraftPresentation) -> Result<()> {
    validate_presentation(&presentation)?;
    let text = id.to_string();
    if id.is_nil() || categories.len() >= MAX_CATEGORIES || categories.iter().any(|c| c.id == text) {
        return Err(DraftError::Invalid("Expected a new non-nil category UUID and at most 32 categories."));
    }
    categories.push(DraftCategory { id: text, parent_id, presentation });
    Ok(())
}

fn edit_rows(categories: &mut Vec<DraftCategory>, entries: &mut [DraftEntry], edit: DraftEdit) -> Result<()> {
        let find_category = |id: &str| categories.iter().position(|c| c.id == id)
            .ok_or(DraftError::Invalid("Unknown draft category."));
        match edit {
            DraftEdit::AddCategory { id, presentation } => add_category(categories, id, None, presentation)?,
            DraftEdit::AddSubcategory { id, parent_id, presentation } => {
                find_category(&parent_id)?;
                add_category(categories, id, Some(parent_id), presentation)?;
            }
            DraftEdit::EditCategory { id, presentation } => {
                validate_presentation(&presentation)?;
                let index = find_category(&id)?;
                categories[index].presentation = presentation;
            }
            DraftEdit::DeleteCategory { id } => {
                if id == UNCATEGORIZED { return Err(DraftError::Invalid("Uncategorized cannot be deleted.")); }
                let index = find_category(&id)?;
                let parent = categories.remove(index).parent_id;
                for child in categories.iter_mut().filter(|c| c.parent_id.as_deref() == Some(id.as_str())) {
                    child.parent_id.clone_from(&parent);
                }
                for entry in entries {
                    if entry.category_id == id { entry.category_id = UNCATEGORIZED.into(); }
                }
            }
            DraftEdit::MoveEntry { entry_id, category_id } => {
                find_category(&category_id)?;
                entries.iter_mut().find(|entry| entry.id == entry_id)
                    .ok_or(DraftError::Invalid("Unknown draft entry."))?.category_id = category_id;
            }
            DraftEdit::SetMarkdown { entry_id, markdown } => {
                if markdown.len() > MAX_ENTRY_BYTES || markdown.chars().any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r')) {
                    return Err(DraftError::Invalid("Draft Markdown must be at most 16 KiB with no control characters except tab, CR and LF."));
                }
                let entry = entries.iter().position(|e| e.id == entry_id).ok_or(DraftError::Invalid("Unknown draft entry."))?;
                entries[entry].markdown = Some(markdown);
            }
        }
    Ok(())
}

async fn attest_draft(path: &Path, project: Uuid, task: Uuid, owner: &ContextOwner, key: &[u8; 32]) -> Result<()> {
    if !super::requires_private_owner() { return Ok(()); }
    let target = {
        let reg = REGISTRY.lock().map_err(|_| DraftError::Internal)?;
        authenticated(&reg, key, project, task, owner)?;
        reg.grants[key].target.clone()
    };
    if super::resolve(path, project, task, owner)? != target { return Err(DraftError::Denied); }
    let Mode::Live { dispatch, .. } = target.mode else { return Err(DraftError::Denied) };
    super::runtime::attest_grant(&target.key.selection, dispatch).await.ok_or(DraftError::Denied)
}

pub(crate) async fn open(path: &Path, project: Uuid, task: Uuid, owner: &ContextOwner, grant: &str) -> Result<DraftSlot> {
    let key = digest(grant)?;
    attest_draft(path, project, task, owner, &key).await?;
    transact(path, project, task, owner, key, None)
}

pub(crate) async fn save(path: &Path, executor: &VerifiedOmpExecutor, project: Uuid, task: Uuid,
    request: DraftSaveRequest) -> Result<ContextDraft> {
    let DraftSaveRequest { owner, grant, change } = request;
    let key = digest(&grant)?;
    // Do not sample an owner on behalf of a non-draft reader; recheck after any await.
    let mutation = match change {
        DraftChange::Start => {
            if transact(path, project, task, &owner, key, None)?.draft.is_some() {
                return Err(DraftError::Conflict);
            }
            Mutation::Start(read_authorized(path, executor, project, task, &owner, key).await?)
        }
        DraftChange::Edit { draft_id, expected_revision, edits } => {
            attest_draft(path, project, task, &owner, &key).await?;
            Mutation::Edit { draft_id, expected_revision, edits }
        }
    };
    transact(path, project, task, &owner, key, Some(mutation))?.draft.ok_or(DraftError::Internal)
}

enum Mutation {
    Start(ContextReport),
    Edit { draft_id: Uuid, expected_revision: i64, edits: Vec<DraftEdit> },
}

fn transact(path: &Path, project: Uuid, task: Uuid, owner: &ContextOwner, key: [u8; 32],
    mutation: Option<Mutation>) -> Result<DraftSlot> {
    let (uid, expires) = authenticated(&*REGISTRY.lock().map_err(|_| DraftError::Internal)?, &key, project, task, owner)?;
    let mut db = Connection::open_with_flags(path, if mutation.is_some() { OpenFlags::SQLITE_OPEN_READ_WRITE } else { OpenFlags::SQLITE_OPEN_READ_ONLY })?;
    db.busy_timeout(expires.saturating_duration_since(Instant::now()).min(Duration::from_secs(2)))?;
    let tx = db.transaction_with_behavior(if mutation.is_some() { TransactionBehavior::Immediate } else { TransactionBehavior::Deferred })?;
    let target = resolve_db(&tx, database_id(path)?, project, task, owner)?;
    // Hold the capability lock through the final expiry check and commit, so a
    // concurrent revoke orders before the operation or after its commit, never between.
    let reg = REGISTRY.lock().map_err(|_| DraftError::Internal)?;
    authenticated(&reg, &key, project, task, owner)?;
    if reg.grants[&key].target != target { return Err(DraftError::Denied); }
    let attempt = target.key.selection.attempt;
    if target.key.native.is_none() && (attempt.is_none() || matches!(target.mode, Mode::Inactive)) {
        return if mutation.is_none() { Ok(DraftSlot { draft: None }) } else { Err(DraftError::Conflict) };
    }
    // Keep the bindings alive for both read and the conditional write.
    let (task_key, project_key, owner_key, attempt_key) = (task.to_string(), project.to_string(),
        serde_json::to_string(owner).map_err(|_| DraftError::Internal)?, attempt.map(|id| id.to_string()).unwrap_or_default());
    let scope = params![task_key, project_key, uid, owner_key, attempt_key];
    let existing: Option<String> = tx.query_row(
        "SELECT document FROM context_inspector_drafts WHERE task_id=?1 AND project_id=?2 AND operator_uid=?3 AND owner=?4 AND attempt=?5",
        scope, |row| row.get(0),
    ).optional()?;
    let draft: Option<ContextDraft> = existing.as_deref().map(serde_json::from_str).transpose().map_err(|_| DraftError::Internal)?;
    if let Some(d) = &draft {
        if d.project_id != project || d.task_id != task || &d.owner != owner || d.source.attempt != attempt
            || session(&target, &reg).is_some_and(|s| s != d.source.session_id) {
            return Err(DraftError::Conflict);
        }
    }
    let (draft, write) = match mutation {
        None => (draft, None),
        Some(Mutation::Start(report)) => {
            if draft.is_some() || report.attempt != attempt { return Err(DraftError::Conflict); }
            (Some(seed(report, &target, &reg)?), Some("INSERT INTO context_inspector_drafts (task_id, project_id, operator_uid, owner, attempt, document) VALUES (?1,?2,?3,?4,?5,?6)"))
        }
        Some(Mutation::Edit { draft_id, expected_revision, edits }) => {
            let mut draft = draft.filter(|d| d.id == draft_id && d.revision == expected_revision).ok_or(DraftError::Conflict)?;
            apply(&mut draft, edits)?;
            draft.revision = draft.revision.checked_add(1).ok_or(DraftError::Internal)?;
            (Some(draft), Some("UPDATE context_inspector_drafts SET document=?6 WHERE task_id=?1 AND project_id=?2 AND operator_uid=?3 AND owner=?4 AND attempt=?5"))
        }
    };
    if let Some(sql) = write {
        let document = serde_json::to_string(draft.as_ref().ok_or(DraftError::Internal)?).map_err(|_| DraftError::Internal)?;
        tx.execute(sql, params![task_key, project_key, uid, owner_key, attempt_key, document])?;
    }
    authenticated(&reg, &key, project, task, owner)?;
    tx.commit()?;
    Ok(DraftSlot { draft })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_roots_and_ordered_child_validation() {
        let p = serde_json::json!({"name":"Notes", "symbol":"◇", "color":"#123abc"});
        let legacy: DraftCategory = serde_json::from_value(serde_json::json!({
            "id": UNCATEGORIZED, "presentation": p,
        })).unwrap();
        assert_eq!(legacy.parent_id, None);
        let mut categories = vec![legacy];
        let add = |id: Uuid, parent: &str| -> DraftEdit {
            serde_json::from_value(serde_json::json!({
                "kind": "add_subcategory", "id": id, "parent_id": parent, "presentation": p,
            })).unwrap()
        };
        let child = Uuid::new_v4();
        assert!(edit_rows(&mut categories, &mut [], add(child, "missing")).is_err());
        assert!(edit_rows(&mut categories, &mut [], add(Uuid::nil(), UNCATEGORIZED)).is_err());
        edit_rows(&mut categories, &mut [], add(child, UNCATEGORIZED)).unwrap();
        assert!(edit_rows(&mut categories, &mut [], add(child, UNCATEGORIZED)).is_err());
        assert_eq!(categories.len(), 2);
        for _ in categories.len()..MAX_CATEGORIES {
            edit_rows(&mut categories, &mut [], add(Uuid::new_v4(), UNCATEGORIZED)).unwrap();
        }
        assert!(edit_rows(&mut categories, &mut [], add(Uuid::new_v4(), UNCATEGORIZED)).is_err());
        let root = DraftEdit::AddCategory { id: Uuid::new_v4(), presentation: categories[0].presentation.clone() };
        assert!(edit_rows(&mut categories, &mut [], root).is_err());
        assert_eq!(categories.len(), MAX_CATEGORIES);
    }
}
