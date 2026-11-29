//! Native OMP is the sole todo authority. This module persists observations and guarded intent,
//! never a locally editable checklist or execution/scheduling state.
use crate::{
    project_binding,
    types::{
        MAX_TODO_ITEM_BYTES, MAX_TODO_ITEMS, MAX_TODO_PHASE_BYTES, MAX_TODO_PHASES, Task,
        TaskConfig, TodoItemExecution, serialized_json_size,
    },
    workflow::{WorkflowError, now_ms},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path, time::Duration};
use uuid::Uuid;

type Result<T, E = WorkflowError> = std::result::Result<T, E>;
pub const SOURCE_LEASE_MS: u64 = 45_000;
pub const MAX_SNAPSHOT_BYTES: usize = 1_048_576;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Abandoned,
    Blocked,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TodoDurability {
    Committed,
    Pending,
    Memory,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NativeTodoItem {
    pub content: String,
    pub status: TodoStatus,
    #[serde(
        default,
        deserialize_with = "optional_value",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "openapi", schemars(with = "String"))]
    pub blocker: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NativeTodoPhase {
    pub name: String,
    pub tasks: Vec<NativeTodoItem>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NativeTodoSnapshot {
    pub protocol_version: u32,
    pub source_instance_id: Uuid,
    pub session_id: String,
    #[serde(deserialize_with = "required_option")]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub session_file: Option<String>,
    pub branch_id: String,
    pub revision: String,
    #[serde(deserialize_with = "required_option")]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub generation_id: Option<String>,
    #[serde(deserialize_with = "required_option")]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub source_entry_id: Option<String>,
    pub present: bool,
    pub phases: Vec<NativeTodoPhase>,
    pub durability: TodoDurability,
    #[serde(deserialize_with = "required_option")]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub error: Option<String>,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TodoOp {
    Init,
    Start,
    Done,
    Rm,
    Drop,
    Block,
    Unblock,
    Append,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoInitPhase {
    pub phase: String,
    pub items: Vec<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NativeTodoOperation {
    pub op: TodoOp,
    #[serde(
        default,
        deserialize_with = "optional_value",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "openapi", schemars(with = "Vec<TodoInitPhase>"))]
    pub list: Option<Vec<TodoInitPhase>>,
    #[serde(
        default,
        deserialize_with = "optional_value",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "openapi", schemars(with = "String"))]
    pub task: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_value",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "openapi", schemars(with = "String"))]
    pub phase: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_value",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "openapi", schemars(with = "Vec<String>"))]
    pub items: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "optional_value",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "openapi", schemars(with = "String"))]
    pub reason: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NativeTodoTransitionRequest {
    pub request_id: Uuid,
    pub source_instance_id: Uuid,
    pub session_id: String,
    pub branch_id: String,
    #[serde(deserialize_with = "required_option")]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub generation_id: Option<String>,
    pub expected_revision: String,
    pub operation: NativeTodoOperation,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TodoOutcome {
    Pending,
    Applied,
    Replayed,
    Rejected,
    Uncertain,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NativeTodoTransitionReceipt {
    pub request_id: Uuid,
    #[serde(deserialize_with = "native_outcome")]
    #[cfg_attr(feature = "openapi", schemars(schema_with = "native_outcome_schema"))]
    pub outcome: TodoOutcome,
    #[serde(deserialize_with = "required_option")]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub reason: Option<String>,
    #[serde(deserialize_with = "required_option")]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub accepted_source_entry_id: Option<String>,
    pub snapshot: NativeTodoSnapshot,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoPublication {
    pub source_id: Uuid,
    pub publication_token: String,
    pub sequence: u64,
    pub cwd: String,
    pub title: String,
    #[serde(deserialize_with = "required_option")]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub question_instance_id: Option<Uuid>,
    pub snapshot: NativeTodoSnapshot,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TodoConnectionState {
    Live,
    Stale,
    Offline,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoSource {
    pub id: Uuid,
    pub sequence: u64,
    pub cwd: String,
    pub title: String,
    pub question_instance_id: Option<Uuid>,
    pub snapshot: NativeTodoSnapshot,
    pub connection_state: TodoConnectionState,
    pub project_id: Option<Uuid>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoSources {
    pub sources: Vec<TodoSource>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoSourceToken {
    pub publication_token: String,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TodoCapability {
    Observe,
    Edit,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoWorkspaceWitness {
    pub endpoint: String,
    pub server_incarnation: String,
    pub workspace_id: String,
    pub cwd: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoBinding {
    pub id: Uuid,
    pub project_id: Uuid,
    pub source_id: Uuid,
    pub revision: u64,
    pub capability: TodoCapability,
    pub active: bool,
    pub workspace: TodoWorkspaceWitness,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoBindings {
    pub bindings: Vec<TodoBinding>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct BindTodoSource {
    pub source_id: Uuid,
    pub expected_source_sequence: u64,
    pub expected_workspace_revision: u64,
    #[serde(deserialize_with = "required_option")]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub expected_revision: Option<u64>,
    pub capability: TodoCapability,
    pub operation_id: Uuid,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct UnbindTodoSource {
    pub expected_revision: u64,
    pub operation_id: Uuid,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TodoSynchronization {
    Live,
    Stale,
    Offline,
    Pending,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoItem {
    pub id: Uuid,
    pub content: String,
    pub status: TodoStatus,
    pub blocker: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub execution: Option<TodoExecutionLink>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoExecutionLink {
    pub definition_item_id: Uuid,
    pub assignment: TodoItemExecution,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoWorkflowOwner {
    pub run_id: Uuid,
    pub node_id: String,
    pub attempt_id: Uuid,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoPhase {
    pub id: Uuid,
    pub title: String,
    pub closed: usize,
    pub completed: usize,
    pub abandoned: usize,
    pub total: usize,
    pub items: Vec<TodoItem>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoList {
    pub present: bool,
    pub id: Uuid,
    pub project_id: Uuid,
    pub source_id: Uuid,
    pub binding_id: Uuid,
    pub task_id: Option<Uuid>,
    pub session_id: String,
    pub source_instance_id: Uuid,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub workflow: Option<TodoWorkflowOwner>,
    pub branch_id: String,
    pub generation_id: Option<String>,
    pub native_revision: String,
    pub source_sequence: u64,
    pub current: bool,
    pub synchronization: TodoSynchronization,
    pub identity_ambiguous: bool,
    pub phases: Vec<TodoPhase>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoLists {
    pub lists: Vec<TodoList>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CreateTodoTransition {
    pub operation_id: Uuid,
    pub expected_revision: String,
    pub expected_source_instance_id: Uuid,
    pub expected_branch_id: String,
    #[serde(deserialize_with = "required_option")]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub expected_generation_id: Option<String>,
    pub operation: NativeTodoOperation,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoTransition {
    pub operation_id: Uuid,
    pub project_id: Uuid,
    pub list_id: Uuid,
    pub source_id: Uuid,
    pub binding_id: Uuid,
    pub request: NativeTodoTransitionRequest,
    pub outcome: TodoOutcome,
    pub reason: Option<String>,
    pub delivered: bool,
    pub receipt: Option<NativeTodoTransitionReceipt>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoTransitions {
    pub transitions: Vec<TodoTransition>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoCommands {
    pub commands: Vec<NativeTodoTransitionRequest>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoReceiptInput {
    pub publication_token: String,
    pub sequence: u64,
    pub receipt: NativeTodoTransitionReceipt,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoHistoryEvent {
    pub id: u64,
    pub list_id: Uuid,
    pub source_sequence: u64,
    pub at_ms: u64,
    pub kind: String,
    pub snapshot: NativeTodoSnapshot,
    pub projection: TodoList,
    pub transition: Option<TodoTransition>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoHistory {
    pub events: Vec<TodoHistoryEvent>,
    pub next_cursor: Option<u64>,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoHistoryQuery {
    pub limit: Option<usize>,
    pub cursor: Option<u64>,
}

fn invalid(message: impl Into<String>) -> WorkflowError {
    WorkflowError::Validation(message.into())
}
fn conflict(message: impl Into<String>) -> WorkflowError {
    WorkflowError::Conflict(message.into())
}
fn encode(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}
fn decode<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    Ok(serde_json::from_str(text)?)
}
fn connect(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}
fn text(value: &str, max: usize, name: &str, empty: bool) -> Result<()> {
    if (!empty && value.trim().is_empty()) || value.len() > max || value.contains('\0') {
        return Err(invalid(format!(
            "{name} must {}contain at most {max} bytes and no NUL",
            if empty { "" } else { "be nonempty and " }
        )));
    }
    Ok(())
}
fn token_digest(token: &str) -> Result<String> {
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid(
            "publication_token must be exactly 64 hexadecimal characters",
        ));
    }
    Ok(format!("{:x}", Sha256::digest(token.as_bytes())))
}
pub(crate) fn validate_snapshot(snapshot: &NativeTodoSnapshot) -> Result<()> {
    if snapshot.source_instance_id.is_nil() {
        return Err(invalid("Native sourceInstanceId must be a nonnil UUID"));
    }
    if snapshot.protocol_version != 1 {
        return Err(invalid(
            "Unsupported native todo protocolVersion; expected 1",
        ));
    }
    text(&snapshot.session_id, 4096, "sessionId", false)?;
    text(&snapshot.branch_id, 4096, "branchId", false)?;
    text(&snapshot.revision, 4096, "revision", false)?;
    for (value, name) in [
        (&snapshot.session_file, "sessionFile"),
        (&snapshot.generation_id, "generationId"),
        (&snapshot.source_entry_id, "sourceEntryId"),
        (&snapshot.error, "error"),
    ] {
        if let Some(value) = value {
            text(value, 16384, name, true)?;
        }
    }
    validate_native_phases(&snapshot.phases)?;
    if !snapshot.present && !snapshot.phases.is_empty() {
        return Err(invalid("Absent native list cannot contain phases"));
    }
    if serialized_json_size(snapshot)? > MAX_SNAPSHOT_BYTES {
        return Err(invalid(
            "Native snapshot exceeds 1048576 bytes; canonical lists are never truncated",
        ));
    }
    Ok(())
}

pub(crate) fn validate_native_phases(phases: &[NativeTodoPhase]) -> Result<()> {
    if phases.len() > MAX_TODO_PHASES {
        return Err(invalid(
            "Native snapshot exceeds 256 phases; canonical lists are never truncated",
        ));
    }
    let mut total = 0usize;
    for phase in phases {
        text(&phase.name, MAX_TODO_PHASE_BYTES, "phase name", true)?;
        total += phase.tasks.len();
        for item in &phase.tasks {
            text(&item.content, MAX_TODO_ITEM_BYTES, "task content", true)?;
            if let Some(blocker) = &item.blocker {
                text(blocker, 16384, "task blocker", true)?;
            }
        }
    }
    if total > MAX_TODO_ITEMS || serialized_json_size(&phases)? > MAX_SNAPSHOT_BYTES {
        return Err(invalid(
            "Native snapshot exceeds 4096 items or 1048576 bytes; canonical lists are never truncated",
        ));
    }
    Ok(())
}
pub(crate) fn validate_operation(operation: &NativeTodoOperation) -> Result<()> {
    for (value, max, name) in [
        (&operation.task, MAX_TODO_ITEM_BYTES, "task"),
        (&operation.phase, MAX_TODO_PHASE_BYTES, "phase"),
        (&operation.reason, 16384, "reason"),
    ] {
        if let Some(value) = value {
            text(value, max, name, true)?;
        }
    }
    let mut count = 0usize;
    if let Some(list) = &operation.list {
        if list.len() > MAX_TODO_PHASES {
            return Err(invalid("Todo operation exceeds 256 phases"));
        }
        for phase in list {
            text(&phase.phase, MAX_TODO_PHASE_BYTES, "phase", true)?;
            count += phase.items.len();
            for item in &phase.items {
                text(item, MAX_TODO_ITEM_BYTES, "item", true)?;
            }
        }
    }
    if let Some(items) = &operation.items {
        count += items.len();
        for item in items {
            text(item, MAX_TODO_ITEM_BYTES, "item", true)?;
        }
    }
    if count > MAX_TODO_ITEMS || serialized_json_size(operation)? > MAX_SNAPSHOT_BYTES {
        return Err(invalid(
            "Todo operation exceeds native snapshot resource limits",
        ));
    }
    // Native OMP alone decides operation semantics and normalization.
    Ok(())
}

pub(crate) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS todo_sources (
        id TEXT PRIMARY KEY, token_digest TEXT NOT NULL, snapshot TEXT NOT NULL,
        heartbeat_ms INTEGER NOT NULL, active INTEGER NOT NULL, closed INTEGER NOT NULL);
        CREATE UNIQUE INDEX IF NOT EXISTS todo_native_identity ON todo_sources(
            json_extract(snapshot,'$.snapshot.sourceInstanceId'),json_extract(snapshot,'$.snapshot.sessionId')) WHERE closed=0;
        CREATE TABLE IF NOT EXISTS todo_deliveries (
            source_id TEXT NOT NULL, sequence TEXT NOT NULL, payload TEXT NOT NULL,
            PRIMARY KEY(source_id,sequence));
        CREATE TABLE IF NOT EXISTS todo_bindings (
        id TEXT PRIMARY KEY, project_id TEXT NOT NULL, source_id TEXT NOT NULL,
        active INTEGER NOT NULL, snapshot TEXT NOT NULL, UNIQUE(project_id,source_id));
        CREATE UNIQUE INDEX IF NOT EXISTS todo_source_owner ON todo_bindings(source_id) WHERE active=1;
        CREATE TABLE IF NOT EXISTS todo_lists (
        id TEXT PRIMARY KEY, project_id TEXT NOT NULL, source_id TEXT NOT NULL,
        binding_id TEXT NOT NULL, current INTEGER NOT NULL, snapshot TEXT NOT NULL);
        CREATE UNIQUE INDEX IF NOT EXISTS todo_current_list ON todo_lists(source_id) WHERE current=1;
        CREATE INDEX IF NOT EXISTS todo_project_lists ON todo_lists(project_id);
        CREATE TABLE IF NOT EXISTS todo_transitions (
        operation_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, list_id TEXT NOT NULL,
        source_id TEXT NOT NULL, binding_id TEXT NOT NULL, outcome TEXT NOT NULL,
        delivered INTEGER NOT NULL, request_json TEXT NOT NULL, snapshot TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS todo_source_transitions ON todo_transitions(source_id,outcome);
        CREATE TABLE IF NOT EXISTS todo_history (
        id INTEGER PRIMARY KEY AUTOINCREMENT, project_id TEXT NOT NULL,
        list_id TEXT NOT NULL, snapshot TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS todo_history_list ON todo_history(list_id,id);
        CREATE TABLE IF NOT EXISTS todo_binding_operations (
        operation_id TEXT PRIMARY KEY, project_id TEXT NOT NULL,
        request_json TEXT NOT NULL, snapshot TEXT NOT NULL);")
}

fn source_db(db: &Connection, id: Uuid) -> Result<TodoSource> {
    let (raw, heartbeat, active, closed): (String, u64, bool, bool) = db
        .query_row(
            "SELECT snapshot,heartbeat_ms,active,closed FROM todo_sources WHERE id=?1",
            [id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .ok_or(WorkflowError::NotFound)?;
    let mut source: TodoSource = decode(&raw)?;
    source.connection_state = if !active || closed {
        TodoConnectionState::Offline
    } else if now_ms().saturating_sub(heartbeat) > SOURCE_LEASE_MS {
        TodoConnectionState::Stale
    } else {
        TodoConnectionState::Live
    };
    source.project_id = active_binding(db, id)?.map(|b| b.project_id);
    Ok(source)
}
fn authorize_token(db: &Connection, id: Uuid, token: &str) -> Result<()> {
    let expected: String = db
        .query_row(
            "SELECT token_digest FROM todo_sources WHERE id=?1",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(WorkflowError::NotFound)?;
    let supplied = token_digest(token)?;
    let difference = expected
        .as_bytes()
        .iter()
        .zip(supplied.as_bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    if expected.len() != supplied.len() || difference != 0 {
        return Err(conflict(
            "Todo source publication token does not own this source",
        ));
    }
    Ok(())
}
fn active_binding(db: &Connection, source: Uuid) -> Result<Option<TodoBinding>> {
    db.query_row(
        "SELECT snapshot FROM todo_bindings WHERE source_id=?1 AND active=1",
        [source.to_string()],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(|s| decode(&s))
    .transpose()
}
fn binding_db(db: &Connection, project: Uuid, id: Uuid) -> Result<TodoBinding> {
    let raw: String = db
        .query_row(
            "SELECT snapshot FROM todo_bindings WHERE id=?1 AND project_id=?2",
            params![id.to_string(), project.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(WorkflowError::NotFound)?;
    decode(&raw)
}
fn save_binding(db: &Connection, binding: &TodoBinding) -> Result<()> {
    db.execute(
        "INSERT INTO todo_bindings(id,project_id,source_id,active,snapshot) VALUES(?1,?2,?3,?4,?5)
        ON CONFLICT(id) DO UPDATE SET active=excluded.active,snapshot=excluded.snapshot",
        params![
            binding.id.to_string(),
            binding.project_id.to_string(),
            binding.source_id.to_string(),
            binding.active,
            encode(binding)?
        ],
    )?;
    Ok(())
}
fn list_db(db: &Connection, project: Uuid, id: Uuid) -> Result<TodoList> {
    let raw: String = db
        .query_row(
            "SELECT snapshot FROM todo_lists WHERE id=?1 AND project_id=?2",
            params![id.to_string(), project.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(WorkflowError::NotFound)?;
    decode(&raw)
}
fn save_list(db: &Connection, list: &TodoList) -> Result<()> {
    db.execute("INSERT INTO todo_lists(id,project_id,source_id,binding_id,current,snapshot) VALUES(?1,?2,?3,?4,?5,?6)
        ON CONFLICT(id) DO UPDATE SET current=excluded.current,snapshot=excluded.snapshot",
        params![list.id.to_string(),list.project_id.to_string(),list.source_id.to_string(),list.binding_id.to_string(),list.current,encode(list)?])?;
    Ok(())
}
fn current_list(db: &Connection, source: Uuid) -> Result<Option<TodoList>> {
    db.query_row(
        "SELECT snapshot FROM todo_lists WHERE source_id=?1 AND current=1",
        [source.to_string()],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(|s| decode(&s))
    .transpose()
}
fn latest_list(db: &Connection, source: Uuid) -> Result<Option<TodoList>> {
    db.query_row(
        "SELECT snapshot FROM todo_lists WHERE source_id=?1 ORDER BY rowid DESC LIMIT 1",
        [source.to_string()],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(|raw| decode(&raw))
    .transpose()
}
fn save_transition(
    db: &Connection,
    transition: &TodoTransition,
    request_json: Option<&str>,
) -> Result<()> {
    let outcome = encode(&transition.outcome)?;
    db.execute("INSERT INTO todo_transitions(operation_id,project_id,list_id,source_id,binding_id,outcome,delivered,request_json,snapshot)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(operation_id) DO UPDATE SET outcome=excluded.outcome,delivered=excluded.delivered,snapshot=excluded.snapshot",
        params![transition.operation_id.to_string(),transition.project_id.to_string(),transition.list_id.to_string(),
        transition.source_id.to_string(),transition.binding_id.to_string(),outcome.trim_matches('\"'),transition.delivered,request_json.unwrap_or(""),encode(transition)?])?;
    Ok(())
}
fn event(
    db: &Connection,
    list: &TodoList,
    source: &TodoSource,
    kind: &str,
    transition: Option<&TodoTransition>,
) -> Result<()> {
    let mut event = TodoHistoryEvent {
        id: 0,
        list_id: list.id,
        source_sequence: source.sequence,
        at_ms: now_ms(),
        kind: kind.into(),
        snapshot: source.snapshot.clone(),
        projection: list.clone(),
        transition: transition.cloned(),
    };
    db.execute(
        "INSERT INTO todo_history(project_id,list_id,snapshot) VALUES(?1,?2,'')",
        params![list.project_id.to_string(), list.id.to_string()],
    )?;
    event.id = db.last_insert_rowid() as u64;
    db.execute(
        "UPDATE todo_history SET snapshot=?2 WHERE id=?1",
        params![event.id, encode(&event)?],
    )?;
    Ok(())
}
fn witness(project: &crate::types::Project) -> Result<TodoWorkspaceWitness> {
    let b = &project.workspace_binding;
    Ok(TodoWorkspaceWitness {
        endpoint: b
            .endpoint
            .clone()
            .ok_or_else(|| conflict("Project endpoint unavailable"))?,
        server_incarnation: b
            .server_incarnation
            .clone()
            .ok_or_else(|| conflict("Project incarnation unavailable"))?,
        workspace_id: b
            .workspace_id
            .clone()
            .ok_or_else(|| conflict("Project workspace unavailable"))?,
        cwd: b
            .cwd
            .clone()
            .ok_or_else(|| conflict("Project cwd unavailable"))?,
    })
}
fn ready(db: &Connection, project: Uuid) -> Result<crate::types::Project> {
    project_binding::require_ready_db(db, project).map_err(|e| conflict(e.to_string()))
}
fn binding_ready(db: &Connection, binding: &TodoBinding, source: &TodoSource) -> Result<()> {
    if !binding.active {
        return Err(conflict("Todo binding is inactive"));
    }
    let project = ready(db, binding.project_id)?;
    if witness(&project)? != binding.workspace || source.cwd != binding.workspace.cwd {
        return Err(conflict(
            "Todo binding workspace witnesses changed; explicitly accept the source again",
        ));
    }
    Ok(())
}

fn source_transitions(db: &Connection, source: Uuid) -> Result<Vec<TodoTransition>> {
    db.prepare("SELECT snapshot FROM todo_transitions WHERE source_id=?1 AND outcome IN ('pending','uncertain') ORDER BY rowid")?
        .query_map([source.to_string()], |r| r.get::<_,String>(0))?
        .map(|r| decode(&r?)).collect()
}
fn invalidate_intent(db: &Connection, source: &TodoSource, reason: &str) -> Result<()> {
    for mut transition in source_transitions(db, source.id)? {
        if transition.outcome == TodoOutcome::Pending {
            transition.outcome = if transition.delivered {
                TodoOutcome::Uncertain
            } else {
                TodoOutcome::Rejected
            };
            transition.reason = Some(reason.into());
            transition.updated_at_ms = now_ms();
            save_transition(db, &transition, None)?;
            let list = list_db(db, transition.project_id, transition.list_id)?;
            event(
                db,
                &list,
                source,
                "transition_invalidated",
                Some(&transition),
            )?;
        }
    }
    Ok(())
}
fn retire(db: &Connection, source: &TodoSource, reason: &str) -> Result<()> {
    if let Some(mut list) = current_list(db, source.id)? {
        list.current = false;
        list.synchronization = TodoSynchronization::Offline;
        save_list(db, &list)?;
        event(db, &list, source, reason, None)?;
    }
    invalidate_intent(db, source, reason)
}
fn deactivate(db: &Connection, mut binding: TodoBinding, reason: &str) -> Result<TodoBinding> {
    if binding.active {
        binding.active = false;
        binding.revision += 1;
        save_binding(db, &binding)?;
        if let Ok(source) = source_db(db, binding.source_id) {
            retire(db, &source, reason)?;
        }
    }
    Ok(binding)
}
pub(crate) fn require_no_pending_db(db: &Connection, project: Uuid) -> Result<()> {
    let busy: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM todo_transitions t JOIN todo_sources s ON s.id=t.source_id
        WHERE t.project_id=?1 AND (t.outcome='pending' OR (t.outcome='uncertain' AND t.delivered=1)))",
        [project.to_string()], |r| r.get(0))?;
    if busy {
        return Err(conflict(
            "Resolve pending or delivered-uncertain native todo edits before rebinding or deleting the project",
        ));
    }
    Ok(())
}
pub(crate) fn revoke_project_db(db: &Connection, project: Uuid) -> Result<()> {
    let bindings: Vec<TodoBinding> = db
        .prepare("SELECT snapshot FROM todo_bindings WHERE project_id=?1 AND active=1")?
        .query_map([project.to_string()], |r| r.get::<_, String>(0))?
        .map(|r| decode(&r?))
        .collect::<Result<_>>()?;
    for binding in bindings {
        deactivate(db, binding, "workspace_binding_changed")?;
    }
    Ok(())
}
pub(crate) fn delete_project_db(db: &Connection, project: Uuid) -> Result<()> {
    require_no_pending_db(db, project)?;
    revoke_project_db(db, project)?;
    for table in [
        "todo_history",
        "todo_transitions",
        "todo_lists",
        "todo_bindings",
        "todo_binding_operations",
    ] {
        db.execute(
            &format!("DELETE FROM {table} WHERE project_id=?1"),
            [project.to_string()],
        )?;
    }
    Ok(())
}
pub fn recover(path: &Path) -> Result<()> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute("UPDATE todo_sources SET active=0", [])?;
    let rows = tx
        .prepare("SELECT snapshot FROM todo_transitions WHERE outcome='pending' AND delivered=1")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for raw in rows {
        let mut transition: TodoTransition = decode(&raw)?;
        transition.outcome = TodoOutcome::Uncertain;
        transition.reason =
            Some("Backend restarted after native delivery; awaiting exact source receipt".into());
        transition.updated_at_ms = now_ms();
        save_transition(&tx, &transition, None)?;
        let source = source_db(&tx, transition.source_id)?;
        let list = list_db(&tx, transition.project_id, transition.list_id)?;
        event(&tx, &list, &source, "backend_recovery", Some(&transition))?;
    }
    tx.commit()?;
    Ok(())
}

struct ManagedOwner {
    project_id: Uuid,
    execution_id: Uuid,
    workflow: Option<TodoWorkflowOwner>,
}

fn workflow_owner(
    db: &Connection,
    project: Uuid,
    attempt: Uuid,
) -> Result<Option<TodoWorkflowOwner>> {
    let rows = db.prepare("SELECT r.id,json_extract(a.value,'$.node_id') FROM workflow_runs r,
        json_each(r.snapshot,'$.attempts') a WHERE r.project_id=?1 AND json_extract(a.value,'$.id')=?2
        AND EXISTS(SELECT 1 FROM json_each(r.snapshot,'$.definition.nodes') n
            WHERE json_extract(n.value,'$.id')=json_extract(a.value,'$.node_id')
            AND json_extract(n.value,'$.operation.type')='task') LIMIT 2")?
        .query_map(params![project.to_string(),attempt.to_string()], |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?)))?
        .collect::<std::result::Result<Vec<_>,_>>()?;
    match rows.as_slice() {
        [] => Ok(None),
        [(run, node)] => Ok(Some(TodoWorkflowOwner {
            run_id: Uuid::parse_str(run).map_err(|error| conflict(error.to_string()))?,
            node_id: node.clone(),
            attempt_id: attempt,
        })),
        _ => Err(conflict("Workflow attempt has ambiguous project ownership")),
    }
}

fn managed_owner(db: &Connection, source: &TodoSource) -> Result<Option<ManagedOwner>> {
    let Some(instance) = source.question_instance_id else {
        return Ok(None);
    };
    let Some(session_file) = source.snapshot.session_file.as_deref() else {
        return Ok(None);
    };
    let owners: u64 = db.query_row("SELECT COUNT(*) FROM project_session_provenance WHERE instance_id=?1 AND session_id=?2 AND active=1",
        params![instance.to_string(),source.snapshot.session_id],|r|r.get(0))?;
    if owners != 1 {
        return Ok(None);
    }
    let row: Option<(String, String, String, String, String, String)> = db
        .query_row(
            "SELECT p.project_id,p.task_id,s.snapshot,p.endpoint,p.incarnation,p.workspace_id
         FROM project_session_provenance p JOIN question_sessions s ON s.instance_id=p.instance_id
         WHERE p.instance_id=?1 AND p.session_id=?2 AND s.session_id=p.session_id
         AND s.active=1 AND s.heartbeat_ms>=?3 AND p.active=1",
            params![
                instance.to_string(),
                source.snapshot.session_id,
                now_ms().saturating_sub(SOURCE_LEASE_MS)
            ],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((project, task, raw, endpoint, incarnation, workspace)) = row else {
        return Ok(None);
    };
    let session: crate::questions::QuestionSession = decode(&raw)?;
    if session.instance_id != instance
        || session.session_id != source.snapshot.session_id
        || session.session_file.as_deref() != Some(session_file)
        || session.cwd != source.cwd
    {
        return Ok(None);
    }
    let project_id = Uuid::parse_str(&project).map_err(|e| conflict(e.to_string()))?;
    let task_id = Uuid::parse_str(&task).map_err(|e| conflict(e.to_string()))?;
    let Ok(project) = ready(db, project_id) else {
        return Ok(None);
    };
    let expected = witness(&project)?;
    if expected.endpoint != endpoint
        || expected.server_incarnation != incarnation
        || expected.workspace_id != workspace
        || expected.cwd != source.cwd
    {
        return Ok(None);
    }
    let task_exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1 AND project_id=?2 AND space_id=?3 AND native_source_json IS NULL)",
        params![task_id.to_string(), project_id.to_string(), workspace],
        |r| r.get(0),
    )?;
    let workflow = workflow_owner(db, project_id, task_id)?;
    if task_exists == workflow.is_some() {
        return Ok(None);
    }
    Ok(Some(ManagedOwner {
        project_id,
        execution_id: task_id,
        workflow,
    }))
}
fn managed_binding(db: &Connection, source: &TodoSource) -> Result<()> {
    let Some(owner) = managed_owner(db, source)? else {
        return Ok(());
    };
    let project_id = owner.project_id;
    if let Some(binding) = active_binding(db, source.id)? {
        if binding.project_id != project_id {
            return Err(conflict(
                "Native source belongs to a different executor-managed project",
            ));
        }
        return Ok(());
    }
    // Explicit deactivation is not undone by later heartbeats, even for managed sessions.
    let prior: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM todo_bindings WHERE source_id=?1)",
        [source.id.to_string()],
        |r| r.get(0),
    )?;
    if !prior {
        save_binding(
            db,
            &TodoBinding {
                id: Uuid::new_v4(),
                project_id,
                source_id: source.id,
                revision: 1,
                capability: TodoCapability::Observe,
                active: true,
                workspace: witness(&ready(db, project_id)?)?,
            },
        )?;
    }
    Ok(())
}
fn project_snapshot(
    db: &Connection,
    source: &TodoSource,
    kind: &str,
    new_generation: bool,
) -> Result<()> {
    let Some(binding) = active_binding(db, source.id)? else {
        return Ok(());
    };
    let project =
        project_binding::project_db(db, binding.project_id).map_err(|e| conflict(e.to_string()))?;
    if witness(&project)? != binding.workspace || source.cwd != binding.workspace.cwd {
        deactivate(db, binding, "workspace_witness_changed")?;
        return Ok(());
    }
    let old = latest_list(db, source.id)?;
    let same_generation = old.as_ref().is_some_and(|list| {
        list.binding_id == binding.id
            && list.source_instance_id == source.snapshot.source_instance_id
            && list.session_id == source.snapshot.session_id
            && list.branch_id == source.snapshot.branch_id
            && list.generation_id == source.snapshot.generation_id
    });
    if old.is_some() && !same_generation {
        retire(db, source, "native_generation_retired")?;
    }
    let acknowledged = source.snapshot.durability == TodoDurability::Committed;
    if !acknowledged {
        if let Some(mut list) = current_list(db, source.id)? {
            list.synchronization = TodoSynchronization::Pending;
            save_list(db, &list)?;
            event(db, &list, source, kind, None)?;
            return Ok(());
        }
        // A source first observed pending still has complete historical evidence, not
        // an acknowledged current projection. Persistence promotes the same identity.
    }
    let previous = if same_generation { old } else { None };
    // Activation and acceptance cannot transfer native generation ownership.
    // Preserve an explicitly unowned generation too; a later dispatch did not create it.
    let owner = if let Some(previous) = previous.as_ref() {
        Some((previous.task_id, previous.workflow.clone()))
    } else if let Some(generation) = source.snapshot.generation_id.as_ref() {
        db.query_row("SELECT json_extract(snapshot,'$.task_id'),json_extract(snapshot,'$.workflow')
            FROM todo_lists WHERE project_id=?1 AND json_extract(snapshot,'$.source_instance_id')=?2
            AND json_extract(snapshot,'$.session_id')=?3 AND json_extract(snapshot,'$.generation_id')=?4
            ORDER BY rowid LIMIT 1",
            params![binding.project_id.to_string(),source.snapshot.source_instance_id.to_string(),source.snapshot.session_id,generation],
            |row| Ok((row.get::<_,Option<String>>(0)?,row.get::<_,Option<String>>(1)?))).optional()?
            .map(|(task,workflow)| -> Result<_> { Ok((
                task.map(|id| Uuid::parse_str(&id).map_err(|error| conflict(error.to_string()))).transpose()?,
                workflow.map(|raw| decode::<TodoWorkflowOwner>(&raw)).transpose()?,
            )) }).transpose()?
    } else {
        None
    };
    let (task_id, workflow) = match owner {
        Some(owner) => owner,
        None => match managed_owner(db, source)?
            .filter(|owner| owner.project_id == binding.project_id)
            // Binding, root-ready, and a heartbeat of previously observed native
            // state cannot prove that the current dispatch created that generation.
            .filter(|_| new_generation)
        {
            Some(owner) => (
                owner.workflow.is_none().then_some(owner.execution_id),
                owner.workflow,
            ),
            None => (None, None),
        },
    };
    let mut phase_counts = HashMap::new();
    let mut item_counts = HashMap::new();
    for phase in &source.snapshot.phases {
        *phase_counts.entry(phase.name.as_str()).or_insert(0usize) += 1;
        for item in &phase.tasks {
            *item_counts.entry(item.content.as_str()).or_insert(0usize) += 1;
        }
    }
    let mut old_phases = HashMap::new();
    let mut old_items = HashMap::new();
    if let Some(old) = &previous {
        for phase in &old.phases {
            old_phases
                .entry(phase.title.as_str())
                .or_insert_with(Vec::new)
                .push(phase.id);
            for item in &phase.items {
                old_items
                    .entry(item.content.as_str())
                    .or_insert_with(Vec::new)
                    .push(item);
            }
        }
    }
    let identity_ambiguous = phase_counts
        .values()
        .chain(item_counts.values())
        .any(|count| *count > 1);
    let unchanged = previous.as_ref().is_some_and(|old| {
        old.native_revision == source.snapshot.revision && old.present == source.snapshot.present
    });
    if unchanged && !projection_matches(previous.as_ref().unwrap(), &source.snapshot) {
        return Err(conflict(
            "Native revision cannot identify different committed list contents",
        ));
    }
    let phases = if unchanged {
        previous.as_ref().unwrap().phases.clone()
    } else {
        source
            .snapshot
            .phases
            .iter()
            .map(|phase| {
                let phase_id = old_phases
                    .get(phase.name.as_str())
                    .filter(|ids| ids.len() == 1 && phase_counts[phase.name.as_str()] == 1)
                    .map(|ids| ids[0])
                    .unwrap_or_else(Uuid::new_v4);
                let items: Vec<TodoItem> = phase
                    .tasks
                    .iter()
                    .map(|item| {
                        let prior = old_items
                            .get(item.content.as_str())
                            .filter(|items| {
                                items.len() == 1 && item_counts[item.content.as_str()] == 1
                            })
                            .map(|items| items[0]);
                        TodoItem {
                            id: prior.map(|item| item.id).unwrap_or_else(Uuid::new_v4),
                            content: item.content.clone(),
                            status: item.status,
                            blocker: item.blocker.clone(),
                            execution: prior.and_then(|item| item.execution.clone()),
                        }
                    })
                    .collect();
                let completed = items
                    .iter()
                    .filter(|i| i.status == TodoStatus::Completed)
                    .count();
                let abandoned = items
                    .iter()
                    .filter(|i| i.status == TodoStatus::Abandoned)
                    .count();
                TodoPhase {
                    id: phase_id,
                    title: phase.name.clone(),
                    closed: completed + abandoned,
                    completed,
                    abandoned,
                    total: items.len(),
                    items,
                }
            })
            .collect()
    };
    let list = TodoList {
        present: source.snapshot.present,
        id: previous
            .as_ref()
            .map(|old| old.id)
            .unwrap_or_else(Uuid::new_v4),
        project_id: binding.project_id,
        source_id: source.id,
        binding_id: binding.id,
        task_id,
        workflow,
        session_id: source.snapshot.session_id.clone(),
        source_instance_id: source.snapshot.source_instance_id,
        branch_id: source.snapshot.branch_id.clone(),
        generation_id: source.snapshot.generation_id.clone(),
        native_revision: source.snapshot.revision.clone(),
        source_sequence: source.sequence,
        current: acknowledged,
        synchronization: if acknowledged {
            TodoSynchronization::Live
        } else {
            TodoSynchronization::Pending
        },
        identity_ambiguous,
        phases,
    };
    save_list(db, &list)?;
    event(db, &list, source, kind, None)?;
    Ok(())
}

pub fn sources(path: &Path) -> Result<TodoSources> {
    let db = connect(path)?;
    let ids = db
        .prepare("SELECT id FROM todo_sources ORDER BY rowid")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(TodoSources {
        sources: ids
            .iter()
            .map(|id| {
                let id = Uuid::parse_str(id).map_err(|e| conflict(e.to_string()))?;
                source_db(&db, id)
            })
            .collect::<Result<_>>()?,
    })
}
pub fn publish(path: &Path, input: TodoPublication) -> Result<TodoSource> {
    if input.source_id.is_nil() || input.question_instance_id.is_some_and(|id| id.is_nil()) {
        return Err(invalid(
            "Source and question instance identities must be nonnil UUIDs",
        ));
    }
    validate_snapshot(&input.snapshot)?;
    if input.sequence == 0 {
        return Err(invalid("Publication sequence starts at 1"));
    }
    text(&input.cwd, 16384, "cwd", false)?;
    text(&input.title, 4096, "title", false)?;
    if !Path::new(&input.cwd).is_absolute() {
        return Err(invalid("Native source cwd must be absolute"));
    }
    let digest = token_digest(&input.publication_token)?;
    let envelope = encode(
        &serde_json::json!({"kind":"publication","source_id":input.source_id,
        "sequence":input.sequence,"cwd":input.cwd,"title":input.title,
        "question_instance_id":input.question_instance_id,"snapshot":input.snapshot}),
    )?;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM todo_sources WHERE id=?1)",
        [input.source_id.to_string()],
        |r| r.get(0),
    )?;
    let mut source = TodoSource {
        id: input.source_id,
        sequence: input.sequence,
        cwd: input.cwd,
        title: input.title,
        question_instance_id: input.question_instance_id,
        snapshot: input.snapshot,
        connection_state: TodoConnectionState::Live,
        project_id: None,
    };
    let mut changed = true;
    let mut new_generation = true;
    if exists {
        authorize_token(&tx, source.id, &input.publication_token)?;
        let old = source_db(&tx, source.id)?;
        new_generation = old.snapshot.generation_id != source.snapshot.generation_id;
        if old.snapshot.source_instance_id != source.snapshot.source_instance_id
            || old.snapshot.session_id != source.snapshot.session_id
        {
            return Err(conflict(
                "source_id cannot change native instance or session identity",
            ));
        }
        let closed: bool = tx.query_row(
            "SELECT closed FROM todo_sources WHERE id=?1",
            [source.id.to_string()],
            |r| r.get(0),
        )?;
        if closed {
            return Err(conflict(
                "Todo source is closed; a new native session must enroll a fresh source_id",
            ));
        }
        delivery(&tx, source.id, source.sequence, &envelope)?;
        if source.sequence < old.sequence {
            tx.commit()?;
            return Ok(old);
        }
        if source.sequence == old.sequence {
            if source.snapshot != old.snapshot
                || source.cwd != old.cwd
                || source.title != old.title
                || source.question_instance_id != old.question_instance_id
            {
                return Err(conflict(
                    "Publication sequence already identifies a different payload",
                ));
            }
            changed = false;
        }
        if source.snapshot.revision == old.snapshot.revision
            && source.snapshot.durability == TodoDurability::Committed
            && old.snapshot.durability == TodoDurability::Committed
            && (source.snapshot.phases != old.snapshot.phases
                || source.snapshot.present != old.snapshot.present)
        {
            return Err(conflict(
                "Native revision cannot identify different committed list contents",
            ));
        }
        source.project_id = old.project_id;
    } else {
        let reserved: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM todo_bindings WHERE source_id=?1)
            OR EXISTS(SELECT 1 FROM todo_sources s WHERE json_extract(s.snapshot,'$.snapshot.sourceInstanceId')=?2
            AND json_extract(s.snapshot,'$.snapshot.sessionId')=?3 AND (s.closed=0 OR EXISTS(
                SELECT 1 FROM todo_transitions t WHERE t.source_id=s.id AND t.delivered=1 AND t.outcome IN ('pending','uncertain'))))",
            params![source.id.to_string(),source.snapshot.source_instance_id.to_string(),source.snapshot.session_id],|r|r.get(0))?;
        if reserved {
            return Err(conflict(
                "Native instance/session already enrolled, or source_id is reserved historical evidence",
            ));
        }
        delivery(&tx, source.id, source.sequence, &envelope)?;
    }
    tx.execute("INSERT INTO todo_sources(id,token_digest,snapshot,heartbeat_ms,active,closed) VALUES(?1,?2,?3,?4,1,0)
        ON CONFLICT(id) DO UPDATE SET snapshot=excluded.snapshot,heartbeat_ms=excluded.heartbeat_ms,active=1",
        params![source.id.to_string(),digest,encode(&source)?,now_ms()])?;
    managed_binding(&tx, &source)?;
    if changed
        || !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM todo_lists WHERE source_id=?1)",
            [source.id.to_string()],
            |row| row.get::<_, bool>(0),
        )?
    {
        project_snapshot(&tx, &source, "publication", new_generation)?;
    }
    resolve_committed_receipts(&tx, &source)?;
    let result = source_db(&tx, source.id)?;
    tx.commit()?;
    Ok(result)
}
pub fn close(path: &Path, source: Uuid, input: TodoSourceToken) -> Result<TodoSource> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    authorize_token(&tx, source, &input.publication_token)?;
    tx.execute(
        "UPDATE todo_sources SET active=0,closed=1 WHERE id=?1",
        [source.to_string()],
    )?;
    let source = source_db(&tx, source)?;
    invalidate_intent(&tx, &source, "Native todo source closed")?;
    if let Some(list) = current_list(&tx, source.id)? {
        event(&tx, &list, &source, "source_closed", None)?;
    }
    tx.commit()?;
    Ok(source)
}

fn binding_replay(
    db: &Connection,
    operation: Uuid,
    project: Uuid,
    request: &str,
) -> Result<Option<TodoBinding>> {
    let row: Option<(String,String,String)> = db.query_row(
        "SELECT project_id,request_json,snapshot FROM todo_binding_operations WHERE operation_id=?1",
        [operation.to_string()], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    if let Some((old_project, old_request, raw)) = row {
        if old_project != project.to_string() || old_request != request {
            return Err(conflict(
                "Todo binding operation_id already identifies a different request",
            ));
        }
        return Ok(Some(decode(&raw)?));
    }
    Ok(None)
}
fn binding_receipt(
    db: &Connection,
    operation: Uuid,
    request: &str,
    binding: &TodoBinding,
) -> Result<()> {
    db.execute("INSERT INTO todo_binding_operations(operation_id,project_id,request_json,snapshot) VALUES(?1,?2,?3,?4)",
        params![operation.to_string(),binding.project_id.to_string(),request,encode(binding)?])?;
    Ok(())
}
pub fn bindings(path: &Path, project: Uuid) -> Result<TodoBindings> {
    let db = connect(path)?;
    project_binding::project_db(&db, project).map_err(|e| conflict(e.to_string()))?;
    let bindings = db
        .prepare("SELECT snapshot FROM todo_bindings WHERE project_id=?1 ORDER BY rowid")?
        .query_map([project.to_string()], |r| r.get::<_, String>(0))?
        .map(|r| decode(&r?))
        .collect::<Result<_>>()?;
    Ok(TodoBindings { bindings })
}
pub fn bind(path: &Path, project: Uuid, input: BindTodoSource) -> Result<TodoBinding> {
    if input.operation_id.is_nil() {
        return Err(invalid("operation_id must be a nonnil UUID"));
    }
    let request = encode(&serde_json::json!({"kind":"bind","project_id":project,"input":input}))?;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(binding) = binding_replay(&tx, input.operation_id, project, &request)? {
        return Ok(binding);
    }
    let workspace = ready(&tx, project)?;
    if workspace.workspace_binding.revision != input.expected_workspace_revision {
        return Err(conflict(
            "Workspace revision changed; explicitly review the native source again",
        ));
    }
    let source = source_db(&tx, input.source_id)?;
    if source.sequence != input.expected_source_sequence {
        return Err(conflict(
            "Native source sequence changed; refresh before accepting",
        ));
    }
    if source.connection_state != TodoConnectionState::Live {
        return Err(conflict("Only a live native source may be accepted"));
    }
    let witnesses = witness(&workspace)?;
    if witnesses.cwd != source.cwd {
        return Err(conflict(
            "Native source cwd must exactly match the configured project cwd",
        ));
    }
    if let Some(owner) = active_binding(&tx, source.id)? {
        if owner.project_id != project {
            return Err(conflict(
                "Native source is already bound to a different project",
            ));
        }
    }
    if managed_owner(&tx, &source)?.is_some_and(|owner| owner.project_id != project) {
        return Err(conflict(
            "Native source belongs to a different executor-managed project",
        ));
    }
    if source_transitions(&tx, source.id)?
        .iter()
        .any(|transition| transition.project_id != project)
    {
        return Err(conflict(
            "Native source has unresolved effects owned by another project; binding cannot reroute them",
        ));
    }
    let previous: Option<TodoBinding> = tx
        .query_row(
            "SELECT snapshot FROM todo_bindings WHERE project_id=?1 AND source_id=?2",
            params![project.to_string(), source.id.to_string()],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| decode(&raw))
        .transpose()?;
    let mut binding = match (previous, input.expected_revision) {
        (None, None) => TodoBinding {
            id: Uuid::new_v4(),
            project_id: project,
            source_id: source.id,
            revision: 0,
            capability: input.capability,
            active: true,
            workspace: witnesses.clone(),
        },
        (Some(binding), Some(expected)) if binding.revision == expected => binding,
        _ => {
            return Err(conflict(
                "Todo binding revision changed; null creates only, existing bindings require the exact revision",
            ));
        }
    };
    if binding.capability != input.capability || binding.workspace != witnesses {
        invalidate_intent(&tx, &source, "Todo binding capability or workspace changed")?;
    }
    binding.revision += 1;
    binding.active = true;
    binding.capability = input.capability;
    binding.workspace = witnesses;
    save_binding(&tx, &binding)?;
    project_snapshot(&tx, &source, "source_accepted", false)?;
    binding_receipt(&tx, input.operation_id, &request, &binding)?;
    tx.commit()?;
    Ok(binding)
}
pub fn unbind(
    path: &Path,
    project: Uuid,
    id: Uuid,
    input: UnbindTodoSource,
) -> Result<TodoBinding> {
    if input.operation_id.is_nil() {
        return Err(invalid("operation_id must be a nonnil UUID"));
    }
    let request = encode(
        &serde_json::json!({"kind":"unbind","project_id":project,"binding_id":id,"input":input}),
    )?;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(binding) = binding_replay(&tx, input.operation_id, project, &request)? {
        return Ok(binding);
    }
    let binding = binding_db(&tx, project, id)?;
    if binding.revision != input.expected_revision {
        return Err(conflict("Todo binding revision changed"));
    }
    let binding = deactivate(&tx, binding, "source_unbound")?;
    binding_receipt(&tx, input.operation_id, &request, &binding)?;
    tx.commit()?;
    Ok(binding)
}
fn visible_list(db: &Connection, mut list: TodoList) -> Result<TodoList> {
    list.synchronization = if !list.current {
        match source_db(db, list.source_id) {
            Ok(source)
                if list.synchronization == TodoSynchronization::Pending
                    && source.connection_state == TodoConnectionState::Live
                    && source.snapshot.durability != TodoDurability::Committed
                    && list.source_instance_id == source.snapshot.source_instance_id
                    && list.branch_id == source.snapshot.branch_id
                    && list.generation_id == source.snapshot.generation_id =>
            {
                TodoSynchronization::Pending
            }
            Ok(_) | Err(WorkflowError::NotFound) => TodoSynchronization::Offline,
            Err(error) => return Err(error),
        }
    } else {
        match source_db(db, list.source_id) {
            Ok(source) => match source.connection_state {
                TodoConnectionState::Offline => TodoSynchronization::Offline,
                TodoConnectionState::Stale => TodoSynchronization::Stale,
                TodoConnectionState::Live
                    if source.snapshot.durability != TodoDurability::Committed =>
                {
                    TodoSynchronization::Pending
                }
                TodoConnectionState::Live => TodoSynchronization::Live,
            },
            Err(WorkflowError::NotFound) => TodoSynchronization::Offline,
            Err(error) => return Err(error),
        }
    };
    Ok(list)
}
pub fn lists(path: &Path, project: Uuid) -> Result<TodoLists> {
    let db = connect(path)?;
    project_binding::project_db(&db, project).map_err(|e| conflict(e.to_string()))?;
    let rows = db
        .prepare("SELECT snapshot FROM todo_lists WHERE project_id=?1 ORDER BY rowid")?
        .query_map([project.to_string()], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(TodoLists {
        lists: rows
            .iter()
            .map(|raw| visible_list(&db, decode(raw)?))
            .collect::<Result<_>>()?,
    })
}
pub fn history(
    path: &Path,
    project: Uuid,
    list: Uuid,
    query: TodoHistoryQuery,
) -> Result<TodoHistory> {
    let limit = query.limit.unwrap_or(50);
    if limit == 0 || limit > 100 {
        return Err(invalid("Todo history limit must be 1..=100 (default 50)"));
    }
    let cursor = query.cursor.unwrap_or(0);
    if cursor > i64::MAX as u64 {
        return Err(invalid(
            "Todo history cursor exceeds supported event identity",
        ));
    }
    let db = connect(path)?;
    list_db(&db, project, list)?;
    let mut events = db.prepare("SELECT snapshot FROM todo_history WHERE project_id=?1 AND list_id=?2 AND id>?3 ORDER BY id LIMIT ?4")?
        .query_map(params![project.to_string(),list.to_string(),cursor,limit + 1],|r|r.get::<_,String>(0))?
        .map(|r|decode(&r?)).collect::<Result<Vec<TodoHistoryEvent>>>()?;
    let more = events.len() > limit;
    if more {
        events.pop();
    }
    let next_cursor = more.then(|| events.last().unwrap().id);
    Ok(TodoHistory {
        events,
        next_cursor,
    })
}
pub fn transitions(path: &Path, project: Uuid, list: Uuid) -> Result<TodoTransitions> {
    let db = connect(path)?;
    list_db(&db, project, list)?;
    let transitions = db.prepare("SELECT snapshot FROM todo_transitions WHERE project_id=?1 AND list_id=?2 ORDER BY rowid")?
        .query_map(params![project.to_string(),list.to_string()],|r|r.get::<_,String>(0))?
        .map(|r|decode(&r?)).collect::<Result<_>>()?;
    Ok(TodoTransitions { transitions })
}
fn transition_guard(db: &Connection, transition: &TodoTransition) -> Result<()> {
    let source = source_db(db, transition.source_id)?;
    if source.connection_state != TodoConnectionState::Live {
        return Err(conflict("Native source lease is not live"));
    }
    let binding = binding_db(db, transition.project_id, transition.binding_id)?;
    binding_ready(db, &binding, &source)?;
    if binding.capability != TodoCapability::Edit {
        return Err(conflict("Explicit edit capability is required"));
    }
    let list = list_db(db, transition.project_id, transition.list_id)?;
    if !list.current || list.identity_ambiguous {
        return Err(conflict(
            "Native list is historical or has ambiguous identity",
        ));
    }
    let request = &transition.request;
    let snapshot = &source.snapshot;
    if snapshot.durability != TodoDurability::Committed || snapshot.error.is_some() {
        return Err(conflict("Native snapshot is not committed and writable"));
    }
    if list.source_instance_id != request.source_instance_id
        || list.branch_id != request.branch_id
        || list.generation_id != request.generation_id
        || list.native_revision != request.expected_revision
        || snapshot.source_instance_id != request.source_instance_id
        || snapshot.session_id != request.session_id
        || snapshot.branch_id != request.branch_id
        || snapshot.generation_id != request.generation_id
        || snapshot.revision != request.expected_revision
    {
        return Err(conflict(
            "Native source instance, branch, generation or revision changed; refresh the operation guards",
        ));
    }
    if managed_owner(db, &source)?.is_some_and(|owner| owner.project_id != transition.project_id) {
        return Err(conflict(
            "Native source belongs to another executor-managed project",
        ));
    }
    Ok(())
}
pub fn transition(
    path: &Path,
    project: Uuid,
    list: Uuid,
    input: CreateTodoTransition,
) -> Result<TodoTransition> {
    if input.operation_id.is_nil() {
        return Err(invalid("operation_id must be a nonnil UUID"));
    }
    validate_operation(&input.operation)?;
    text(&input.expected_revision, 4096, "expected_revision", false)?;
    text(&input.expected_branch_id, 4096, "expected_branch_id", false)?;
    let request_json =
        encode(&serde_json::json!({"project_id":project,"list_id":list,"input":input}))?;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing: Option<(String, String)> = tx
        .query_row(
            "SELECT request_json,snapshot FROM todo_transitions WHERE operation_id=?1",
            [input.operation_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((request, raw)) = existing {
        if request != request_json {
            return Err(conflict(
                "Todo operation_id already identifies a different request",
            ));
        }
        return decode(&raw);
    }
    let list = list_db(&tx, project, list)?;
    let transition = TodoTransition {
        operation_id: input.operation_id,
        project_id: project,
        list_id: list.id,
        source_id: list.source_id,
        binding_id: list.binding_id,
        request: NativeTodoTransitionRequest {
            request_id: input.operation_id,
            source_instance_id: input.expected_source_instance_id,
            session_id: list.session_id.clone(),
            branch_id: input.expected_branch_id,
            generation_id: input.expected_generation_id,
            expected_revision: input.expected_revision,
            operation: input.operation,
        },
        outcome: TodoOutcome::Pending,
        reason: None,
        delivered: false,
        receipt: None,
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
    };
    transition_guard(&tx, &transition)?;
    if !source_transitions(&tx, list.source_id)?.is_empty() {
        return Err(conflict(
            "Native source already has an unresolved transition",
        ));
    }
    save_transition(&tx, &transition, Some(&request_json))?;
    event(
        &tx,
        &list,
        &source_db(&tx, list.source_id)?,
        "transition_requested",
        Some(&transition),
    )?;
    tx.commit()?;
    Ok(transition)
}
pub fn poll(path: &Path, source: Uuid, input: TodoSourceToken) -> Result<TodoCommands> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    authorize_token(&tx, source, &input.publication_token)?;
    let mut commands = Vec::new();
    if let Some(mut transition) = source_transitions(&tx, source)?
        .into_iter()
        .find(|t| t.outcome == TodoOutcome::Pending || t.delivered)
    {
        let guard = if transition.delivered {
            replay_guard(&tx, &transition)
        } else {
            transition_guard(&tx, &transition)
        };
        match guard {
            Ok(()) => {
                if !transition.delivered {
                    transition.delivered = true;
                    transition.updated_at_ms = now_ms();
                    save_transition(&tx, &transition, None)?;
                    event(
                        &tx,
                        &list_db(&tx, transition.project_id, transition.list_id)?,
                        &source_db(&tx, source)?,
                        "transition_delivered",
                        Some(&transition),
                    )?;
                }
                commands.push(transition.request);
            }
            Err(WorkflowError::Conflict(reason)) => {
                transition.outcome = if transition.delivered {
                    TodoOutcome::Uncertain
                } else {
                    TodoOutcome::Rejected
                };
                transition.reason = Some(reason);
                transition.updated_at_ms = now_ms();
                save_transition(&tx, &transition, None)?;
                event(
                    &tx,
                    &list_db(&tx, transition.project_id, transition.list_id)?,
                    &source_db(&tx, source)?,
                    "delivery_guard_failed",
                    Some(&transition),
                )?;
            }
            Err(error) => return Err(error),
        }
    }
    tx.commit()?;
    Ok(TodoCommands { commands })
}
pub fn receipt(path: &Path, id: Uuid, input: TodoReceiptInput) -> Result<TodoTransition> {
    validate_snapshot(&input.receipt.snapshot)?;
    if let Some(reason) = &input.receipt.reason {
        text(reason, 16384, "receipt reason", true)?;
    }
    if let Some(entry) = &input.receipt.accepted_source_entry_id {
        text(entry, 16384, "acceptedSourceEntryId", false)?;
    }
    if input.sequence == 0 {
        return Err(invalid("Receipt sequence starts at 1"));
    }
    if input.receipt.outcome == TodoOutcome::Pending {
        return Err(invalid("Native receipt outcome cannot be pending"));
    }
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    authorize_token(&tx, id, &input.publication_token)?;
    let raw: String = tx
        .query_row(
            "SELECT snapshot FROM todo_transitions WHERE operation_id=?1 AND source_id=?2",
            params![input.receipt.request_id.to_string(), id.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(WorkflowError::NotFound)?;
    let mut transition: TodoTransition = decode(&raw)?;
    if !transition.delivered {
        return Err(conflict(
            "Native receipt does not identify a delivered transition",
        ));
    }
    let mut source = source_db(&tx, id)?;
    let snapshot = &input.receipt.snapshot;
    if snapshot.source_instance_id != transition.request.source_instance_id
        || snapshot.session_id != transition.request.session_id
        || snapshot.source_instance_id != source.snapshot.source_instance_id
        || snapshot.session_id != source.snapshot.session_id
    {
        return Err(conflict(
            "Native receipt source instance/session does not own this transition",
        ));
    }
    let envelope = encode(
        &serde_json::json!({"kind":"receipt","sequence":input.sequence,"receipt":input.receipt}),
    )?;
    let duplicate = delivery(&tx, id, input.sequence, &envelope)?;
    if duplicate {
        return Ok(transition);
    }
    if input.sequence == source.sequence && snapshot != &source.snapshot {
        return Err(conflict(
            "Receipt sequence already identifies a different native snapshot",
        ));
    }
    if matches!(
        transition.outcome,
        TodoOutcome::Applied | TodoOutcome::Replayed | TodoOutcome::Rejected
    ) {
        if let Some(old) = &transition.receipt {
            // A later identical receipt still advances the source delivery fence below.
            let accepted_before =
                matches!(old.outcome, TodoOutcome::Applied | TodoOutcome::Replayed);
            let accepted_now = matches!(
                input.receipt.outcome,
                TodoOutcome::Applied | TodoOutcome::Replayed
            );
            if accepted_before != accepted_now
                || old.accepted_source_entry_id != input.receipt.accepted_source_entry_id
            {
                return Err(conflict(
                    "Native terminal receipt cannot be replaced with a contradictory outcome",
                ));
            }
        } else {
            return Err(conflict(
                "Locally rejected undelivered transition cannot accept a native result",
            ));
        }
    }
    let keep_terminal = matches!(
        transition.outcome,
        TodoOutcome::Applied | TodoOutcome::Replayed | TodoOutcome::Rejected
    ) && (input.sequence < source.sequence
        || snapshot.durability != TodoDurability::Committed);
    if !keep_terminal {
        transition.outcome = if matches!(
            input.receipt.outcome,
            TodoOutcome::Applied | TodoOutcome::Replayed
        ) && snapshot.durability != TodoDurability::Committed
        {
            TodoOutcome::Uncertain
        } else {
            input.receipt.outcome
        };
        transition.reason = if transition.outcome == TodoOutcome::Uncertain
            && input.receipt.outcome != TodoOutcome::Uncertain
        {
            Some(
                "Native effect reported without committed snapshot; awaiting committed receipt"
                    .into(),
            )
        } else {
            input.receipt.reason.clone()
        };
        transition.receipt = Some(input.receipt.clone());
    }
    transition.updated_at_ms = now_ms();
    save_transition(&tx, &transition, None)?;
    // A late receipt is always retained as evidence, never allowed to roll back the source fence.
    if input.sequence > source.sequence {
        let new_generation = source.snapshot.generation_id != input.receipt.snapshot.generation_id;
        source.sequence = input.sequence;
        source.snapshot = input.receipt.snapshot.clone();
        tx.execute(
            "UPDATE todo_sources SET snapshot=?2 WHERE id=?1",
            params![id.to_string(), encode(&source)?],
        )?;
        let closed: bool = tx.query_row(
            "SELECT closed FROM todo_sources WHERE id=?1",
            [id.to_string()],
            |r| r.get(0),
        )?;
        if !closed {
            project_snapshot(&tx, &source, "receipt_snapshot", new_generation)?;
        }
    }
    let mut evidence_transition = transition.clone();
    evidence_transition.receipt = Some(input.receipt.clone());
    let mut evidence_source = source.clone();
    evidence_source.sequence = input.sequence;
    evidence_source.snapshot = input.receipt.snapshot;
    event(
        &tx,
        &list_db(&tx, transition.project_id, transition.list_id)?,
        &evidence_source,
        "native_receipt",
        Some(&evidence_transition),
    )?;
    resolve_committed_receipts(&tx, &source)?;
    let raw: String = tx.query_row(
        "SELECT snapshot FROM todo_transitions WHERE operation_id=?1",
        [transition.operation_id.to_string()],
        |r| r.get(0),
    )?;
    transition = decode(&raw)?;
    tx.commit()?;
    Ok(transition)
}

fn delivery(db: &Connection, source: Uuid, sequence: u64, payload: &str) -> Result<bool> {
    let previous: Option<String> = db
        .query_row(
            "SELECT payload FROM todo_deliveries WHERE source_id=?1 AND sequence=?2",
            params![source.to_string(), sequence.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(previous) = previous {
        if previous != payload {
            return Err(conflict(
                "Native delivery sequence already identifies a different publication/receipt envelope",
            ));
        }
        return Ok(true);
    }
    db.execute(
        "INSERT INTO todo_deliveries(source_id,sequence,payload) VALUES(?1,?2,?3)",
        params![source.to_string(), sequence.to_string(), payload],
    )?;
    Ok(false)
}
fn resolve_committed_receipts(db: &Connection, source: &TodoSource) -> Result<()> {
    if source.snapshot.durability != TodoDurability::Committed {
        return Ok(());
    }
    for mut transition in source_transitions(db, source.id)? {
        let Some(receipt) = &transition.receipt else {
            continue;
        };
        if transition.outcome != TodoOutcome::Uncertain
            || !matches!(
                receipt.outcome,
                TodoOutcome::Applied | TodoOutcome::Replayed
            )
            || receipt.accepted_source_entry_id.is_none()
            || receipt.accepted_source_entry_id != source.snapshot.source_entry_id
            || receipt.snapshot.branch_id != source.snapshot.branch_id
            || receipt.snapshot.generation_id != source.snapshot.generation_id
        {
            continue;
        }
        transition.outcome = receipt.outcome;
        transition.reason = receipt.reason.clone();
        transition.updated_at_ms = now_ms();
        save_transition(db, &transition, None)?;
        event(
            db,
            &list_db(db, transition.project_id, transition.list_id)?,
            source,
            "receipt_committed",
            Some(&transition),
        )?;
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TodoExecutionProof {
    pub source_instance_id: Uuid,
    pub session_id: String,
    pub branch_id: String,
    pub generation_id: String,
    pub revision: String,
    pub source_entry_id: String,
}

fn execution_list(
    db: &Connection,
    task: &Task,
    proof: &TodoExecutionProof,
) -> Result<(TodoSource, TodoList)> {
    let ids = db
        .prepare(
            "SELECT id FROM todo_sources WHERE active=1 AND closed=0
        AND json_extract(snapshot,'$.snapshot.sourceInstanceId')=?1
        AND json_extract(snapshot,'$.snapshot.sessionId')=?2 LIMIT 2",
        )?
        .query_map(
            params![proof.source_instance_id.to_string(), proof.session_id],
            |row| row.get::<_, String>(0),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let [id] = ids.as_slice() else {
        return Err(conflict("Configured native plan has no unique live source"));
    };
    let source = source_db(
        db,
        Uuid::parse_str(id).map_err(|error| conflict(error.to_string()))?,
    )?;
    let snapshot = &source.snapshot;
    if source.connection_state != TodoConnectionState::Live
        || snapshot.durability != TodoDurability::Committed
        || snapshot.error.is_some()
        || !snapshot.present
        || snapshot.branch_id != proof.branch_id
        || snapshot.generation_id.as_deref() != Some(proof.generation_id.as_str())
        || snapshot.revision != proof.revision
        || snapshot.source_entry_id.as_deref() != Some(proof.source_entry_id.as_str())
    {
        return Err(conflict(
            "Configured native plan changed or is not durably acknowledged",
        ));
    }
    let owner = managed_owner(db, &source)?
        .ok_or_else(|| conflict("Configured plan lacks exact executor provenance"))?;
    if owner.project_id != task.project_id || owner.execution_id != task.id {
        return Err(conflict(
            "Configured native plan belongs to another execution",
        ));
    }
    let binding = active_binding(db, source.id)?
        .ok_or_else(|| conflict("Configured plan observation was explicitly unbound"))?;
    if binding.project_id != task.project_id
        || binding.workspace != witness(&ready(db, task.project_id)?)?
    {
        return Err(conflict("Configured plan workspace binding changed"));
    }
    let list = current_list(db, source.id)?
        .ok_or_else(|| conflict("Configured plan has no acknowledged current projection"))?;
    if list.task_id != owner.workflow.is_none().then_some(task.id)
        || list.workflow != owner.workflow
        || list.native_revision != proof.revision
        || list.branch_id != proof.branch_id
        || list.generation_id.as_deref() != Some(proof.generation_id.as_str())
        || list.identity_ambiguous
    {
        return Err(conflict(
            "Configured plan projection does not identify this execution",
        ));
    }
    Ok((source, list))
}

/// Attach configured work only after the managed root proves the exact native initialization.
/// This records assignment evidence; it neither changes a checklist status nor schedules work.
pub(crate) fn associate_configured_plan(
    path: &Path,
    task: &Task,
    proof: &TodoExecutionProof,
) -> Result<()> {
    let Some(TaskConfig::TodoList { phases }) = &task.task_config else {
        return Err(invalid(
            "Configured execution association requires a Todo list definition",
        ));
    };
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (source, mut list) = execution_list(&tx, task, proof)?;
    if list.phases.len() != phases.len() {
        return Err(conflict(
            "Native initialization does not match the complete authored phases",
        ));
    }
    let mut changed = false;
    let mut first_item = true;
    for (phase, definition) in list.phases.iter_mut().zip(phases) {
        if phase.title != definition.title || phase.items.len() != definition.items.len() {
            return Err(conflict(
                "Native initialization does not match the complete authored items",
            ));
        }
        for (item, definition) in phase.items.iter_mut().zip(&definition.items) {
            if item.content != definition.content || definition.id.is_nil() {
                return Err(conflict(
                    "Native initialization cannot be linked by guessed item identity",
                ));
            }
            if item.status != TodoStatus::Pending
                && !(first_item && item.status == TodoStatus::InProgress)
            {
                return Err(conflict(
                    "Native initialization cannot acknowledge work already completed, blocked, or out of order",
                ));
            }
            first_item = false;
            match (&item.execution, &definition.execution) {
                (None, None) => {}
                (Some(link), Some(assignment))
                    if link.definition_item_id == definition.id
                        && &link.assignment == assignment => {}
                (None, Some(assignment)) => {
                    assignment
                        .validate()
                        .map_err(|error| invalid(error.to_string()))?;
                    item.execution = Some(TodoExecutionLink {
                        definition_item_id: definition.id,
                        assignment: assignment.clone(),
                    });
                    changed = true;
                }
                _ => {
                    return Err(conflict(
                        "Canonical item already has a different execution assignment",
                    ));
                }
            }
        }
    }
    if changed {
        save_list(&tx, &list)?;
        event(&tx, &list, &source, "execution_associated", None)?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn verify_configured_item(
    path: &Path,
    task: &Task,
    proof: &TodoExecutionProof,
    definition: &crate::types::TodoItemDefinition,
) -> Result<()> {
    let Some(TaskConfig::TodoList { phases }) = &task.task_config else {
        return Err(invalid("Configured item requires its authored Todo list"));
    };
    let index = phases
        .iter()
        .flat_map(|phase| &phase.items)
        .position(|item| item == definition)
        .ok_or_else(|| conflict("Configured item is not part of this authored plan"))?;
    let mut db = connect(path)?;
    let tx = db.transaction()?;
    let (_, list) = execution_list(&tx, task, proof)?;
    if list.phases.len() != phases.len() {
        return Err(conflict(
            "Configured native plan phases changed during execution",
        ));
    }
    let mut position = 0;
    for (phase, authored) in list.phases.iter().zip(phases) {
        if phase.title != authored.title || phase.items.len() != authored.items.len() {
            return Err(conflict(
                "Configured native plan items changed during execution",
            ));
        }
        for (item, authored) in phase.items.iter().zip(&authored.items) {
            let assignment_matches = match (&item.execution, &authored.execution) {
                (None, None) => true,
                (Some(link), Some(assignment)) => {
                    link.definition_item_id == authored.id && &link.assignment == assignment
                }
                _ => false,
            };
            if item.content != authored.content || !assignment_matches {
                return Err(conflict(
                    "Configured item lost its exact authored identity or assignment",
                ));
            }
            let ordered = if position <= index {
                item.status == TodoStatus::Completed
            } else {
                item.status == TodoStatus::Pending
                    || (position == index + 1 && item.status == TodoStatus::InProgress)
            };
            if !ordered {
                return Err(conflict(format!(
                    "Configured native item {} is {:?}; every item through the current step must be completed, and later work cannot be skipped or completed early",
                    item.content, item.status
                )));
            }
            position += 1;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Executor-only proof from the private root-ready receipt, not caller-supplied task identity.
/// This records todo provenance without enabling human-input/question permissions.
pub(crate) fn bind_managed_session(
    path: &Path,
    session_id: &str,
    instance: Uuid,
    session_file: &str,
    task: &crate::types::Task,
) -> Result<bool> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(raw): Option<String> = tx.query_row("SELECT snapshot FROM question_sessions WHERE instance_id=?1 AND session_id=?2 AND active=1 AND heartbeat_ms>=?3",
        params![instance.to_string(),session_id,now_ms().saturating_sub(SOURCE_LEASE_MS)],|r|r.get(0)).optional()? else {
        return Ok(false);
    };
    let session: crate::questions::QuestionSession = decode(&raw)?;
    let project = ready(&tx, task.project_id)?;
    let workspace = witness(&project)?;
    if session.session_file.as_deref() != Some(session_file)
        || session.cwd != workspace.cwd
        || !Path::new(session_file).is_absolute()
        || task.space_id.as_deref() != Some(workspace.workspace_id.as_str())
    {
        return Err(conflict(
            "Root-ready OMP session file/cwd/workspace does not match the managed execution",
        ));
    }
    let changed = tx.execute("UPDATE project_session_provenance SET session_id=?3,instance_id=?4
        WHERE project_id=?1 AND task_id=?2 AND active=1 AND endpoint=?5 AND incarnation=?6 AND workspace_id=?7",
        params![task.project_id.to_string(),task.id.to_string(),session_id,instance.to_string(),
        workspace.endpoint,workspace.server_incarnation,workspace.workspace_id])?;
    if changed != 1 {
        return Err(conflict(
            "Trusted active executor provenance is required for native todo association",
        ));
    }
    // Transfer this proven retained slot's active association, not its earlier
    // plans/history or unrelated sessions. The executor serializes slot access.
    tx.execute("UPDATE project_session_provenance SET active=0
        WHERE project_id=?1 AND task_id<>?2 AND session_id=?3 AND instance_id=?4 AND active=1
        AND slot_key=(SELECT slot_key FROM project_session_provenance WHERE project_id=?1 AND task_id=?2)",
        params![task.project_id.to_string(),task.id.to_string(),session_id,instance.to_string()])?;
    // Sources may have enrolled before the executor consumed its root-ready receipt.
    let sources = tx.prepare("SELECT snapshot FROM todo_sources WHERE active=1 AND closed=0
        AND json_extract(snapshot,'$.question_instance_id')=?1 AND json_extract(snapshot,'$.snapshot.sessionId')=?2")?
        .query_map(params![instance.to_string(),session_id],|r|r.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;
    for raw in sources {
        let source: TodoSource = decode(&raw)?;
        if source_db(&tx, source.id)?.connection_state == TodoConnectionState::Live {
            managed_binding(&tx, &source)?;
            project_snapshot(&tx, &source, "executor_associated", false)?;
        }
    }
    tx.commit()?;
    Ok(true)
}

fn required_option<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}
fn optional_value<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}
fn native_outcome<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<TodoOutcome, D::Error> {
    let outcome = TodoOutcome::deserialize(deserializer)?;
    if outcome == TodoOutcome::Pending {
        return Err(serde::de::Error::custom(
            "Native receipts cannot have a pending outcome",
        ));
    }
    Ok(outcome)
}
#[cfg(feature = "openapi")]
fn native_outcome_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"string","enum":["applied","replayed","rejected","uncertain"]})
}
fn replay_guard(db: &Connection, transition: &TodoTransition) -> Result<()> {
    let source = source_db(db, transition.source_id)?;
    let binding = binding_db(db, transition.project_id, transition.binding_id)?;
    binding_ready(db, &binding, &source)?;
    if binding.capability != TodoCapability::Edit
        || source.connection_state != TodoConnectionState::Live
        || source.snapshot.durability != TodoDurability::Committed
    {
        return Err(conflict(
            "Exact native replay requires a live committed source and active edit capability",
        ));
    }
    let request = &transition.request;
    let receipt_generation = transition
        .receipt
        .as_ref()
        .filter(|receipt| {
            matches!(
                receipt.outcome,
                TodoOutcome::Applied | TodoOutcome::Replayed | TodoOutcome::Uncertain
            ) && receipt.snapshot.branch_id == request.branch_id
        })
        .map(|receipt| &receipt.snapshot.generation_id);
    if source.snapshot.source_instance_id != request.source_instance_id
        || source.snapshot.session_id != request.session_id
        || source.snapshot.branch_id != request.branch_id
        || (source.snapshot.generation_id != request.generation_id
            && receipt_generation != Some(&source.snapshot.generation_id))
    {
        return Err(conflict(
            "Native replay cannot move to another instance, branch or unproved generation",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store, types::DEFAULT_PROJECT_ID};

    fn fixture() -> (tempfile::TempDir, std::path::PathBuf, TodoPublication) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("todos.sqlite3");
        store::test_initialize(&path).unwrap();
        let input = TodoPublication {
            source_id: Uuid::new_v4(),
            publication_token: "a".repeat(64),
            sequence: 1,
            cwd: directory.path().to_string_lossy().into_owned(),
            title: "Disposable native list".into(),
            question_instance_id: None,
            snapshot: NativeTodoSnapshot {
                protocol_version: 1,
                source_instance_id: Uuid::new_v4(),
                session_id: "native-session".into(),
                session_file: Some(
                    directory
                        .path()
                        .join("native.jsonl")
                        .to_string_lossy()
                        .into_owned(),
                ),
                branch_id: "branch".into(),
                revision: "revision-1".into(),
                generation_id: Some("generation-1".into()),
                source_entry_id: Some("entry-1".into()),
                present: true,
                durability: TodoDurability::Committed,
                error: None,
                phases: vec![
                    NativeTodoPhase {
                        name: "Build".into(),
                        tasks: vec![
                            NativeTodoItem {
                                content: "First task\nfull text".into(),
                                status: TodoStatus::Pending,
                                blocker: None,
                            },
                            NativeTodoItem {
                                content: "Abandoned work".into(),
                                status: TodoStatus::Abandoned,
                                blocker: Some("Native reason".into()),
                            },
                        ],
                    },
                    NativeTodoPhase {
                        name: "Empty phase".into(),
                        tasks: vec![],
                    },
                ],
            },
        };
        (directory, path, input)
    }
    fn accept(path: &Path, input: &TodoPublication, capability: TodoCapability) -> TodoBinding {
        bind(
            path,
            DEFAULT_PROJECT_ID,
            BindTodoSource {
                source_id: input.source_id,
                expected_source_sequence: input.sequence,
                expected_workspace_revision: 1,
                expected_revision: None,
                capability,
                operation_id: Uuid::new_v4(),
            },
        )
        .unwrap()
    }
    fn current(path: &Path) -> TodoList {
        lists(path, DEFAULT_PROJECT_ID)
            .unwrap()
            .lists
            .into_iter()
            .find(|list| list.current)
            .unwrap()
    }
    fn command(list: &TodoList) -> CreateTodoTransition {
        CreateTodoTransition {
            operation_id: Uuid::new_v4(),
            expected_revision: list.native_revision.clone(),
            expected_source_instance_id: list.source_instance_id,
            expected_branch_id: list.branch_id.clone(),
            expected_generation_id: list.generation_id.clone(),
            operation: NativeTodoOperation {
                op: TodoOp::Done,
                list: None,
                task: Some("First task\nfull text".into()),
                phase: None,
                items: None,
                reason: None,
            },
        }
    }
    fn token(input: &TodoPublication) -> TodoSourceToken {
        TodoSourceToken {
            publication_token: input.publication_token.clone(),
        }
    }

    #[test]
    fn enrollment_ownership_sequence_recovery_and_terminal_closure() {
        let (_dir, path, mut input) = fixture();
        assert_eq!(publish(&path, input.clone()).unwrap().project_id, None);
        assert!(lists(&path, DEFAULT_PROJECT_ID).unwrap().lists.is_empty());
        let mut impostor = input.clone();
        impostor.publication_token = "b".repeat(64);
        assert!(matches!(
            publish(&path, impostor),
            Err(WorkflowError::Conflict(_))
        ));
        let mut alias = input.clone();
        alias.source_id = Uuid::new_v4();
        assert!(matches!(
            publish(&path, alias.clone()),
            Err(WorkflowError::Conflict(_))
        ));
        let mut altered = input.clone();
        altered.snapshot.phases[0].tasks[0].status = TodoStatus::Completed;
        assert!(matches!(
            publish(&path, altered),
            Err(WorkflowError::Conflict(_))
        ));
        let first = input.clone();
        input.sequence = 2;
        input.snapshot.revision = "revision-2".into();
        publish(&path, input.clone()).unwrap();
        assert_eq!(publish(&path, first).unwrap().sequence, 2);
        recover(&path).unwrap();
        assert_eq!(
            sources(&path).unwrap().sources[0].connection_state,
            TodoConnectionState::Offline
        );
        assert_eq!(
            publish(&path, input.clone()).unwrap().connection_state,
            TodoConnectionState::Live
        );
        close(&path, input.source_id, token(&input)).unwrap();
        assert!(matches!(
            publish(&path, input),
            Err(WorkflowError::Conflict(_))
        ));
        // Returning to the same native session enrolls a new source only after terminal close.
        alias.publication_token = "c".repeat(64);
        assert_eq!(
            publish(&path, alias).unwrap().connection_state,
            TodoConnectionState::Live
        );
    }

    #[test]
    fn identities_full_states_empty_phases_and_pending_are_not_optimistic() {
        let (_dir, path, mut input) = fixture();
        publish(&path, input.clone()).unwrap();
        accept(&path, &input, TodoCapability::Edit);
        let first = current(&path);
        assert!(first.phases[1].items.is_empty());
        assert_eq!(
            (
                first.phases[0].closed,
                first.phases[0].completed,
                first.phases[0].abandoned,
                first.phases[0].total
            ),
            (1, 0, 1, 2)
        );
        let item = first.phases[0].items[0].id;
        let phase = first.phases[0].id;
        input.sequence += 1;
        input.snapshot.revision = "pending-revision".into();
        input.snapshot.durability = TodoDurability::Pending;
        input.snapshot.phases[0].tasks[0].status = TodoStatus::Completed;
        publish(&path, input.clone()).unwrap();
        let pending = current(&path);
        assert_eq!(pending.native_revision, first.native_revision);
        assert_eq!(pending.phases[0].items[0].status, TodoStatus::Pending);
        assert_eq!(pending.synchronization, TodoSynchronization::Pending);
        assert!(transition(&path, DEFAULT_PROJECT_ID, first.id, command(&first)).is_err());
        input.sequence += 1;
        input.snapshot.revision = "committed-revision".into();
        input.snapshot.durability = TodoDurability::Committed;
        input.snapshot.phases.swap(0, 1);
        publish(&path, input.clone()).unwrap();
        let committed = current(&path);
        assert_eq!(committed.id, first.id);
        assert_eq!(committed.phases[1].id, phase);
        assert_eq!(committed.phases[1].items[0].id, item);
        assert_eq!(
            (
                committed.phases[1].closed,
                committed.phases[1].completed,
                committed.phases[1].abandoned
            ),
            (2, 1, 1)
        );
        let events = history(
            &path,
            DEFAULT_PROJECT_ID,
            first.id,
            TodoHistoryQuery::default(),
        )
        .unwrap()
        .events;
        assert!(
            events
                .iter()
                .any(|e| e.snapshot.durability == TodoDurability::Pending
                    && e.snapshot.phases[0].tasks[0].status == TodoStatus::Completed
                    && e.projection.phases[0].items[0].status == TodoStatus::Pending)
        );
        // Removing and later re-adding a label is a new identity, never resurrected from history.
        input.sequence += 1;
        input.snapshot.revision = "removed".into();
        input.snapshot.phases[1].tasks.remove(0);
        publish(&path, input.clone()).unwrap();
        input.sequence += 1;
        input.snapshot.revision = "readded".into();
        input.snapshot.phases[1].tasks.push(NativeTodoItem {
            content: "First task\nfull text".into(),
            status: TodoStatus::Pending,
            blocker: None,
        });
        publish(&path, input).unwrap();
        assert_ne!(current(&path).phases[1].items[1].id, item);
    }

    #[test]
    fn bindings_are_explicit_revision_guarded_and_cross_project_safe() {
        let (_dir, path, input) = fixture();
        publish(&path, input.clone()).unwrap();
        let binding = accept(&path, &input, TodoCapability::Observe);
        let list = current(&path);
        assert!(transition(&path, DEFAULT_PROJECT_ID, list.id, command(&list)).is_err());
        let other = store::test_create_project(&path, "Other disposable project".into()).unwrap();
        assert!(
            bind(
                &path,
                other.id,
                BindTodoSource {
                    source_id: input.source_id,
                    expected_source_sequence: 1,
                    expected_workspace_revision: 1,
                    expected_revision: None,
                    capability: TodoCapability::Edit,
                    operation_id: Uuid::new_v4()
                }
            )
            .is_err()
        );
        let update = BindTodoSource {
            source_id: input.source_id,
            expected_source_sequence: 1,
            expected_workspace_revision: 1,
            expected_revision: Some(binding.revision),
            capability: TodoCapability::Edit,
            operation_id: Uuid::new_v4(),
        };
        let edited = bind(&path, DEFAULT_PROJECT_ID, update.clone()).unwrap();
        assert_eq!(bind(&path, DEFAULT_PROJECT_ID, update).unwrap(), edited);
        let op = command(&list);
        let request = transition(&path, DEFAULT_PROJECT_ID, list.id, op.clone()).unwrap();
        assert_eq!(request.outcome, TodoOutcome::Pending);
        assert_eq!(
            transition(&path, DEFAULT_PROJECT_ID, list.id, op.clone()).unwrap(),
            request
        );
        let mut changed = op;
        changed.operation.op = TodoOp::Start;
        assert!(transition(&path, DEFAULT_PROJECT_ID, list.id, changed).is_err());
        assert!(transitions(&path, other.id, list.id).is_err());
        assert_eq!(
            current(&path).phases[0].items[0].status,
            TodoStatus::Pending
        );
        let delivered = poll(&path, input.source_id, token(&input))
            .unwrap()
            .commands;
        assert_eq!(delivered, vec![request.request.clone()]);
        assert_eq!(
            poll(&path, input.source_id, token(&input))
                .unwrap()
                .commands,
            delivered
        );
        let inactive = unbind(
            &path,
            DEFAULT_PROJECT_ID,
            binding.id,
            UnbindTodoSource {
                expected_revision: edited.revision,
                operation_id: Uuid::new_v4(),
            },
        )
        .unwrap();
        assert!(!inactive.active);
        assert!(
            poll(&path, input.source_id, token(&input))
                .unwrap()
                .commands
                .is_empty()
        );
        assert_eq!(
            transitions(&path, DEFAULT_PROJECT_ID, list.id)
                .unwrap()
                .transitions[0]
                .outcome,
            TodoOutcome::Uncertain
        );
        assert!(require_no_pending_db(&connect(&path).unwrap(), DEFAULT_PROJECT_ID).is_err());
        assert!(store::delete_project(&path, DEFAULT_PROJECT_ID).is_err());
    }

    #[test]
    fn delivery_rechecks_revision_and_never_reroutes_undelivered_intent() {
        let (_dir, path, mut input) = fixture();
        publish(&path, input.clone()).unwrap();
        accept(&path, &input, TodoCapability::Edit);
        let list = current(&path);
        let created = transition(&path, DEFAULT_PROJECT_ID, list.id, command(&list)).unwrap();
        input.sequence += 1;
        input.snapshot.revision = "manual-edit".into();
        input.snapshot.phases[0].tasks[0].status = TodoStatus::Blocked;
        publish(&path, input.clone()).unwrap();
        assert!(
            poll(&path, input.source_id, token(&input))
                .unwrap()
                .commands
                .is_empty()
        );
        let rejected = transitions(&path, DEFAULT_PROJECT_ID, list.id)
            .unwrap()
            .transitions
            .remove(0);
        assert_eq!(rejected.operation_id, created.operation_id);
        assert_eq!(rejected.outcome, TodoOutcome::Rejected);
        assert!(!rejected.delivered);
    }

    #[test]
    fn receipts_are_atomic_ordered_and_pending_acknowledgement_remains_uncertain() {
        let (_dir, path, mut input) = fixture();
        publish(&path, input.clone()).unwrap();
        accept(&path, &input, TodoCapability::Edit);
        let list = current(&path);
        let transition = transition(&path, DEFAULT_PROJECT_ID, list.id, command(&list)).unwrap();
        poll(&path, input.source_id, token(&input)).unwrap();
        let mut applied = input.snapshot.clone();
        applied.revision = "native-applied".into();
        applied.source_entry_id = Some("accepted-entry".into());
        applied.phases[0].tasks[0].status = TodoStatus::Completed;
        applied.durability = TodoDurability::Pending;
        let pending_receipt = TodoReceiptInput {
            publication_token: input.publication_token.clone(),
            sequence: 2,
            receipt: NativeTodoTransitionReceipt {
                request_id: transition.operation_id,
                outcome: TodoOutcome::Applied,
                reason: None,
                accepted_source_entry_id: Some("accepted-entry".into()),
                snapshot: applied.clone(),
            },
        };
        let uncertain = receipt(&path, input.source_id, pending_receipt).unwrap();
        assert_eq!(uncertain.outcome, TodoOutcome::Uncertain);
        assert_eq!(
            current(&path).phases[0].items[0].status,
            TodoStatus::Pending
        );
        input.sequence = 3;
        input.snapshot = applied.clone();
        input.snapshot.durability = TodoDurability::Committed;
        input.snapshot.revision = "native-committed".into();
        publish(&path, input.clone()).unwrap();
        assert_eq!(
            transitions(&path, DEFAULT_PROJECT_ID, list.id)
                .unwrap()
                .transitions[0]
                .outcome,
            TodoOutcome::Applied
        );
        assert_eq!(
            current(&path).phases[0].items[0].status,
            TodoStatus::Completed
        );
        // A distinct late pending receipt records evidence, not a rollback of committed state/outcome.
        let late = TodoReceiptInput {
            publication_token: input.publication_token.clone(),
            sequence: 4,
            receipt: NativeTodoTransitionReceipt {
                request_id: transition.operation_id,
                outcome: TodoOutcome::Replayed,
                reason: None,
                accepted_source_entry_id: Some("accepted-entry".into()),
                snapshot: applied,
            },
        };
        assert_eq!(
            receipt(&path, input.source_id, late).unwrap().outcome,
            TodoOutcome::Applied
        );
        assert_eq!(current(&path).native_revision, "native-committed");
    }

    #[test]
    fn late_receipt_keeps_newer_source_projection_and_duplicate_envelope_is_immutable() {
        let (_dir, path, mut input) = fixture();
        publish(&path, input.clone()).unwrap();
        accept(&path, &input, TodoCapability::Edit);
        let list = current(&path);
        let created = transition(&path, DEFAULT_PROJECT_ID, list.id, command(&list)).unwrap();
        poll(&path, input.source_id, token(&input)).unwrap();
        let mut acknowledged = input.snapshot.clone();
        acknowledged.revision = "receipt-revision".into();
        acknowledged.source_entry_id = Some("receipt-entry".into());
        acknowledged.phases[0].tasks[0].status = TodoStatus::Completed;
        input.sequence = 3;
        input.snapshot.revision = "later-manual".into();
        input.snapshot.phases[0].tasks[0].status = TodoStatus::Blocked;
        publish(&path, input.clone()).unwrap();
        let ack = TodoReceiptInput {
            publication_token: input.publication_token.clone(),
            sequence: 2,
            receipt: NativeTodoTransitionReceipt {
                request_id: created.operation_id,
                outcome: TodoOutcome::Applied,
                reason: None,
                accepted_source_entry_id: Some("receipt-entry".into()),
                snapshot: acknowledged,
            },
        };
        let recorded = receipt(&path, input.source_id, ack.clone()).unwrap();
        assert_eq!(
            receipt(&path, input.source_id, ack.clone()).unwrap(),
            recorded
        );
        assert_eq!(current(&path).native_revision, "later-manual");
        assert_eq!(sources(&path).unwrap().sources[0].sequence, 3);
        let mut changed = ack;
        changed.receipt.reason = Some("different payload".into());
        assert!(receipt(&path, input.source_id, changed).is_err());
        let page = history(
            &path,
            DEFAULT_PROJECT_ID,
            list.id,
            TodoHistoryQuery {
                limit: Some(1),
                cursor: None,
            },
        )
        .unwrap();
        let next = history(
            &path,
            DEFAULT_PROJECT_ID,
            list.id,
            TodoHistoryQuery {
                limit: Some(100),
                cursor: page.next_cursor,
            },
        )
        .unwrap();
        assert!(next.events.iter().all(|event| event.id > page.events[0].id));
        assert!(
            next.events
                .iter()
                .any(|event| event.kind == "native_receipt"
                    && event.snapshot.revision == "receipt-revision")
        );
    }

    #[test]
    fn absence_generation_retirement_ambiguity_and_pending_history_remain_distinct() {
        let (_dir, path, mut input) = fixture();
        input.snapshot.present = false;
        input.snapshot.phases.clear();
        input.snapshot.generation_id = None;
        input.snapshot.source_entry_id = None;
        publish(&path, input.clone()).unwrap();
        accept(&path, &input, TodoCapability::Edit);
        let absent = current(&path);
        assert!(!absent.present);
        let mut init = command(&absent);
        init.operation = NativeTodoOperation {
            op: TodoOp::Init,
            list: None,
            task: None,
            phase: Some("Native phase".into()),
            items: Some(vec!["native item".into()]),
            reason: None,
        };
        transition(&path, DEFAULT_PROJECT_ID, absent.id, init).unwrap();
        input.sequence += 1;
        input.snapshot.present = true;
        input.snapshot.generation_id = Some("new-generation".into());
        input.snapshot.revision = "initializing".into();
        input.snapshot.durability = TodoDurability::Pending;
        input.snapshot.phases = vec![NativeTodoPhase {
            name: "empty".into(),
            tasks: vec![],
        }];
        publish(&path, input.clone()).unwrap();
        let all = lists(&path, DEFAULT_PROJECT_ID).unwrap().lists;
        assert!(all.iter().all(|list| !list.current));
        let pending_list = all.iter().find(|list| list.present).unwrap();
        assert_eq!(pending_list.synchronization, TodoSynchronization::Pending);
        assert_eq!(
            history(
                &path,
                DEFAULT_PROJECT_ID,
                pending_list.id,
                TodoHistoryQuery::default()
            )
            .unwrap()
            .events[0]
                .snapshot
                .durability,
            TodoDurability::Pending
        );
        publish(&path, input.clone()).unwrap();
        assert_eq!(
            lists(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .lists
                .iter()
                .map(|list| list.id)
                .collect::<Vec<_>>(),
            all.iter().map(|list| list.id).collect::<Vec<_>>(),
            "an identical pending heartbeat cannot create another plan identity"
        );
        input.sequence += 1;
        input.snapshot.durability = TodoDurability::Committed;
        input.snapshot.revision = "initialized".into();
        input.snapshot.phases[0].tasks = vec![
            NativeTodoItem {
                content: "duplicate".into(),
                status: TodoStatus::Pending,
                blocker: None
            };
            2
        ];
        publish(&path, input.clone()).unwrap();
        let ambiguous = current(&path);
        assert!(ambiguous.present && ambiguous.identity_ambiguous);
        assert_ne!(ambiguous.id, absent.id);
        assert_eq!(
            ambiguous.id, pending_list.id,
            "persistence acknowledgement preserves the pending generation identity"
        );
        assert!(transition(&path, DEFAULT_PROJECT_ID, ambiguous.id, command(&ambiguous)).is_err());
    }

    #[test]
    fn restart_preserves_delivered_uncertainty_and_replays_only_exact_authority() {
        let (_dir, path, input) = fixture();
        publish(&path, input.clone()).unwrap();
        accept(&path, &input, TodoCapability::Edit);
        let list = current(&path);
        let requested = transition(&path, DEFAULT_PROJECT_ID, list.id, command(&list)).unwrap();
        poll(&path, input.source_id, token(&input)).unwrap();
        recover(&path).unwrap();
        assert_eq!(
            transitions(&path, DEFAULT_PROJECT_ID, list.id)
                .unwrap()
                .transitions[0]
                .outcome,
            TodoOutcome::Uncertain
        );
        assert!(
            poll(&path, input.source_id, token(&input))
                .unwrap()
                .commands
                .is_empty()
        );
        publish(&path, input.clone()).unwrap();
        assert_eq!(
            poll(&path, input.source_id, token(&input))
                .unwrap()
                .commands,
            vec![requested.request]
        );
        close(&path, input.source_id, token(&input)).unwrap();
        let mut alias = input;
        alias.source_id = Uuid::new_v4();
        assert!(publish(&path, alias).is_err());
    }

    #[test]
    fn managed_association_requires_exact_executor_proof_without_question_permissions() {
        let (_dir, path, mut input) = fixture();
        let instance = Uuid::new_v4();
        input.question_instance_id = Some(instance);
        crate::questions::register_session(
            &path,
            crate::questions::QuestionSessionInput {
                session_id: input.snapshot.session_id.clone(),
                instance_id: instance,
                title: input.title.clone(),
                cwd: input.cwd.clone(),
                session_file: input.snapshot.session_file.clone(),
            },
        )
        .unwrap();
        let task = store::create_in(
            &path,
            DEFAULT_PROJECT_ID,
            serde_json::from_value(serde_json::json!({"title":"Disposable managed task"})).unwrap(),
        )
        .unwrap();
        publish(&path, input.clone()).unwrap();
        assert!(lists(&path, DEFAULT_PROJECT_ID).unwrap().lists.is_empty());
        let session_file = input.snapshot.session_file.as_deref().unwrap();
        assert!(
            bind_managed_session(
                &path,
                &input.snapshot.session_id,
                instance,
                session_file,
                &task
            )
            .is_err()
        );
        let project = project_binding::project(&path, DEFAULT_PROJECT_ID).unwrap();
        project_binding::record_session(&path, &project, &task).unwrap();
        assert_eq!(
            bind_managed_session(
                &path,
                &input.snapshot.session_id,
                Uuid::new_v4(),
                session_file,
                &task
            )
            .unwrap(),
            false
        );
        assert!(
            bind_managed_session(
                &path,
                &input.snapshot.session_id,
                instance,
                "/wrong/file",
                &task
            )
            .is_err()
        );
        bind_managed_session(
            &path,
            &input.snapshot.session_id,
            instance,
            session_file,
            &task,
        )
        .unwrap();
        assert_eq!(
            current(&path).task_id,
            None,
            "enrollment must not claim a preexisting unowned generation"
        );
        input.sequence += 1;
        input.snapshot.generation_id = Some("first-task-generation".into());
        input.snapshot.revision = "first-task-completed".into();
        input.snapshot.phases[0].tasks[0].status = TodoStatus::Completed;
        publish(&path, input.clone()).unwrap();
        assert_eq!(current(&path).task_id, Some(task.id));
        assert_eq!(
            bindings(&path, DEFAULT_PROJECT_ID).unwrap().bindings[0].capability,
            TodoCapability::Observe
        );
        let count: u64 = connect(&path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM question_bindings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        let original = current(&path);
        project_binding::release_task(&path, task.id).unwrap();
        let next = store::create_in(
            &path,
            DEFAULT_PROJECT_ID,
            serde_json::from_value(serde_json::json!({"title":"Next managed task"})).unwrap(),
        )
        .unwrap();
        project_binding::record_session(&path, &project, &next).unwrap();
        bind_managed_session(
            &path,
            &input.snapshot.session_id,
            instance,
            session_file,
            &next,
        )
        .unwrap();
        assert_eq!(
            current(&path).task_id,
            Some(task.id),
            "a new dispatch cannot retarget an existing native generation"
        );
        let retained = store::create_in(
            &path,
            DEFAULT_PROJECT_ID,
            serde_json::from_value(serde_json::json!({"title":"Retained-slot managed task"}))
                .unwrap(),
        )
        .unwrap();
        project_binding::record_session(&path, &project, &retained).unwrap();
        bind_managed_session(
            &path,
            &input.snapshot.session_id,
            instance,
            session_file,
            &retained,
        )
        .unwrap();
        input.sequence += 1;
        input.snapshot.generation_id = Some("next-run-generation".into());
        input.snapshot.revision = "next-run-revision".into();
        publish(&path, input.clone()).unwrap();
        let replacement = current(&path);
        assert_ne!(replacement.id, original.id);
        assert_eq!(
            replacement.task_id,
            Some(retained.id),
            "a new generation belongs to the exact current retained-slot execution"
        );
        assert_eq!(
            list_db(&connect(&path).unwrap(), DEFAULT_PROJECT_ID, original.id)
                .unwrap()
                .task_id,
            Some(task.id)
        );
        let historical = lists(&path, DEFAULT_PROJECT_ID)
            .unwrap()
            .lists
            .into_iter()
            .find(|list| list.id == original.id)
            .unwrap();
        assert!(!historical.current);
        assert_eq!(historical.phases[0].items[0].status, TodoStatus::Completed);
        assert_eq!(historical.task_id, Some(task.id));
        assert!(historical.workflow.is_none());
        input.sequence += 1;
        input.snapshot.branch_id = "reactivated-original-branch".into();
        input.snapshot.generation_id = original.generation_id.clone();
        input.snapshot.revision = "reactivated-original-revision".into();
        publish(&path, input.clone()).unwrap();
        assert_eq!(
            current(&path).task_id,
            Some(task.id),
            "branch activation cannot transfer an existing generation"
        );
        let binding = bindings(&path, DEFAULT_PROJECT_ID)
            .unwrap()
            .bindings
            .remove(0);
        let inactive = unbind(
            &path,
            DEFAULT_PROJECT_ID,
            binding.id,
            UnbindTodoSource {
                operation_id: Uuid::new_v4(),
                expected_revision: binding.revision,
            },
        )
        .unwrap();
        bind(
            &path,
            DEFAULT_PROJECT_ID,
            BindTodoSource {
                source_id: input.source_id,
                expected_source_sequence: input.sequence,
                expected_workspace_revision: 1,
                expected_revision: Some(inactive.revision),
                capability: TodoCapability::Observe,
                operation_id: Uuid::new_v4(),
            },
        )
        .unwrap();
        assert_eq!(
            current(&path).task_id,
            Some(task.id),
            "reaccepting a source cannot transfer its native generation"
        );
    }

    fn configured_fixture(
        workflow: bool,
    ) -> (tempfile::TempDir, std::path::PathBuf, TodoPublication, Task) {
        let (root, path, mut source) = fixture();
        source.snapshot.phases.truncate(1);
        source.snapshot.phases[0].tasks[1].status = TodoStatus::Pending;
        source.snapshot.phases[0].tasks[1].blocker = None;
        let input: crate::types::CreateTask = serde_json::from_value(serde_json::json!({
            "title":"Configured native work","model":"provider/model","task_kind":"standard",
            "task_config":{"type":"todo_list","phases":[{
                "id":Uuid::new_v4(),"title":"Build","items":[
                    {"id":Uuid::new_v4(),"content":"First task\nfull text","execution":{
                        "instructions":"  Preserve \u{0} exact instructions  ","agent":"reviewer","model":"provider/exact"
                    }},
                    {"id":Uuid::new_v4(),"content":"Abandoned work","execution":null}
                ]
            }]}
        })).unwrap();
        let task = if workflow {
            let flow = crate::workflow::create(&path,serde_json::from_value(serde_json::json!({
                "name":"Configured workflow","nodes":[{"id":"configured","title":"Configured","operation":{"type":"task","task":input},"metadata":{}}],
                "edges":[],"loops":[],"max_steps":10,"time_limit_seconds":60,"metadata":{}
            })).unwrap()).unwrap();
            let mut run = crate::workflow::start(
                &path,
                flow.id,
                crate::workflow::StartInput {
                    inputs: serde_json::json!({}),
                },
            )
            .unwrap();
            let (attempt, crate::workflow::Operation::Task { task: input }) =
                run.claim(true).unwrap().unwrap()
            else {
                panic!("configured task claim")
            };
            crate::workflow::save_run(&path, &run).unwrap();
            crate::workflow::native_task(DEFAULT_PROJECT_ID, input, attempt, &serde_json::json!({}))
        } else {
            store::create_in(&path, DEFAULT_PROJECT_ID, input).unwrap()
        };
        let instance = Uuid::new_v4();
        source.question_instance_id = Some(instance);
        crate::questions::register_session(
            &path,
            crate::questions::QuestionSessionInput {
                session_id: source.snapshot.session_id.clone(),
                instance_id: instance,
                title: source.title.clone(),
                cwd: source.cwd.clone(),
                session_file: source.snapshot.session_file.clone(),
            },
        )
        .unwrap();
        project_binding::record_session(
            &path,
            &project_binding::project(&path, DEFAULT_PROJECT_ID).unwrap(),
            &task,
        )
        .unwrap();
        bind_managed_session(
            &path,
            &source.snapshot.session_id,
            instance,
            source.snapshot.session_file.as_deref().unwrap(),
            &task,
        )
        .unwrap();
        publish(&path, source.clone()).unwrap();
        (root, path, source, task)
    }

    fn execution_proof(snapshot: &NativeTodoSnapshot) -> TodoExecutionProof {
        TodoExecutionProof {
            source_instance_id: snapshot.source_instance_id,
            session_id: snapshot.session_id.clone(),
            branch_id: snapshot.branch_id.clone(),
            generation_id: snapshot.generation_id.clone().unwrap(),
            revision: snapshot.revision.clone(),
            source_entry_id: snapshot.source_entry_id.clone().unwrap(),
        }
    }

    #[test]
    fn configured_links_follow_native_identity_and_require_actual_completion() {
        let (_root, path, mut source, task) = configured_fixture(false);
        let Some(TaskConfig::TodoList { phases }) = &task.task_config else {
            panic!("configured plan")
        };
        let definition = &phases[0].items[0];
        let proof = execution_proof(&source.snapshot);
        associate_configured_plan(&path, &task, &proof).unwrap();
        let original = current(&path);
        assert_eq!(
            original.phases[0].items[0]
                .execution
                .as_ref()
                .unwrap()
                .definition_item_id,
            definition.id
        );
        assert!(original.phases[0].items[1].execution.is_none());
        assert!(verify_configured_item(&path, &task, &proof, definition).is_err());
        source.sequence += 1;
        source.snapshot.revision = "abandoned".into();
        source.snapshot.source_entry_id = Some("abandoned-entry".into());
        source.snapshot.phases[0].tasks[0].status = TodoStatus::Abandoned;
        publish(&path, source.clone()).unwrap();
        assert!(
            verify_configured_item(&path, &task, &execution_proof(&source.snapshot), definition)
                .is_err()
        );
        source.sequence += 1;
        source.snapshot.revision = "completed".into();
        source.snapshot.source_entry_id = Some("completed-entry".into());
        source.snapshot.phases[0].tasks[0].status = TodoStatus::Completed;
        publish(&path, source.clone()).unwrap();
        verify_configured_item(&path, &task, &execution_proof(&source.snapshot), definition)
            .unwrap();
        assert!(verify_configured_item(&path, &task, &proof, definition).is_err());
        let removed = source.snapshot.phases[0].tasks.remove(0);
        source.sequence += 1;
        source.snapshot.revision = "removed".into();
        source.snapshot.source_entry_id = Some("removed-entry".into());
        publish(&path, source.clone()).unwrap();
        source.snapshot.phases[0].tasks.insert(0, removed);
        source.sequence += 1;
        source.snapshot.revision = "readded".into();
        source.snapshot.source_entry_id = Some("readded-entry".into());
        publish(&path, source.clone()).unwrap();
        let replacement = current(&path);
        assert_ne!(
            replacement.phases[0].items[0].id,
            original.phases[0].items[0].id
        );
        assert!(replacement.phases[0].items[0].execution.is_none());
        assert!(
            verify_configured_item(&path, &task, &execution_proof(&source.snapshot), definition)
                .is_err()
        );
    }

    #[test]
    fn configured_root_items_require_ordered_durable_completion() {
        for root_only in [true, false] {
            let (_root, path, mut source, mut task) = configured_fixture(false);
            if root_only && let Some(TaskConfig::TodoList { phases }) = &mut task.task_config {
                phases[0].items[0].execution = None;
            }
            let Some(TaskConfig::TodoList { phases }) = &task.task_config else {
                panic!("configured plan")
            };
            let first = &phases[0].items[0];
            let root = &phases[0].items[1];
            let initialized = execution_proof(&source.snapshot);
            associate_configured_plan(&path, &task, &initialized).unwrap();
            assert!(verify_configured_item(&path, &task, &initialized, first).is_err());
            assert!(verify_configured_item(&path, &task, &initialized, root).is_err());

            source.sequence += 1;
            source.snapshot.revision = "first-completed".into();
            source.snapshot.source_entry_id = Some("first-completed-entry".into());
            source.snapshot.phases[0].tasks[0].status = TodoStatus::Completed;
            publish(&path, source.clone()).unwrap();
            let first_completed = execution_proof(&source.snapshot);
            verify_configured_item(&path, &task, &first_completed, first).unwrap();
            assert!(verify_configured_item(&path, &task, &first_completed, root).is_err());

            source.sequence += 1;
            source.snapshot.revision = "root-blocked".into();
            source.snapshot.source_entry_id = Some("root-blocked-entry".into());
            source.snapshot.phases[0].tasks[1].status = TodoStatus::Blocked;
            publish(&path, source.clone()).unwrap();
            assert!(
                verify_configured_item(&path, &task, &execution_proof(&source.snapshot), root)
                    .is_err()
            );

            source.sequence += 1;
            source.snapshot.revision = "root-completion-not-durable".into();
            source.snapshot.source_entry_id = Some("root-completed-entry".into());
            source.snapshot.phases[0].tasks[1].status = TodoStatus::Completed;
            source.snapshot.durability = TodoDurability::Pending;
            publish(&path, source.clone()).unwrap();
            assert!(
                verify_configured_item(&path, &task, &execution_proof(&source.snapshot), root)
                    .is_err()
            );

            source.sequence += 1;
            source.snapshot.durability = TodoDurability::Committed;
            publish(&path, source.clone()).unwrap();
            let complete = execution_proof(&source.snapshot);
            verify_configured_item(&path, &task, &complete, root).unwrap();
            assert!(
                verify_configured_item(&path, &task, &complete, first).is_err(),
                "a first-item receipt cannot acknowledge later work completed out of order"
            );
        }
    }

    #[test]
    fn configured_workflow_plan_owns_its_exact_attempt_without_fabricated_task_rows() {
        let (_root, path, source, task) = configured_fixture(true);
        assert!(store::get(&path, task.id).is_err());
        associate_configured_plan(&path, &task, &execution_proof(&source.snapshot)).unwrap();
        let list = current(&path);
        assert_eq!(list.task_id, None);
        let owner = list.workflow.unwrap();
        assert_eq!(owner.attempt_id, task.id);
        assert_eq!(owner.node_id, "configured");
        let run = crate::workflow::get_run(&path, owner.run_id).unwrap();
        assert!(
            run.attempts
                .iter()
                .any(|attempt| attempt.id == task.id && attempt.node_id == owner.node_id)
        );
        assert_eq!(
            bindings(&path, DEFAULT_PROJECT_ID).unwrap().bindings[0].capability,
            TodoCapability::Observe
        );
    }

    #[test]
    fn wire_requires_explicit_nullable_guards_and_rejects_native_null_option_coercion() {
        let (_dir, _path, input) = fixture();
        let mut snapshot = serde_json::to_value(&input.snapshot).unwrap();
        snapshot.as_object_mut().unwrap().remove("generationId");
        assert!(serde_json::from_value::<NativeTodoSnapshot>(snapshot).is_err());
        assert!(
            serde_json::from_value::<NativeTodoOperation>(
                serde_json::json!({"op":"done","task":null})
            )
            .is_err()
        );
        assert!(serde_json::from_value::<BindTodoSource>(serde_json::json!({
            "source_id":input.source_id,"expected_source_sequence":1,"expected_workspace_revision":1,
            "capability":"observe","operation_id":Uuid::new_v4()
        })).is_err());
    }
}

fn projection_matches(list: &TodoList, snapshot: &NativeTodoSnapshot) -> bool {
    list.present == snapshot.present
        && list.phases.len() == snapshot.phases.len()
        && list
            .phases
            .iter()
            .zip(&snapshot.phases)
            .all(|(phase, native)| {
                phase.title == native.name
                    && phase.items.len() == native.tasks.len()
                    && phase.items.iter().zip(&native.tasks).all(|(item, native)| {
                        item.content == native.content
                            && item.status == native.status
                            && item.blocker == native.blocker
                    })
            })
}
