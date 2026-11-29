use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    routing::{self, BoardRef, Choice, Configuration, Decision, Generation, RepairRef},
    store,
    todos_archive::{self, TodoArchive, TodoIds},
    types::{
        CreateManagedAgent, CreateTask, ExecutionState, MAX_CONTEXT_TEXT_BYTES, ManagedAgent,
        Project, Status, Task, TaskConfig,
    },
    workflow::{Edge, LoopRegion, Node, Operation, WorkflowDefinition, WorkflowRun},
};

/// Includes history and captured context text, not just the visible board.
pub const MAX_SAVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ROWS: usize = 200_000;
const FORMAT: &str = "herdr-trackr-project";
const VERSION: u32 = 12;

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("{0}")]
    NotFound(String),
    #[error("Invalid project save: {0}")]
    Invalid(String),
    #[error("{0}")]
    Conflict(String),
    #[error("Project save filesystem error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Project save storage error: {0}")]
    Internal(String),
}
type Result<T, E = SaveError> = std::result::Result<T, E>;
impl From<rusqlite::Error> for SaveError {
    fn from(error: rusqlite::Error) -> Self {
        match &error {
            rusqlite::Error::SqliteFailure(code, _)
                if matches!(
                    code.code,
                    rusqlite::ErrorCode::DatabaseBusy
                        | rusqlite::ErrorCode::DatabaseLocked
                        | rusqlite::ErrorCode::ConstraintViolation
                ) =>
            {
                Self::Conflict(error.to_string())
            }
            _ => Self::Internal(error.to_string()),
        }
    }
}
impl From<serde_json::Error> for SaveError {
    fn from(error: serde_json::Error) -> Self {
        Self::Invalid(error.to_string())
    }
}
fn invalid(message: impl Into<String>) -> SaveError {
    SaveError::Invalid(message.into())
}
fn checked(result: std::result::Result<(), impl std::fmt::Display>) -> Result<()> {
    result.map_err(|error| invalid(error.to_string()))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct SavedProject {
    pub filename: String,
    pub project_name: String,
    pub saved_at_ms: i64,
    pub task_count: usize,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ProjectSaveList {
    pub directory: String,
    pub saves: Vec<SavedProject>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct LoadProject {
    pub filename: String,
}
impl LoadProject {
    pub fn validate(&self) -> Result<()> {
        validate_filename(&self.filename)
    }
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct LoadedProject {
    /// The committed local import, even when its native workspace is unresolved.
    pub project: Project,
    pub warnings: Vec<String>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ArchivedProjectHistory {
    pub archives: Vec<Value>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    format: String,
    version: u32,
    saved_at_ms: i64,
    data: ProjectData,
    archives: Vec<Archive>,
}
/// An archive is deliberately not a Snapshot: it cannot recursively contain archives.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    source_project_id: Uuid,
    saved_at_ms: i64,
    data: ProjectData,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectData {
    project: Project,
    #[serde(default)]
    binding_history: Value,
    ordering_version: u64,
    #[serde(default)]
    managed_agents: Vec<ManagedAgent>,
    /// Version 11 and older intentionally contain no explicit owner deletions.
    #[serde(default)]
    deleted_managed_agent_ids: Vec<Uuid>,
    /// Version 11 and older contain no explicitly retired shared-runtime tasks.
    #[serde(default)]
    deleted_native_task_ids: Vec<Uuid>,
    tasks: Vec<TaskRow>,
    contexts: Vec<ContextRow>,
    assignments: Vec<Assignment>,
    workflows: Vec<WorkflowRow>,
    runs: Vec<RunRow>,
    connections: Vec<ConnectionRow>,
    revisions: Vec<RevisionRow>,
    generations: Vec<GenerationRow>,
    decisions: Vec<DecisionRow>,
    decision_events: Vec<DecisionEventRow>,
    task_history: Vec<TaskHistoryRow>,
    queue_skips: Vec<QueueSkipRow>,
    task_attempts: Vec<TaskAttemptRow>,
    dialog_bindings: Vec<Uuid>,
    #[serde(default)]
    todos: TodoArchive,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskRow {
    task: Task,
    ordering_position: i64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextRow {
    id: Uuid,
    ordinal: u64,
    name: String,
    file_path: String,
    text: String,
    file_sha256: String,
    revision: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Assignment {
    task_id: Uuid,
    context_space_id: Uuid,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkflowRow {
    id: Uuid,
    revision: u64,
    definition: WorkflowDefinition,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunRow {
    id: Uuid,
    workflow_id: Uuid,
    revision: u64,
    status: String,
    deadline_ms: Option<i64>,
    snapshot: WorkflowRun,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectionRow {
    id: Uuid,
    source: BoardRef,
    revision: u64,
    enabled: bool,
    traversals: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionRow {
    id: Uuid,
    revision: u64,
    snapshot: routing::Connection,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GenerationRow {
    id: Uuid,
    snapshot: Generation,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionRow {
    id: Uuid,
    connection_id: Uuid,
    status: String,
    run_id: Option<Uuid>,
    gate_attempt: Option<Uuid>,
    snapshot: Decision,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionEventRow {
    sequence: i64,
    decision_id: Uuid,
    snapshot: Decision,
    evidence: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskHistoryRow {
    sequence: i64,
    decision_id: Uuid,
    task_id: Uuid,
    snapshot: Task,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueueSkipRow {
    task_id: Uuid,
    decision_id: Uuid,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskAttemptRow {
    task_id: Uuid,
    attempt_id: Uuid,
}

pub(crate) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS project_import_archives (
             project_id TEXT NOT NULL, sequence INTEGER NOT NULL, snapshot TEXT NOT NULL,
             PRIMARY KEY(project_id,sequence));
         CREATE TABLE IF NOT EXISTS imported_dialog_bindings (
             project_id TEXT NOT NULL, task_id TEXT NOT NULL, PRIMARY KEY(project_id,task_id));
         CREATE TABLE IF NOT EXISTS retired_project_history (
             project_id TEXT PRIMARY KEY NOT NULL, snapshot TEXT NOT NULL);",
    )
}

pub(crate) fn repair_native_board_history(db: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    // Imported and retired boards can outlive both their live tasks and native
    // journals. Only rewrite archives containing a legacy board row.
    for table in ["project_import_archives", "retired_project_history"] {
        let ids = db
            .prepare(&format!(
                "SELECT rowid FROM {table}
                 WHERE instr(snapshot,'\"failed\"')>0 AND instr(snapshot,'\"doing\"')>0 ORDER BY rowid"
            ))?
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut select = db.prepare(&format!("SELECT snapshot FROM {table} WHERE rowid=?1"))?;
        let mut update = db.prepare(&format!("UPDATE {table} SET snapshot=?1 WHERE rowid=?2"))?;
        for id in ids {
            let mut snapshot: Value = select.query_row([id], |r| sql_json(r, 0))?;
            if repair_native_board_status(&mut snapshot) {
                update.execute(params![snapshot.to_string(), id])?;
            }
        }
    }
    Ok(())
}

/// Repair board rows only, never execution evidence or a decision's captured context.
/// Both Archive and Snapshot have `data`; only Snapshot has nested archives.
fn repair_native_board_status(snapshot: &mut Value) -> bool {
    fn repair_board(snapshot: &mut Value) -> bool {
        let mut changed = false;
        if let Some(rows) = snapshot.pointer_mut("/data/tasks").and_then(Value::as_array_mut) {
            for row in rows {
                if let Some(task) = row.get_mut("task")
                    && task["native_source"].is_object()
                    && task["status"] == "doing"
                    && task["execution_state"] == "failed"
                {
                    task["status"] = Value::from("done");
                    changed = true;
                }
            }
        }
        changed
    }
    let mut changed = repair_board(snapshot);
    if let Some(archives) = snapshot.get_mut("archives").and_then(Value::as_array_mut) {
        for archive in archives {
            changed |= repair_board(archive);
        }
    }
    changed
}

/// Called inside the same transaction that removes the live project.
pub(crate) fn archive_deleted_db(db: &Connection, project_id: Uuid) -> Result<()> {
    let snapshot = Snapshot {
        format: FORMAT.into(),
        version: VERSION,
        saved_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| SaveError::Internal(error.to_string()))?
            .as_millis()
            .try_into()
            .map_err(|_| SaveError::Internal("system timestamp overflow".into()))?,
        data: read_data(db, project_id)?,
        archives: read_archives(db, project_id)?,
    };
    let mut bytes = Vec::new();
    serde_json::to_writer(
        LimitedWriter {
            inner: &mut bytes,
            remaining: MAX_SAVE_BYTES,
        },
        &snapshot,
    )?;
    let snapshot =
        String::from_utf8(bytes).map_err(|error| SaveError::Internal(error.to_string()))?;
    db.execute(
        "INSERT INTO retired_project_history(project_id,snapshot) VALUES(?1,?2)",
        params![project_id.to_string(), snapshot],
    )?;
    db.execute(
        "INSERT INTO retired_workspace_operations(operation_id,project_id)
         SELECT operation_id,project_id FROM project_workspace_operations WHERE project_id=?1",
        [project_id.to_string()],
    )?;
    Ok(())
}
fn connect(path: &Path) -> Result<Connection> {
    let connection =
        Connection::open_with_flags(path, OpenFlags::default() & !OpenFlags::SQLITE_OPEN_CREATE)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}
fn sql_json<T: DeserializeOwned>(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<T> {
    let text: String = row.get(column)?;
    serde_json::from_str(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}
fn sql_id(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Uuid> {
    let text: String = row.get(column)?;
    Uuid::parse_str(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}
fn sql_optional_id(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Option<Uuid>> {
    let text: Option<String> = row.get(column)?;
    text.map(|text| {
        Uuid::parse_str(&text).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
    })
    .transpose()
}
fn rows<T>(
    db: &Connection,
    sql: &str,
    project: Uuid,
    decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    Ok(db
        .prepare(sql)?
        .query_map([project.to_string()], decode)?
        .collect::<std::result::Result<Vec<_>, _>>()?)
}
pub(crate) fn committed_imports(database: &Path) -> Result<BTreeSet<Uuid>> {
    let db = connect(database)?;
    let mut statement = db.prepare("SELECT DISTINCT project_id FROM project_import_archives")?;
    statement
        .query_map([], |row| {
            let id: String = row.get(0)?;
            Uuid::parse_str(&id).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
            })
        })?
        .collect::<rusqlite::Result<_>>()
        .map_err(Into::into)
}

fn read_archives(db: &Connection, project: Uuid) -> Result<Vec<Archive>> {
    rows(
        db,
        "SELECT snapshot FROM project_import_archives WHERE project_id=?1 ORDER BY sequence",
        project,
        |row| sql_json(row, 0),
    )
}
fn read_data(db: &Connection, project_id: Uuid) -> Result<ProjectData> {
    let ordering_version = db
        .query_row(
            "SELECT ordering_version FROM projects WHERE id=?1",
            [project_id.to_string()],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| SaveError::NotFound("Project not found".into()))?;
    let task_ids = rows(
        db,
        "SELECT id,ROW_NUMBER() OVER (ORDER BY ordering_position,rowid)-1 FROM tasks WHERE project_id=?1 ORDER BY ordering_position,rowid",
        project_id,
        |row| Ok((sql_id(row, 0)?, row.get(1)?)),
    )?;
    let tasks = task_ids
        .into_iter()
        .map(|(id, ordering_position)| {
            let task = store::get_connection_in(db, project_id, id)
                .map_err(|error| SaveError::Internal(error.to_string()))?;
            Ok(TaskRow {
                task,
                ordering_position,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let assignments = rows(
        db,
        "SELECT a.task_id,a.context_space_id FROM task_context_spaces a JOIN tasks t ON t.id=a.task_id WHERE t.project_id=?1 ORDER BY t.ordering_position,t.rowid,a.context_space_id",
        project_id,
        |r| {
            Ok(Assignment {
                task_id: sql_id(r, 0)?,
                context_space_id: sql_id(r, 1)?,
            })
        },
    )?;
    let workflows = rows(
        db,
        "SELECT id,revision,definition FROM workflow_definitions WHERE project_id=?1 ORDER BY rowid",
        project_id,
        |r| {
            Ok(WorkflowRow {
                id: sql_id(r, 0)?,
                revision: r.get(1)?,
                definition: sql_json(r, 2)?,
            })
        },
    )?;
    let runs = rows(
        db,
        "SELECT id,workflow_id,revision,status,deadline_ms,snapshot FROM workflow_runs WHERE project_id=?1 ORDER BY rowid",
        project_id,
        |r| {
            Ok(RunRow {
                id: sql_id(r, 0)?,
                workflow_id: sql_id(r, 1)?,
                revision: r.get(2)?,
                status: r.get(3)?,
                deadline_ms: r.get(4)?,
                snapshot: sql_json(r, 5)?,
            })
        },
    )?;
    let connections = rows(
        db,
        "SELECT id,source,revision,enabled,traversals FROM connections WHERE project_id=?1 ORDER BY rowid",
        project_id,
        |r| {
            Ok(ConnectionRow {
                id: sql_id(r, 0)?,
                source: sql_json(r, 1)?,
                revision: r.get(2)?,
                enabled: r.get(3)?,
                traversals: r.get(4)?,
            })
        },
    )?;
    let revisions = rows(
        db,
        "SELECT r.id,r.revision,r.snapshot FROM connection_revisions r JOIN connections c ON c.id=r.id WHERE c.project_id=?1 ORDER BY r.rowid",
        project_id,
        |r| {
            Ok(RevisionRow {
                id: sql_id(r, 0)?,
                revision: r.get(1)?,
                snapshot: sql_json(r, 2)?,
            })
        },
    )?;
    let generations = rows(
        db,
        "SELECT id,snapshot FROM connection_generations WHERE project_id=?1 ORDER BY rowid",
        project_id,
        |r| {
            Ok(GenerationRow {
                id: sql_id(r, 0)?,
                snapshot: sql_json(r, 1)?,
            })
        },
    )?;
    let decisions = rows(
        db,
        "SELECT d.id,d.connection_id,d.status,d.run_id,d.gate_attempt,d.snapshot FROM connection_decisions d JOIN connections c ON c.id=d.connection_id WHERE c.project_id=?1 ORDER BY d.rowid",
        project_id,
        |r| {
            Ok(DecisionRow {
                id: sql_id(r, 0)?,
                connection_id: sql_id(r, 1)?,
                status: r.get(2)?,
                run_id: sql_optional_id(r, 3)?,
                gate_attempt: sql_optional_id(r, 4)?,
                snapshot: sql_json(r, 5)?,
            })
        },
    )?;
    let decision_events = rows(
        db,
        "SELECT e.sequence,e.decision_id,e.snapshot,e.evidence FROM connection_decision_events e JOIN connection_decisions d ON d.id=e.decision_id JOIN connections c ON c.id=d.connection_id WHERE c.project_id=?1 ORDER BY e.sequence",
        project_id,
        |r| {
            Ok(DecisionEventRow {
                sequence: r.get(0)?,
                decision_id: sql_id(r, 1)?,
                snapshot: sql_json(r, 2)?,
                evidence: r.get(3)?,
            })
        },
    )?;
    let task_history = rows(
        db,
        "SELECT h.sequence,h.decision_id,h.task_id,h.snapshot FROM connection_task_history h JOIN connection_decisions d ON d.id=h.decision_id JOIN connections c ON c.id=d.connection_id WHERE c.project_id=?1 ORDER BY h.sequence",
        project_id,
        |r| {
            Ok(TaskHistoryRow {
                sequence: r.get(0)?,
                decision_id: sql_id(r, 1)?,
                task_id: sql_id(r, 2)?,
                snapshot: sql_json(r, 3)?,
            })
        },
    )?;
    let queue_skips = rows(
        db,
        "SELECT s.task_id,s.decision_id FROM connection_queue_skips s JOIN connection_decisions d ON d.id=s.decision_id JOIN connections c ON c.id=d.connection_id WHERE c.project_id=?1 ORDER BY s.rowid",
        project_id,
        |r| {
            Ok(QueueSkipRow {
                task_id: sql_id(r, 0)?,
                decision_id: sql_id(r, 1)?,
            })
        },
    )?;
    let task_attempts = rows(
        db,
        "SELECT a.task_id,a.attempt_id FROM connection_task_attempts a JOIN tasks t ON t.id=a.task_id WHERE t.project_id=?1 ORDER BY a.rowid",
        project_id,
        |r| {
            Ok(TaskAttemptRow {
                task_id: sql_id(r, 0)?,
                attempt_id: sql_id(r, 1)?,
            })
        },
    )?;
    let dialog_bindings = rows(
        db,
        "SELECT task_id FROM imported_dialog_bindings WHERE project_id=?1 ORDER BY rowid",
        project_id,
        |r| sql_id(r, 0),
    )?;
    let mut data = ProjectData {
        project: crate::project_binding::project_db(db, project_id)
            .map_err(|error| SaveError::Internal(error.to_string()))?,
        binding_history: crate::project_binding::archive_db(db, project_id)
            .map_err(|error| SaveError::Internal(error.to_string()))?,
        ordering_version,
        managed_agents: rows(
            db,
            "SELECT id,project_id,name,model,color,paused FROM managed_agents WHERE project_id=?1 ORDER BY rowid",
            project_id,
            store::managed_agent_from_row,
        )?,
        deleted_managed_agent_ids: rows(
            db,
            "SELECT id FROM managed_agents WHERE project_id=?1 AND deleted=1 ORDER BY rowid",
            project_id,
            |row| sql_id(row, 0),
        )?,
        deleted_native_task_ids: rows(
            db,
            "SELECT t.id FROM tasks t JOIN native_runtime_task_deletions d ON d.task_id=t.id WHERE t.project_id=?1 ORDER BY t.ordering_position",
            project_id,
            |row| sql_id(row, 0),
        )?,
        tasks,
        contexts: Vec::new(),
        assignments,
        workflows,
        runs,
        connections,
        revisions,
        generations,
        decisions,
        decision_events,
        task_history,
        queue_skips,
        task_attempts,
        dialog_bindings,
        todos: todos_archive::export_db(db, project_id)
            .map_err(|error| SaveError::Internal(error.to_string()))?,
    };
    let mut context_ids: BTreeSet<Uuid> = data
        .assignments
        .iter()
        .map(|a| a.context_space_id)
        .collect();
    for task in data
        .tasks
        .iter()
        .map(|r| &r.task)
        .chain(data.task_history.iter().map(|r| &r.snapshot))
    {
        context_ids.extend(task.context_spaces.iter().map(|c| c.id));
    }
    for decision in data
        .decisions
        .iter()
        .map(|r| &r.snapshot)
        .chain(data.decision_events.iter().map(|r| &r.snapshot))
    {
        for task in decision_tasks(decision)? {
            context_ids.extend(task.context_spaces.iter().map(|c| c.id));
        }
    }
    for id in context_ids {
        if let Some(context) = db.query_row("SELECT id,ordinal,name,file_path,text,file_sha256,revision FROM context_spaces WHERE id=?1", [id.to_string()],
            |r| Ok(ContextRow { id:sql_id(r,0)?, ordinal:r.get(1)?, name:r.get(2)?, file_path:r.get(3)?, text:r.get(4)?, file_sha256:r.get(5)?, revision:r.get(6)? })).optional()? {
            data.contexts.push(context);
        }
    }
    Ok(data)
}

pub fn validate_filename(filename: &str) -> Result<()> {
    let mut components = Path::new(filename).components();
    if filename.len() > 255
        || filename.contains(['\\', '\0'])
        || !filename.ends_with(".json")
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || filename.contains('/')
    {
        return Err(invalid(
            "select a single .json filename from the saves directory",
        ));
    }
    Ok(())
}
/// Pin the directory descriptor so replacing a path component cannot redirect file operations.
struct Directory {
    file: File,
    path: PathBuf,
}
impl Directory {
    fn open(path: &Path, create: bool) -> Result<Self> {
        if create {
            DirBuilder::new().recursive(true).mode(0o700).create(path)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let metadata = file.metadata()?;
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
            return Err(invalid(
                "saves/import directory must be owned by this user with owner-only permissions (0700)",
            ));
        }
        let path = fs::canonicalize(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        Ok(Self { file, path })
    }
    fn anchored(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
    }
}
fn read_snapshot(directory: &Directory, filename: &str) -> Result<Snapshot> {
    validate_filename(filename)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.anchored().join(filename))
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                SaveError::NotFound("Save file not found".into())
            } else if error.raw_os_error() == Some(libc::ELOOP) {
                invalid("save files must not be symbolic links")
            } else {
                error.into()
            }
        })?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_SAVE_BYTES {
        return Err(invalid("save must be a regular file of at most 512 MiB"));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_SAVE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SAVE_BYTES {
        return Err(invalid("save exceeds 512 MiB"));
    }
    let mut persisted: Value = serde_json::from_slice(&bytes)?;
    // Legacy upgraders rewrite fields in place. A scalar data/archive entry
    // is an invalid save, not a container serde_json may index mutably.
    if persisted["format"] != FORMAT
        || !persisted["version"].as_u64().is_some_and(|v| (1..=u64::from(VERSION)).contains(&v))
    {
        return Err(invalid("unsupported format/version"));
    }
    if !persisted["data"].is_object()
        || !persisted["archives"].as_array().is_some_and(|archives| {
            archives.iter().all(|archive| archive["data"].is_object())
        })
    {
        return Err(invalid("expected project data and an array of archive data objects"));
    }
    crate::interaction_migration::saved_project(&mut persisted);
    crate::project_binding::upgrade_saved(&mut persisted);
    crate::todo_migration::saved_project(&mut persisted)?;
    if persisted.get("version").and_then(Value::as_u64) == Some(6) {
        // Legacy saves have no roster. Never infer identities from task projection metadata.
        if persisted
            .pointer("/data/managed_agents")
            .is_some_and(|value| value != &json!([]))
        {
            return Err(invalid("legacy saves cannot define managed agents"));
        }
        persisted["data"]["managed_agents"] = json!([]);
        persisted["version"] = json!(7);
    }
    if persisted.get("version").and_then(Value::as_u64) == Some(7) {
        // ManagedAgent defaults missing pause intent to false, including archived
        // rosters and task projections. Never infer it from project playback.
        persisted["version"] = json!(8);
    }
    if persisted.get("version").and_then(Value::as_u64) == Some(8) {
        // Typed task defaults upgrade absent prerequisites/blockers throughout live
        // and historical snapshots without treating either field as execution authority.
        persisted["version"] = json!(9);
    }
    if persisted.get("version").and_then(Value::as_u64) == Some(9) {
        // Only legacy absence migrates; explicit malformed values remain invalid.
        if let Some(project) = persisted["data"]["project"].as_object_mut() {
            project.entry("max_parallel_tasks").or_insert(json!(1));
        }
        if let Some(archives) = persisted["archives"].as_array_mut() {
            for archive in archives {
                if let Some(project) = archive["data"]["project"].as_object_mut() {
                    project.entry("max_parallel_tasks").or_insert(json!(1));
                }
            }
        }
        persisted["version"] = json!(10);
    }
    if persisted.get("version").and_then(Value::as_u64) == Some(10) {
        // Preserve legacy rosters even when they exceed the new intentional default.
        if let Some(project) = persisted["data"]["project"].as_object_mut() {
            project.entry("max_agents").or_insert(json!(16));
        }
        if let Some(archives) = persisted["archives"].as_array_mut() {
            for archive in archives {
                if let Some(project) = archive["data"]["project"].as_object_mut() {
                    project.entry("max_agents").or_insert(json!(16));
                }
            }
        }
        persisted["version"] = json!(11);
    }
    if persisted.get("version").and_then(Value::as_u64) == Some(11) {
        persisted["version"] = json!(VERSION);
    }
    if persisted["version"] == json!(VERSION) {
        repair_native_board_status(&mut persisted);
        let valid_limit = |data: &Value| {
            data["project"]["max_parallel_tasks"]
                .as_u64()
                .is_some_and(|limit| (1..=16).contains(&limit))
        };
        if !valid_limit(&persisted["data"])
            || persisted["archives"].as_array().is_some_and(|archives| {
                archives
                    .iter()
                    .any(|archive| !valid_limit(&archive["data"]))
            })
        {
            return Err(invalid(
                "project max_parallel_tasks must be an integer from 1 to 16",
            ));
        }
        let valid_agent_limit = |data: &Value| {
            data["project"]["max_agents"]
                .as_u64()
                .is_some_and(|limit| (1..=65535).contains(&limit))
        };
        if !valid_agent_limit(&persisted["data"])
            || persisted["archives"].as_array().is_some_and(|archives| {
                archives
                    .iter()
                    .any(|archive| !valid_agent_limit(&archive["data"]))
            })
        {
            return Err(invalid(
                "project max_agents must be an integer from 1 to 65535",
            ));
        }
    }
    if crate::types::serialized_json_size(&persisted)? as u64 > MAX_SAVE_BYTES {
        return Err(invalid("upgraded save exceeds 512 MiB"));
    }
    let mut snapshot: Snapshot = serde_json::from_value(persisted)?;
    clear_saved_activity(&mut snapshot.data);
    for archive in &mut snapshot.archives {
        clear_saved_activity(&mut archive.data);
    }
    validate_snapshot(&snapshot)?;
    Ok(snapshot)
}

/// A portable archive cannot carry live process evidence, including task
/// snapshots embedded in Connection decisions. Retain all durable state.
fn clear_saved_activity(data: &mut ProjectData) {
    for task in data
        .tasks
        .iter_mut()
        .map(|row| &mut row.task)
        .chain(data.task_history.iter_mut().map(|row| &mut row.snapshot))
    {
        task.execution_activity = None;
    }
    for decision in data
        .decisions
        .iter_mut()
        .map(|row| &mut row.snapshot)
        .chain(data.decision_events.iter_mut().map(|row| &mut row.snapshot))
    {
        if let Some(source) = decision.context.get_mut("source")
            && source.get("task_kind").is_some()
            && let Some(fields) = source.as_object_mut()
        {
            fields.insert("execution_activity".into(), Value::Null);
        }
        if let Some(Value::Array(tasks)) = decision.context.get_mut("progress") {
            for task in tasks {
                if let Some(fields) = task.as_object_mut() {
                    fields.insert("execution_activity".into(), Value::Null);
                }
            }
        }
    }
}
fn summary(filename: String, snapshot: &Snapshot) -> SavedProject {
    SavedProject {
        filename,
        project_name: snapshot.data.project.name.clone(),
        saved_at_ms: snapshot.saved_at_ms,
        task_count: snapshot.data.tasks.len(),
    }
}
pub fn save(database: &Path, directory: &Path, project_id: Uuid) -> Result<SavedProject> {
    let mut connection = connect(database)?;
    let transaction = connection.transaction()?;
    let snapshot = Snapshot {
        format: FORMAT.into(),
        version: VERSION,
        saved_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| SaveError::Internal(e.to_string()))?
            .as_millis()
            .try_into()
            .map_err(|_| SaveError::Internal("system timestamp overflow".into()))?,
        data: read_data(&transaction, project_id)?,
        archives: read_archives(&transaction, project_id)?,
    };
    transaction.commit()?;
    validate_snapshot(&snapshot)?;
    let directory = Directory::open(directory, true)?;
    let filename = format!("project-{}-{}.json", snapshot.saved_at_ms, Uuid::new_v4());
    let mut temporary = tempfile::NamedTempFile::new_in(directory.anchored())?;
    {
        let mut writer = LimitedWriter {
            inner: temporary.as_file_mut(),
            remaining: MAX_SAVE_BYTES,
        };
        serde_json::to_writer(&mut writer, &snapshot)?;
        writer.flush()?;
    }
    temporary.as_file().sync_all()?;
    let target = directory.anchored().join(&filename);
    temporary
        .persist_noclobber(&target)
        .map_err(|e| SaveError::Io(e.error))?;
    if let Err(error) = directory.file.sync_all() {
        let _ = fs::remove_file(&target);
        return Err(error.into());
    }
    Ok(summary(filename, &snapshot))
}
struct LimitedWriter<W> {
    inner: W,
    remaining: u64,
}
impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(std::io::Error::other("save exceeds 512 MiB"));
        }
        let written = self.inner.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
pub fn list(directory: &Path) -> Result<ProjectSaveList> {
    let directory = Directory::open(directory, true)?;
    let mut saves = Vec::new();
    for entry in fs::read_dir(directory.anchored())? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(filename) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_filename(&filename).is_err() {
            continue;
        }
        match read_snapshot(&directory, &filename) {
            Ok(snapshot) => saves.push(summary(filename, &snapshot)),
            Err(SaveError::Invalid(_) | SaveError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
    }
    saves.sort_by(|a, b| {
        b.saved_at_ms
            .cmp(&a.saved_at_ms)
            .then_with(|| a.filename.cmp(&b.filename))
    });
    Ok(ProjectSaveList {
        directory: directory.path.to_string_lossy().into_owned(),
        saves,
    })
}
pub fn history(database: &Path, project_id: Uuid) -> Result<ArchivedProjectHistory> {
    let mut connection = connect(database)?;
    let transaction = connection.transaction()?;
    let retired: Option<String> = transaction
        .query_row(
            "SELECT snapshot FROM retired_project_history WHERE project_id=?1",
            [project_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(snapshot) = retired {
        return Ok(ArchivedProjectHistory {
            archives: vec![serde_json::from_str(&snapshot)?],
        });
    }
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?1)",
        [project_id.to_string()],
        |r| r.get(0),
    )?;
    if !exists {
        return Err(SaveError::NotFound("Project not found".into()));
    }
    let archives = read_archives(&transaction, project_id)?
        .into_iter()
        .map(serde_json::to_value)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    transaction.commit()?;
    Ok(ArchivedProjectHistory { archives })
}

fn unique<T: Ord>(values: impl IntoIterator<Item = T>, label: &str) -> Result<BTreeSet<T>> {
    let mut found = BTreeSet::new();
    for value in values {
        if !found.insert(value) {
            return Err(invalid(format!("duplicate {label}")));
        }
    }
    Ok(found)
}
fn positive(value: u64, label: &str) -> Result<()> {
    if value == 0 || value > i64::MAX as u64 {
        return Err(invalid(format!("invalid {label}")));
    }
    Ok(())
}

fn validate_agent_assignment(
    id: Option<Uuid>,
    owns_agent: bool,
    agents: &BTreeMap<Uuid, &ManagedAgent>,
) -> Result<()> {
    let Some(id) = id else {
        return Ok(());
    };
    if !owns_agent {
        return Err(invalid(
            "human-only and native tasks cannot have managed agent assignments",
        ));
    }
    agents
        .get(&id)
        .ok_or_else(|| invalid("unknown or cross-project managed agent assignment"))?;
    Ok(())
}

fn validate_node_agent(node: &Node, agents: &BTreeMap<Uuid, &ManagedAgent>) -> Result<()> {
    if let Operation::Task { task } = &node.operation {
        if task.trigger_mode != crate::types::TaskTriggerMode::Fifo {
            return Err(invalid("workflow tasks require trigger_mode fifo"));
        }
        if !task.prerequisite_ids.is_empty() {
            return Err(invalid(
                "workflow tasks must use workflow edges, not prerequisites",
            ));
        }
        validate_agent_assignment(
            task.agent_id,
            !matches!(
                task.task_kind,
                crate::types::TaskKind::AskUser | crate::types::TaskKind::PromptUserToCompleteTask
            ),
            agents,
        )?;
    }
    Ok(())
}

fn validate_definition_agents(
    definition: &WorkflowDefinition,
    agents: &BTreeMap<Uuid, &ManagedAgent>,
) -> Result<()> {
    for node in &definition.nodes {
        validate_node_agent(node, agents)?;
    }
    Ok(())
}

fn decision_nodes(decision: &Decision) -> Result<Vec<Node>> {
    let mut nodes = Vec::new();
    if let Some(source) = decision
        .context
        .get("source")
        .filter(|source| source.get("operation").is_some())
    {
        nodes.push(serde_json::from_value(source.clone())?);
    }
    if let Some(targets) = decision.context.get("targets") {
        nodes.extend(serde_json::from_value::<Vec<Node>>(targets.clone())?);
    }
    Ok(nodes)
}

fn validate_decision_agents(
    decision: &Decision,
    agents: &BTreeMap<Uuid, &ManagedAgent>,
) -> Result<()> {
    for node in decision_nodes(decision)? {
        validate_node_agent(&node, agents)?;
    }
    Ok(())
}

fn validate_task(
    task: &Task,
    project: Uuid,
    agents: &BTreeMap<Uuid, &ManagedAgent>,
    live_tasks: &BTreeMap<Uuid, &TaskRow>,
) -> Result<()> {
    checked(crate::types::validate_task_images(&task.images))?;
    let mut children = std::collections::HashSet::new();
    if task.subagents.iter().any(|row| !row.valid_evidence() || !children.insert(&row.id)) {
        return Err(invalid("invalid or duplicate native child evidence"));
    }
    checked(crate::types::validate_prerequisite_ids(
        &task.prerequisite_ids,
    ))?;
    checked(crate::types::validate_prerequisite_ids(&task.blocked_by))?;
    if task.prerequisite_ids.contains(&task.id)
        || task
            .blocked_by
            .iter()
            .any(|id| !task.prerequisite_ids.contains(id))
    {
        return Err(invalid("invalid task prerequisite/blocker identity"));
    }
    if task.project_id != project {
        return Err(invalid("task belongs to a different project"));
    }
    // Historical references may outlive their live task, but a known native
    // identity is never a valid ordinary prerequisite in either schema.
    if task.prerequisite_ids.iter().any(|id| {
        live_tasks
            .get(id)
            .is_some_and(|row| row.task.native_source.is_some())
    }) {
        return Err(invalid("native observations cannot be prerequisites"));
    }
    validate_agent_assignment(task.agent_id, task.owns_agent(), agents)?;
    if let Some(source) = &task.native_source {
        if source.endpoint.is_empty()
            || source.session_id.is_empty()
            || source.prompt_id.is_empty()
            || !Path::new(&source.session_file).is_absolute()
            || task.task_kind != crate::types::TaskKind::Standard
            || task.trigger_mode != crate::types::TaskTriggerMode::Fifo
            || task.task_config.is_some()
            || !task.context_spaces.is_empty()
            || task.agent_binding.is_some()
            || !task.prerequisite_ids.is_empty()
            || !task.blocked_by.is_empty()
        {
            return Err(invalid(
                "invalid native observation identity or execution authority",
            ));
        }
        // Native prompt text is evidence, not authored managed-task configuration:
        // do not truncate/reject it using the managed prompt editor's 5,000-char limit.
        return Ok(());
    }
    let input = CreateTask {
        trigger_mode: task.trigger_mode,
        agent_id: task.agent_id,
        title: task.title.clone(),
        description: task.description.clone(),
        // Images were validated by reference above; avoid copying large payloads.
        images: Vec::new(),
        // Prerequisites were validated by reference above, including historical
        // references whose source task may no longer exist on the live board.
        prerequisite_ids: Vec::new(),
        model: task.model.clone(),
        space_id: task.space_id.clone(),
        space_name: task.space_name.clone(),
        task_kind: task.task_kind,
        task_config: task.task_config.clone(),
    };
    let normalized = input.normalize().map_err(|error| invalid(error.to_string()))?;
    if matches!(task.task_config.as_ref(), Some(TaskConfig::Subagents { .. }))
        && normalized.task_config != task.task_config
    {
        return Err(invalid("saved subagent assignments must already be normalized"));
    }
    Ok(())
}

fn validate_prerequisite_graph(tasks: &BTreeMap<Uuid, &TaskRow>) -> Result<()> {
    // Iterative DFS bounds stack use even for a save containing a very long DAG.
    // Historical rows intentionally do not join this graph: their source tasks
    // may have been edited or deleted since that evidence was captured.
    let mut finished = BTreeMap::new();
    let mut pending = Vec::new();
    for row in tasks.values() {
        if finished.contains_key(&row.task.id) {
            continue;
        }
        finished.insert(row.task.id, false);
        pending.push((&row.task, row.task.prerequisite_ids.iter()));
        while let Some((task, prerequisites)) = pending.last_mut() {
            if let Some(id) = prerequisites.next() {
                let prerequisite = &tasks
                    .get(id)
                    .ok_or_else(|| invalid("prerequisite task is missing from its project"))?
                    .task;
                match finished.get(id) {
                    Some(false) => return Err(invalid("task prerequisites contain a cycle")),
                    Some(true) => continue,
                    None => {
                        finished.insert(*id, false);
                        pending.push((prerequisite, prerequisite.prerequisite_ids.iter()));
                    }
                }
            } else {
                finished.insert(task.id, true);
                pending.pop();
            }
        }
    }
    Ok(())
}
fn validate_code(code: Option<&str>, digest: Option<&str>) -> Result<()> {
    match (code, digest) {
        (Some(code), Some(digest))
            if code.len() <= crate::workflow::MAX_JSON_BYTES
                && routing::code_digest(code) == digest =>
        {
            Ok(())
        }
        (None, None) => Ok(()),
        _ => Err(invalid("captured code and SHA256 disagree")),
    }
}
fn validate_configuration(
    config: &Configuration,
    code: Option<&str>,
    digest: Option<&str>,
    approved: bool,
) -> Result<()> {
    checked(config.validate())?;
    validate_code(code, digest)?;
    if config.kind == routing::Kind::Composite {
        let connection = routing::Connection {
            id: Uuid::nil(),
            revision: 1,
            configuration: config.clone(),
            code: code.map(str::to_owned),
            code_sha256: digest.map(str::to_owned),
            workflow_revision: None,
            traversals: 0,
        };
        for part in routing::condition_connections(&connection)
            .map_err(|error| invalid(error.to_string()))?
        {
            validate_configuration(
                &part.configuration,
                part.code.as_deref(),
                part.code_sha256.as_deref(),
                approved,
            )?;
        }
    }
    if approved
        && matches!(
            config.kind,
            routing::Kind::PreCoded | routing::Kind::LinkedCode
        )
        && code.is_none()
    {
        return Err(invalid("executable connection has no captured source"));
    }
    if let Some(contract) = &config.code {
        if let Some(code) = code.filter(|_| approved) {
            if let Some(file) = &contract.file {
                if !file.sha256.is_empty() && file.sha256 != routing::code_digest(code) {
                    return Err(invalid("code file digest disagrees with captured source"));
                }
                checked(crate::routing_code::validate_file_contract(contract, code))?;
            }
        }
    }
    Ok(())
}
fn decision_tasks(decision: &Decision) -> Result<Vec<Task>> {
    let mut tasks = Vec::new();
    if decision
        .context
        .get("source")
        .is_some_and(|s| s.get("task_kind").is_some())
    {
        tasks.push(serde_json::from_value(decision.context["source"].clone())?);
    }
    if let Some(progress) = decision.context.get("progress") {
        tasks.extend(serde_json::from_value::<Vec<Task>>(progress.clone())?);
    }
    Ok(tasks)
}
fn record_count(data: &ProjectData) -> Result<usize> {
    let counts = [
        1,
        data.tasks.len(),
        data.managed_agents.len(),
        data.deleted_managed_agent_ids.len(),
        data.deleted_native_task_ids.len(),
        data.contexts.len(),
        data.assignments.len(),
        data.workflows.len(),
        data.runs.len(),
        data.connections.len(),
        data.revisions.len(),
        data.generations.len(),
        data.decisions.len(),
        data.decision_events.len(),
        data.task_history.len(),
        data.queue_skips.len(),
        data.task_attempts.len(),
        data.dialog_bindings.len(),
        data.todos.record_count(),
    ];
    counts
        .into_iter()
        .chain(data.runs.iter().flat_map(|row| {
            [
                row.snapshot.nodes.len(),
                row.snapshot.attempts.len(),
                row.snapshot.events.len(),
            ]
        }))
        .try_fold(0usize, |total, count| {
            total
                .checked_add(count)
                .ok_or_else(|| invalid("too many records"))
        })
}
fn validate_snapshot(snapshot: &Snapshot) -> Result<()> {
    if snapshot.format != FORMAT || snapshot.version != VERSION || snapshot.saved_at_ms < 0 {
        return Err(invalid("unsupported format/version or invalid timestamp"));
    }
    // Bound aggregate work before decoding nested metadata, validating graphs, or building indexes.
    let mut count = snapshot.archives.len();
    for data in
        std::iter::once(&snapshot.data).chain(snapshot.archives.iter().map(|archive| &archive.data))
    {
        count = count
            .checked_add(record_count(data)?)
            .ok_or_else(|| invalid("too many records"))?;
        if count > MAX_ROWS {
            return Err(invalid("save exceeds 200000 records"));
        }
    }
    validate_data(&snapshot.data)?;
    for archive in &snapshot.archives {
        if archive.saved_at_ms < 0 {
            return Err(invalid("invalid archive timestamp"));
        }
        validate_data(&archive.data)?;
    }
    Ok(())
}
fn indexed<'a, K: Ord, V: 'a>(
    entries: impl IntoIterator<Item = (K, &'a V)>,
    label: &str,
) -> Result<BTreeMap<K, &'a V>> {
    let mut index = BTreeMap::new();
    for (key, value) in entries {
        if index.insert(key, value).is_some() {
            return Err(invalid(format!("duplicate {label}")));
        }
    }
    Ok(index)
}
fn validate_data(data: &ProjectData) -> Result<()> {
    checked(
        crate::types::ProjectParallelism {
            max_parallel_tasks: data.project.max_parallel_tasks,
        }
        .validate(),
    )?;
    checked(
        crate::types::ProjectAgentLimit {
            max_agents: data.project.max_agents,
        }
        .validate(),
    )?;
    if data.project.name.trim().is_empty() || data.project.name.chars().count() > 100 {
        return Err(invalid("project name must contain 1–100 characters"));
    }
    if data.ordering_version > i64::MAX as u64 {
        return Err(invalid("invalid ordering version"));
    }
    let agents = indexed(
        data.managed_agents.iter().map(|agent| (agent.id, agent)),
        "managed agent ID",
    )?;
    unique(
        data.deleted_managed_agent_ids.iter().copied(),
        "deleted managed agent ID",
    )?;
    for id in &data.deleted_managed_agent_ids {
        if !agents.get(id).is_some_and(|agent| agent.paused) {
            return Err(invalid(
                "deleted managed agent must name a retained paused owner",
            ));
        }
    }
    for agent in &data.managed_agents {
        if agent.project_id != data.project.id {
            return Err(invalid("managed agent belongs to a different project"));
        }
        let input = CreateManagedAgent {
            name: agent.name.clone(),
            model: agent.model.clone(),
            color: agent.color.clone(),
        };
        let normalized = input
            .clone()
            .normalize()
            .map_err(|error| invalid(error.to_string()))?;
        if input != normalized {
            return Err(invalid("managed agent metadata must be normalized"));
        }
    }
    let tasks = indexed(data.tasks.iter().map(|row| (row.task.id, row)), "task ID")?;
    unique(
        data.deleted_native_task_ids.iter().copied(),
        "deleted native task ID",
    )?;
    for id in &data.deleted_native_task_ids {
        if !tasks
            .get(id)
            .is_some_and(|row| row.task.owns_agent())
        {
            return Err(invalid(
                "deleted native task must name a retained agent-backed task",
            ));
        }
    }
    unique(
        data.tasks.iter().map(|r| r.ordering_position),
        "ordering position",
    )?;
    if data
        .tasks
        .windows(2)
        .any(|r| r[0].ordering_position > r[1].ordering_position)
        || data.tasks.iter().any(|r| r.ordering_position < 0)
    {
        return Err(invalid("invalid task order"));
    }
    for row in &data.tasks {
        validate_task(&row.task, data.project.id, &agents, &tasks)?;
        if row.task.status != Status::Done
            && row
                .task
                .agent_id
                .and_then(|id| agents.get(&id))
                .is_some_and(|agent| row.task.model.as_deref() != Some(agent.model.as_str()))
        {
            return Err(invalid(
                "unfinished task model differs from its named owner policy",
            ));
        }
    }
    let running: Vec<_> = data
        .tasks
        .iter()
        .map(|row| &row.task)
        .filter(|task| {
            task.native_source.is_none() && task.execution_state == ExecutionState::Running
        })
        .collect();
    if running.iter().any(|task| task.status != Status::Doing)
        || running.iter().enumerate().any(|(index, task)| {
            running[..index].iter().any(|other| {
                crate::presence::human_dependent(task)
                    || crate::presence::human_dependent(other)
                    || store::tasks_share_owner(task, other)
            })
        })
    {
        return Err(invalid(
            "running tasks have invalid status or share exclusive ownership",
        ));
    }
    validate_prerequisite_graph(&tasks)?;
    let contexts = indexed(data.contexts.iter().map(|row| (row.id, row)), "context ID")?;
    unique(data.contexts.iter().map(|r| r.ordinal), "context ordinal")?;
    unique(data.contexts.iter().map(|r| &r.name), "context name")?;
    for row in &data.contexts {
        positive(row.ordinal, "context ordinal")?;
        positive(row.revision, "context revision")?;
        if row.name.trim().is_empty()
            || row.name.chars().count() > 200
            || row.name.contains('\0')
            || row.text.len() > MAX_CONTEXT_TEXT_BYTES
            || row.text.contains('\0')
            || routing::code_digest(&row.text) != row.file_sha256
        {
            return Err(invalid("invalid context name/text/digest"));
        }
    }
    let mut assignments: BTreeMap<Uuid, BTreeSet<Uuid>> = BTreeMap::new();
    for row in &data.assignments {
        if !tasks.contains_key(&row.task_id) || !contexts.contains_key(&row.context_space_id) {
            return Err(invalid("dangling context assignment"));
        }
        if !assignments
            .entry(row.task_id)
            .or_default()
            .insert(row.context_space_id)
        {
            return Err(invalid("duplicate context assignment"));
        }
    }
    let empty = BTreeSet::new();
    for row in &data.tasks {
        let badges = unique(
            row.task.context_spaces.iter().map(|c| c.id),
            "task context reference",
        )?;
        if &badges != assignments.get(&row.task.id).unwrap_or(&empty) {
            return Err(invalid("task context references disagree with assignments"));
        }
    }
    let workflows = indexed(
        data.workflows
            .iter()
            .map(|row| ((row.id, row.revision), row)),
        "workflow revision",
    )?;
    let mut latest_workflows: BTreeMap<Uuid, &WorkflowRow> = BTreeMap::new();
    for row in &data.workflows {
        positive(row.revision, "workflow revision")?;
        checked(row.definition.validate())?;
        validate_definition_agents(&row.definition, &agents)?;
        if latest_workflows
            .get(&row.id)
            .is_none_or(|old| old.revision < row.revision)
        {
            latest_workflows.insert(row.id, row);
        }
    }
    let connections = indexed(
        data.connections.iter().map(|row| (row.id, row)),
        "connection ID",
    )?;
    let revisions = indexed(
        data.revisions
            .iter()
            .map(|row| ((row.id, row.revision), row)),
        "connection revision",
    )?;
    let mut enabled_sources = BTreeSet::new();
    for row in &data.revisions {
        if !connections.contains_key(&row.id)
            || row.id != row.snapshot.id
            || row.revision != row.snapshot.revision
        {
            return Err(invalid("connection revision identity mismatch"));
        }
        positive(row.revision, "connection revision")?;
        validate_configuration(
            &row.snapshot.configuration,
            row.snapshot.code.as_deref(),
            row.snapshot.code_sha256.as_deref(),
            true,
        )?;
    }
    let live_ref = |reference: &BoardRef| -> Result<()> {
        let valid = match reference {
            BoardRef::Task { task_id } => tasks
                .get(task_id)
                .is_some_and(|row| row.task.native_source.is_none()),
            BoardRef::Node {
                workflow_id,
                node_id,
            } => latest_workflows
                .get(workflow_id)
                .is_some_and(|w| w.definition.nodes.iter().any(|n| &n.id == node_id)),
        };
        if valid {
            Ok(())
        } else {
            Err(invalid(
                "enabled connection references a missing task/workflow node",
            ))
        }
    };
    for row in &data.connections {
        positive(row.revision, "current connection revision")?;
        if row.traversals > i64::MAX as u64 {
            return Err(invalid("invalid traversal count"));
        }
        let revision = revisions
            .get(&(row.id, row.revision))
            .ok_or_else(|| invalid("current connection revision missing"))?;
        if row.source != revision.snapshot.configuration.source {
            return Err(invalid("connection source key disagrees with revision"));
        }
        if row.enabled {
            if !enabled_sources.insert(serde_json::to_string(&row.source)?) {
                return Err(invalid("duplicate enabled connection source"));
            }
            live_ref(&row.source)?;
            for choice in &revision.snapshot.configuration.options {
                live_ref(&choice.target)?;
            }
        }
    }
    for row in &data.workflows {
        for node in &row.definition.nodes {
            if let Operation::ConnectionGate {
                connection_id,
                revision,
                ..
            } = &node.operation
            {
                let retained = revisions
                    .get(&(*connection_id, *revision))
                    .ok_or_else(|| invalid("workflow gate revision missing"))?;
                let embedded: routing::Connection =
                    serde_json::from_value(node.metadata["connection"].clone())?;
                if embedded != retained.snapshot
                    || !matches!(&embedded.configuration.source,BoardRef::Node { workflow_id,.. } if *workflow_id == row.id)
                {
                    return Err(invalid(
                        "workflow gate differs from its owned retained connection revision",
                    ));
                }
            }
        }
    }
    let runs = indexed(data.runs.iter().map(|row| (row.id, row)), "workflow run ID")?;
    for row in &data.runs {
        if row.id != row.snapshot.id
            || row.workflow_id != row.snapshot.workflow_id
            || row.revision != row.snapshot.revision
            || row.status != row.snapshot.status
            || !workflows.contains_key(&(row.workflow_id, row.revision))
        {
            return Err(invalid(
                "workflow run columns disagree with snapshot/revision",
            ));
        }
        checked(row.snapshot.definition.validate())?;
        validate_definition_agents(&row.snapshot.definition, &agents)?;
        let attempts = indexed(
            row.snapshot
                .attempts
                .iter()
                .map(|attempt| (attempt.id, attempt)),
            "run attempt ID",
        )?;
        unique(
            row.snapshot.events.iter().map(|e| e.sequence),
            "run event sequence",
        )?;
        let run = &row.snapshot;
        if !matches!(
            run.status.as_str(),
            "paused" | "running" | "waiting" | "interrupted" | "failed" | "succeeded" | "cancelled"
        ) {
            return Err(invalid("invalid workflow run status"));
        }
        let node_ids = unique(run.nodes.iter().map(|n| &n.id), "run node ID")?;
        if node_ids != run.definition.nodes.iter().map(|n| &n.id).collect() {
            return Err(invalid("run states do not match its pinned nodes"));
        }
        for node in &run.nodes {
            if node.visit == 0
                || !matches!(
                    node.status.as_str(),
                    "pending"
                        | "ready"
                        | "running"
                        | "waiting"
                        | "interrupted"
                        | "failed"
                        | "succeeded"
                        | "skipped"
                )
                || node
                    .attempt_id
                    .is_some_and(|id| attempts.get(&id).is_none_or(|a| a.node_id != node.id))
            {
                return Err(invalid("invalid workflow node state/attempt"));
            }
        }
        for attempt in &run.attempts {
            if attempt.visit == 0
                || !matches!(
                    attempt.status.as_str(),
                    "running" | "waiting" | "interrupted" | "failed" | "succeeded"
                )
                || attempt
                    .completion
                    .as_ref()
                    .is_some_and(|c| c.attempt_id != attempt.id)
                || workflows
                    .get(&(row.workflow_id, attempt.revision))
                    .is_none_or(|w| !w.definition.nodes.iter().any(|n| n.id == attempt.node_id))
            {
                return Err(invalid("invalid workflow historical attempt"));
            }
        }
        if run.events.iter().any(|e| e.sequence == 0)
            || run
                .events
                .windows(2)
                .any(|events| events[0].sequence >= events[1].sequence)
        {
            return Err(invalid("invalid workflow event order"));
        }
        if crate::types::serialized_json_size(&row.snapshot)? > crate::workflow::MAX_HISTORY_BYTES {
            return Err(invalid("workflow run exceeds history limit"));
        }
    }
    let generations = indexed(
        data.generations.iter().map(|row| (row.id, row)),
        "generation ID",
    )?;
    for row in &data.generations {
        if row.id != row.snapshot.id {
            return Err(invalid("generation identity mismatch"));
        }
        if !matches!(
            row.snapshot.status.as_str(),
            "running" | "interrupted" | "failed" | "succeeded" | "cancelled"
        ) {
            return Err(invalid("invalid generation status"));
        }
        validate_configuration(
            &row.snapshot.configuration,
            row.snapshot.code.as_deref(),
            row.snapshot.code_sha256.as_deref(),
            false,
        )?;
    }
    for config in data
        .revisions
        .iter()
        .map(|row| &row.snapshot.configuration)
        .chain(
            data.generations
                .iter()
                .map(|row| &row.snapshot.configuration),
        )
    {
        if let Some(reference) = config.code.as_ref().and_then(|c| c.repair_from.as_ref()) {
            let valid = match reference {
                RepairRef::Connection {
                    id,
                    revision,
                    sha256,
                } => revisions
                    .get(&(*id, *revision))
                    .is_some_and(|r| r.snapshot.code_sha256.as_ref() == Some(sha256)),
                RepairRef::Generation { id, sha256 } => generations
                    .get(id)
                    .is_some_and(|r| r.snapshot.code_sha256.as_ref() == Some(sha256)),
            };
            if !valid {
                return Err(invalid("code repair reference is not retained"));
            }
        }
    }
    let decisions = indexed(
        data.decisions.iter().map(|row| (row.id, row)),
        "decision ID",
    )?;
    for row in &data.decisions {
        if row.id != row.snapshot.id
            || row.connection_id != row.snapshot.connection_id
            || row.status != row.snapshot.status
            || row.run_id != row.snapshot.run_id
            || !revisions.contains_key(&(row.connection_id, row.snapshot.revision))
            || row.run_id.is_some_and(|id| !runs.contains_key(&id))
        {
            return Err(invalid("decision columns disagree with retained snapshot"));
        }
        for task in decision_tasks(&row.snapshot)? {
            validate_task(&task, data.project.id, &agents, &tasks)?;
        }
    }
    unique(
        data.decision_events.iter().map(|r| r.sequence),
        "decision event sequence",
    )?;
    for row in &data.decision_events {
        if row.sequence < 1
            || row.decision_id != row.snapshot.id
            || decisions
                .get(&row.decision_id)
                .is_none_or(|d| d.connection_id != row.snapshot.connection_id)
            || !revisions.contains_key(&(row.snapshot.connection_id, row.snapshot.revision))
        {
            return Err(invalid("invalid decision event ownership"));
        }
        for task in decision_tasks(&row.snapshot)? {
            validate_task(&task, data.project.id, &agents, &tasks)?;
        }
    }
    for decision in data
        .decisions
        .iter()
        .map(|r| &r.snapshot)
        .chain(data.decision_events.iter().map(|r| &r.snapshot))
    {
        validate_decision_agents(decision, &agents)?;
        if !matches!(
            decision.status.as_str(),
            "evaluating" | "waiting" | "interrupted" | "failed" | "resolved" | "cancelled"
        ) {
            return Err(invalid("invalid decision status"));
        }
        let connection = &revisions
            .get(&(decision.connection_id, decision.revision))
            .ok_or_else(|| invalid("decision revision missing"))?
            .snapshot;
        if decision.source != connection.configuration.source
            || decision
                .choice
                .as_ref()
                .is_some_and(|choice| !connection.configuration.allows(choice))
        {
            return Err(invalid(
                "decision source/choice differs from its pinned revision",
            ));
        }
    }
    unique(
        data.task_history.iter().map(|r| r.sequence),
        "task history sequence",
    )?;
    for row in &data.task_history {
        if row.sequence < 1
            || row.task_id != row.snapshot.id
            || !decisions.contains_key(&row.decision_id)
        {
            return Err(invalid("invalid task history ownership"));
        }
        validate_task(&row.snapshot, data.project.id, &agents, &tasks)?;
    }
    unique(data.queue_skips.iter().map(|r| r.task_id), "queue skip")?;
    for row in &data.queue_skips {
        if !tasks.contains_key(&row.task_id) || !decisions.contains_key(&row.decision_id) {
            return Err(invalid("invalid queue skip ownership"));
        }
    }
    unique(data.task_attempts.iter().map(|r| r.task_id), "task attempt")?;
    for row in &data.task_attempts {
        if !tasks.contains_key(&row.task_id) {
            return Err(invalid("invalid task attempt ownership"));
        }
    }
    unique(data.dialog_bindings.iter().copied(), "dialog binding")?;
    for id in &data.dialog_bindings {
        if tasks
            .get(id)
            .is_none_or(|r| !matches!(r.task.task_config, Some(TaskConfig::AskUser { .. })))
        {
            return Err(invalid("invalid imported dialog binding"));
        }
    }
    checked(todos_archive::validate(&data.todos, data.project.id))?;
    for list in data
        .todos
        .lists
        .iter()
        .chain(data.todos.history.iter().map(|event| &event.projection))
    {
        if let Some(owner) = &list.workflow {
            if let Some(row) = runs.get(&owner.run_id) {
                let attempt = row
                    .snapshot
                    .attempts
                    .iter()
                    .find(|attempt| attempt.id == owner.attempt_id)
                    .ok_or_else(|| {
                        invalid("todo workflow owner references a missing run attempt")
                    })?;
                if attempt.node_id != owner.node_id {
                    return Err(invalid(
                        "todo workflow owner disagrees with its run attempt node",
                    ));
                }
                let definition = if attempt.revision == row.snapshot.revision {
                    &row.snapshot.definition
                } else {
                    &workflows
                        .get(&(row.workflow_id, attempt.revision))
                        .ok_or_else(|| {
                            invalid("todo workflow owner references a missing revision")
                        })?
                        .definition
                };
                let task = definition
                    .nodes
                    .iter()
                    .find_map(|node| {
                        if node.id != owner.node_id {
                            return None;
                        }
                        match &node.operation {
                            Operation::Task { task } => Some(task),
                            _ => None,
                        }
                    })
                    .ok_or_else(|| invalid("todo workflow owner is not a task node"))?;
                for item in list.phases.iter().flat_map(|phase| &phase.items) {
                    if let Some(link) = &item.execution {
                        let authored = match &task.task_config {
                            Some(TaskConfig::TodoList { phases }) => phases
                                .iter()
                                .flat_map(|phase| &phase.items)
                                .find(|item| item.id == link.definition_item_id),
                            _ => None,
                        }
                        .ok_or_else(|| {
                            invalid("todo execution link is not in its pinned workflow definition")
                        })?;
                        if authored.content != item.content
                            || authored.execution.as_ref() != Some(&link.assignment)
                        {
                            return Err(invalid(
                                "todo execution assignment differs from its pinned definition",
                            ));
                        }
                    }
                }
            } else if data.runs.iter().any(|row| {
                row.snapshot
                    .attempts
                    .iter()
                    .any(|attempt| attempt.id == owner.attempt_id)
            }) {
                return Err(invalid("todo workflow attempt belongs to a different run"));
            }
        }
    }
    Ok(())
}

/// Separate identity domains prevent accidental remapping of user content or unrelated UUIDs.
#[derive(Default)]
struct Ids {
    tasks: BTreeMap<Uuid, Uuid>,
    agents: BTreeMap<Uuid, Uuid>,
    contexts: BTreeMap<Uuid, Uuid>,
    workflows: BTreeMap<Uuid, Uuid>,
    connections: BTreeMap<Uuid, Uuid>,
    choices: BTreeMap<Uuid, Uuid>,
    generations: BTreeMap<Uuid, Uuid>,
    runs: BTreeMap<Uuid, Uuid>,
    attempts: BTreeMap<Uuid, Uuid>,
    decisions: BTreeMap<Uuid, Uuid>,
    todo_phases: BTreeMap<Uuid, Uuid>,
    todo_items: BTreeMap<Uuid, Uuid>,
    gates: BTreeMap<(Uuid, u64), BTreeSet<String>>,
    workflow_gates: BTreeMap<Uuid, BTreeSet<String>>,
    todos: TodoIds,
}
fn mapped(map: &mut BTreeMap<Uuid, Uuid>, old: Uuid) -> Uuid {
    *map.entry(old).or_insert_with(Uuid::new_v4)
}
fn optional_id(map: &mut BTreeMap<Uuid, Uuid>, id: &mut Option<Uuid>) {
    if let Some(id) = id {
        *id = mapped(map, *id);
    }
}
fn json_id(map: &mut BTreeMap<Uuid, Uuid>, value: &mut Value) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let id: Uuid = serde_json::from_value(value.clone())?;
    *value = json!(mapped(map, id));
    Ok(())
}
fn gate_nodes(definition: &WorkflowDefinition) -> BTreeSet<String> {
    definition
        .nodes
        .iter()
        .filter(|node| matches!(node.operation, Operation::ConnectionGate { .. }))
        .map(|node| node.id.clone())
        .collect()
}
impl Ids {
    fn prepare(&mut self, data: &ProjectData) -> Result<()> {
        for agent in &data.managed_agents {
            mapped(&mut self.agents, agent.id);
        }
        // A native list may outlive its deleted execution task. Keep the task-domain
        // identity as historical evidence without reconstructing a runnable task.
        for id in data.todos.task_ids() {
            mapped(&mut self.tasks, id);
        }
        // Projections can outlive their definitions or run. Retain historical identity,
        // never recreate a deleted task/run or any execution authority.
        for list in data
            .todos
            .lists
            .iter()
            .chain(data.todos.history.iter().map(|event| &event.projection))
        {
            if let Some(owner) = &list.workflow {
                mapped(&mut self.runs, owner.run_id);
                mapped(&mut self.attempts, owner.attempt_id);
            }
            for item in list.phases.iter().flat_map(|phase| &phase.items) {
                if let Some(execution) = &item.execution {
                    mapped(&mut self.todo_items, execution.definition_item_id);
                }
            }
        }
        for row in &data.connections {
            mapped(&mut self.connections, row.id);
        }
        for row in &data.revisions {
            mapped(&mut self.connections, row.id);
            for choice in &row.snapshot.configuration.options {
                mapped(&mut self.choices, choice.id);
            }
        }
        for row in &data.generations {
            for choice in &row.snapshot.configuration.options {
                mapped(&mut self.choices, choice.id);
            }
        }
        for (workflow, revision, definition) in data
            .workflows
            .iter()
            .map(|w| (w.id, w.revision, &w.definition))
            .chain(
                data.runs
                    .iter()
                    .map(|r| (r.workflow_id, r.revision, &r.snapshot.definition)),
            )
        {
            let gates = gate_nodes(definition);
            self.workflow_gates
                .entry(workflow)
                .or_default()
                .extend(gates.iter().cloned());
            self.gates.insert((workflow, revision), gates);
            for node in &definition.nodes {
                if let Operation::ConnectionGate { connection_id, .. } = &node.operation {
                    mapped(&mut self.connections, *connection_id);
                    let connection: routing::Connection =
                        serde_json::from_value(node.metadata["connection"].clone())?;
                    for choice in &connection.configuration.options {
                        mapped(&mut self.choices, choice.id);
                    }
                }
            }
        }
        Ok(())
    }
    fn is_gate(&self, workflow: Uuid, revision: u64, node: &str) -> bool {
        self.gates
            .get(&(workflow, revision))
            .is_some_and(|gates| gates.contains(node))
    }
    fn generated(&mut self, value: &mut String) {
        if let Some(id) = value.strip_prefix("connection-") {
            let (id, suffix) = id
                .strip_suffix("-enter")
                .map_or((id, ""), |id| (id, "-enter"));
            if let Ok(id) = Uuid::parse_str(id) {
                if let Some(mapped) = self.connections.get(&id) {
                    *value = format!("connection-{mapped}{suffix}");
                }
            }
        } else if let Some(id) = value
            .strip_prefix("choice-")
            .and_then(|id| Uuid::parse_str(id).ok())
        {
            if let Some(mapped) = self.choices.get(&id) {
                *value = format!("choice-{mapped}");
            }
        }
    }
    fn choice(&mut self, value: &mut String) -> Result<()> {
        let selection = value
            .strip_prefix("selection:")
            .and_then(|mask| mask.parse::<u8>().ok())
            .is_some_and(|mask| (1..32).contains(&mask) && *value == format!("selection:{mask}"));
        if value != "normal" && value != "all" && !selection {
            let id = Uuid::parse_str(value).map_err(|_| invalid("invalid routing choice ID"))?;
            *value = mapped(&mut self.choices, id).to_string();
        }
        Ok(())
    }
    fn board(&mut self, value: &mut BoardRef) {
        match value {
            BoardRef::Task { task_id } => *task_id = mapped(&mut self.tasks, *task_id),
            BoardRef::Node {
                workflow_id,
                node_id,
            } => {
                if self
                    .workflow_gates
                    .get(workflow_id)
                    .is_some_and(|gates| gates.contains(node_id))
                {
                    self.generated(node_id);
                }
                *workflow_id = mapped(&mut self.workflows, *workflow_id);
            }
        }
    }
    fn option(&mut self, value: &mut Choice) {
        value.id = mapped(&mut self.choices, value.id);
        self.board(&mut value.target);
    }
    fn config(&mut self, config: &mut Configuration) -> Result<()> {
        self.board(&mut config.source);
        for option in &mut config.options {
            self.option(option);
        }
        if let Some(composition) = &mut config.composition {
            for condition in &mut composition.conditions {
                condition.criteria = std::mem::take(&mut condition.criteria)
                    .into_iter()
                    .map(|(id, criteria)| (mapped(&mut self.choices, id), criteria))
                    .collect();
            }
        }
        for code in config
            .code
            .iter_mut()
            .chain(config.composition.iter_mut().flat_map(|composition| {
                composition
                    .conditions
                    .iter_mut()
                    .filter_map(|condition| condition.code.as_mut())
            }))
        {
            for mapping in &mut code.mappings {
                self.choice(&mut mapping.choice)?;
            }
            if let Some(reference) = &mut code.repair_from {
                match reference {
                    RepairRef::Connection { id, .. } => *id = mapped(&mut self.connections, *id),
                    RepairRef::Generation { id, .. } => *id = mapped(&mut self.generations, *id),
                }
            }
        }
        Ok(())
    }
    fn connection(&mut self, value: &mut routing::Connection) -> Result<()> {
        value.id = mapped(&mut self.connections, value.id);
        self.config(&mut value.configuration)
    }
    fn edge(&mut self, edge: &mut Edge, gates: &BTreeSet<String>) -> Result<()> {
        self.generated(&mut edge.id);
        for source in &mut edge.sources {
            if gates.contains(source) {
                self.generated(source);
            }
        }
        if gates.contains(&edge.target) {
            self.generated(&mut edge.target);
        }
        if let Some(condition) = &mut edge.condition {
            let is_gate = gates.contains(&condition.node);
            let gate_choice = is_gate && condition.pointer == "/choice";
            if is_gate {
                self.generated(&mut condition.node);
                if let Some(id) = condition.pointer.strip_prefix("/selected/") {
                    let id = Uuid::parse_str(id)
                        .map_err(|_| invalid("invalid selected option pointer"))?;
                    condition.pointer = format!("/selected/{}", mapped(&mut self.choices, id));
                }
            }
            if gate_choice {
                let mut choice: String = serde_json::from_value(condition.equals.clone())?;
                self.choice(&mut choice)?;
                condition.equals = json!(choice);
            }
        }
        Ok(())
    }
    fn region(&mut self, region: &mut LoopRegion, gates: &BTreeSet<String>) {
        self.generated(&mut region.id);
        self.generated(&mut region.edge_id);
        for node in &mut region.nodes {
            if gates.contains(node) {
                self.generated(node);
            }
        }
    }
    fn node(&mut self, node: &mut Node, gates: &BTreeSet<String>) -> Result<()> {
        if let Operation::Task { task } = &mut node.operation {
            optional_id(&mut self.agents, &mut task.agent_id);
            self.task_config(&mut task.task_config);
        }
        if let Operation::ConnectionGate {
            connection_id,
            source_node,
            ..
        } = &mut node.operation
        {
            self.generated(&mut node.id);
            *connection_id = mapped(&mut self.connections, *connection_id);
            if gates.contains(source_node) {
                self.generated(source_node);
            }
            if let Some(value) = node.metadata.get_mut("connection") {
                let mut connection: routing::Connection = serde_json::from_value(value.clone())?;
                self.connection(&mut connection)?;
                *value = serde_json::to_value(connection)?;
            }
            if let Some(value) = node.metadata.get_mut("logical_source") {
                let mut source: BoardRef = serde_json::from_value(value.clone())?;
                self.board(&mut source);
                *value = serde_json::to_value(source)?;
            }
            if let Some(value) = node.metadata.get_mut("normal_edges") {
                let mut edges: Vec<String> = serde_json::from_value(value.clone())?;
                for edge in &mut edges {
                    self.generated(edge);
                }
                *value = json!(edges);
            }
            if let Some(value) = node.metadata.get_mut("original_edges") {
                let mut edges: Vec<Edge> = serde_json::from_value(value.clone())?;
                for edge in &mut edges {
                    self.edge(edge, gates)?;
                }
                *value = serde_json::to_value(edges)?;
            }
            if let Some(value) = node.metadata.get_mut("original_loops") {
                let mut regions: Vec<LoopRegion> = serde_json::from_value(value.clone())?;
                for region in &mut regions {
                    self.region(region, gates);
                }
                *value = serde_json::to_value(regions)?;
            }
        }
        Ok(())
    }
    fn definition(&mut self, definition: &mut WorkflowDefinition) -> Result<()> {
        let gates = gate_nodes(definition);
        for node in &mut definition.nodes {
            self.node(node, &gates)?;
        }
        for edge in &mut definition.edges {
            self.edge(edge, &gates)?;
        }
        for region in &mut definition.loops {
            self.region(region, &gates);
        }
        Ok(())
    }
    fn task_config(&mut self, config: &mut Option<TaskConfig>) {
        if let Some(TaskConfig::TodoList { phases }) = config {
            for phase in phases {
                phase.id = mapped(&mut self.todo_phases, phase.id);
                for item in &mut phase.items {
                    item.id = mapped(&mut self.todo_items, item.id);
                }
            }
        }
    }
    fn task(&mut self, task: &mut Task, project: Uuid) {
        task.execution_activity = None;
        task.id = mapped(&mut self.tasks, task.id);
        task.project_id = project;
        for id in task.prerequisite_ids.iter_mut().chain(&mut task.blocked_by) {
            *id = mapped(&mut self.tasks, *id);
        }
        optional_id(&mut self.agents, &mut task.agent_id);
        task.assigned_agent = None;
        task.agent_binding = None;
        if let Some(source) = &mut task.native_source {
            let prefix = if source.steering {
                "OMP Steering - "
            } else {
                "OMP Prompt - "
            };
            if !task.title.starts_with(prefix) {
                task.title = format!("{prefix}time unavailable");
            }
            source.activity = crate::types::NativeTaskActivity::Archived;
            if task.execution_state == ExecutionState::Running {
                task.execution_state = ExecutionState::Idle;
            }
        }
        self.task_config(&mut task.task_config);
        for context in &mut task.context_spaces {
            context.id = mapped(&mut self.contexts, context.id);
        }
    }
    fn receipt(&mut self, value: &mut Value) -> Result<()> {
        if let Some(choice) = value.get_mut("choice") {
            let mut text: String = serde_json::from_value(choice.clone())?;
            self.choice(&mut text)?;
            *choice = json!(text);
        }
        if let Some(Value::Object(selected)) = value.get_mut("selected") {
            let old = std::mem::take(selected);
            for (id, enabled) in old {
                let id = Uuid::parse_str(&id).map_err(|_| invalid("invalid selected option ID"))?;
                selected.insert(mapped(&mut self.choices, id).to_string(), enabled);
            }
        }
        for key in ["decision_id", "connection_decision_id"] {
            if let Some(id) = value.get_mut(key) {
                json_id(&mut self.decisions, id)?;
            }
        }
        Ok(())
    }
    fn run(&mut self, run: &mut WorkflowRun) -> Result<()> {
        let workflow_id = run.workflow_id;
        let gates = gate_nodes(&run.definition);
        run.id = mapped(&mut self.runs, run.id);
        run.workflow_id = mapped(&mut self.workflows, run.workflow_id);
        for node in &mut run.nodes {
            if gates.contains(&node.id) {
                if let Some(output) = &mut node.output {
                    self.receipt(output)?;
                }
                self.generated(&mut node.id);
            }
            optional_id(&mut self.attempts, &mut node.attempt_id);
        }
        for attempt in &mut run.attempts {
            let gate = self.is_gate(workflow_id, attempt.revision, &attempt.node_id);
            attempt.id = mapped(&mut self.attempts, attempt.id);
            if gate {
                self.generated(&mut attempt.node_id);
                if let Some(output) = &mut attempt.output {
                    self.receipt(output)?;
                }
            }
            if let Some(completion) = &mut attempt.completion {
                completion.attempt_id = mapped(&mut self.attempts, completion.attempt_id);
                if gate {
                    self.receipt(&mut completion.output)?;
                }
            }
        }
        let mut event_revision = run
            .events
            .first()
            .and_then(|event| event.detail.get("revision"))
            .and_then(Value::as_u64)
            .unwrap_or(run.revision);
        for event in &mut run.events {
            if event.kind == "revision_adopted" {
                event_revision = event
                    .detail
                    .get("revision")
                    .and_then(Value::as_u64)
                    .unwrap_or(event_revision);
            }
            if let Some(id) = &mut event.node_id {
                if self.is_gate(workflow_id, event_revision, id) {
                    self.generated(id);
                }
            }
            match event.kind.as_str() {
                "claimed" | "completed" => {
                    if let Some(id) = event.detail.get_mut("attempt_id") {
                        json_id(&mut self.attempts, id)?;
                    }
                }
                "edge_selected" | "edge_disabled" | "loop_back" | "control"
                | "loop_invalidated" | "invalidated" => {
                    for key in ["node_id", "edge_id", "loop_id"] {
                        if let Some(Value::String(id)) = event.detail.get_mut(key) {
                            if key != "node_id" || self.is_gate(workflow_id, event_revision, id) {
                                self.generated(id);
                            }
                        }
                    }
                    if let Some(Value::Array(nodes)) = event.detail.get_mut("nodes") {
                        for node in nodes {
                            if let Value::String(id) = node {
                                if self.is_gate(workflow_id, event_revision, id) {
                                    self.generated(id);
                                }
                            }
                        }
                    }
                    if let Some(Value::Array(sources)) = event.detail.get_mut("sources") {
                        for source in sources {
                            if let Some(Value::String(id)) = source.get_mut("node_id") {
                                if self.is_gate(workflow_id, event_revision, id) {
                                    self.generated(id);
                                }
                            }
                            if let Some(id) = source.get_mut("attempt_id") {
                                json_id(&mut self.attempts, id)?;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let loops = std::mem::take(&mut run.loop_iterations);
        for (mut id, count) in loops {
            self.generated(&mut id);
            run.loop_iterations.insert(id, count);
        }
        self.definition(&mut run.definition)
    }
    fn decision(&mut self, decision: &mut Decision, project: Uuid) -> Result<()> {
        let workflow_id = decision
            .context
            .get("workflow_id")
            .map(|value| serde_json::from_value::<Uuid>(value.clone()))
            .transpose()?;
        let revision = decision.context.get("revision").and_then(Value::as_u64);
        let gates = workflow_id
            .zip(revision)
            .and_then(|scope| self.gates.get(&scope))
            .cloned()
            .unwrap_or_default();
        decision.id = mapped(&mut self.decisions, decision.id);
        decision.connection_id = mapped(&mut self.connections, decision.connection_id);
        self.board(&mut decision.source);
        optional_id(&mut self.runs, &mut decision.run_id);
        optional_id(&mut self.attempts, &mut decision.source_attempt_id);
        if let Some(choice) = &mut decision.choice {
            self.choice(choice)?;
        }
        let context = &mut decision.context;
        if let Some(Value::String(choice)) = context.get_mut("human_choice") {
            self.choice(choice)?;
        }
        if let Some(Value::Array(ids)) = context.get_mut("selected_options") {
            for id in ids {
                json_id(&mut self.choices, id)?;
            }
        }
        if let Some(Value::Array(choices)) = context
            .get_mut("condition_receipts")
            .and_then(|receipt| receipt.get_mut("choices"))
        {
            for choice in choices {
                let Some(text) = choice.as_str() else {
                    return Err(invalid("invalid condition receipt choice"));
                };
                let mut remapped = text.to_owned();
                self.choice(&mut remapped)?;
                *choice = json!(remapped);
            }
        }
        if let Some(source) = context.get_mut("source") {
            if source.get("task_kind").is_some() {
                let mut task: Task = serde_json::from_value(source.clone())?;
                self.task(&mut task, project);
                *source = serde_json::to_value(task)?;
            } else if source.get("operation").is_some() {
                let mut node: Node = serde_json::from_value(source.clone())?;
                self.node(&mut node, &gates)?;
                *source = serde_json::to_value(node)?;
            } else if source.get("kind").is_some() {
                let mut board: BoardRef = serde_json::from_value(source.clone())?;
                self.board(&mut board);
                *source = serde_json::to_value(board)?;
            }
        }
        if let Some(value) = context.get_mut("progress") {
            let mut tasks: Vec<Task> = serde_json::from_value(value.clone())?;
            for task in &mut tasks {
                self.task(task, project);
            }
            *value = serde_json::to_value(tasks)?;
        }
        if let Some(value) = context.get_mut("options") {
            let mut options: Vec<Choice> = serde_json::from_value(value.clone())?;
            for option in &mut options {
                self.option(option);
            }
            *value = serde_json::to_value(options)?;
        }
        if let Some(value) = context.get_mut("targets") {
            let mut nodes: Vec<Node> = serde_json::from_value(value.clone())?;
            for node in &mut nodes {
                self.node(node, &gates)?;
            }
            *value = serde_json::to_value(nodes)?;
        }
        if let Some(Value::Array(ids)) = context.get_mut("skipped_task_ids") {
            for id in ids {
                json_id(&mut self.tasks, id)?;
            }
        }
        if let Some(value) = context.get_mut("run_id") {
            json_id(&mut self.runs, value)?;
        }
        if let Some(value) = context.get_mut("workflow_id") {
            json_id(&mut self.workflows, value)?;
        }
        if let Some(value) = context.get_mut("attempt_id") {
            json_id(&mut self.attempts, value)?;
        }
        if let Some(Value::String(id)) = context.get_mut("node_id") {
            if gates.contains(id) {
                self.generated(id);
            }
        }
        if let Some(Value::Object(outputs)) = context.get_mut("outputs") {
            let old = std::mem::take(outputs);
            for (mut node, mut output) in old {
                if let Some(value) = output.get_mut("run_id") {
                    json_id(&mut self.runs, value)?;
                }
                if let Some(value) = output.get_mut("attempt_id") {
                    json_id(&mut self.attempts, value)?;
                }
                let gate = workflow_id
                    .zip(output.get("revision").and_then(Value::as_u64))
                    .is_some_and(|(workflow, revision)| self.is_gate(workflow, revision, &node));
                if gate {
                    if let Some(value) = output.get_mut("output") {
                        self.receipt(value)?;
                    }
                    self.generated(&mut node);
                }
                outputs.insert(node, output);
            }
        }
        Ok(())
    }
    fn data(&mut self, data: &mut ProjectData, project: Uuid) -> Result<()> {
        data.project.id = project;
        for agent in &mut data.managed_agents {
            agent.id = mapped(&mut self.agents, agent.id);
            agent.project_id = project;
        }
        for id in &mut data.deleted_managed_agent_ids {
            *id = mapped(&mut self.agents, *id);
        }
        for row in &mut data.tasks {
            self.task(&mut row.task, project);
        }
        for id in &mut data.deleted_native_task_ids {
            *id = mapped(&mut self.tasks, *id);
        }
        for row in &mut data.contexts {
            row.id = mapped(&mut self.contexts, row.id);
        }
        for row in &mut data.assignments {
            row.task_id = mapped(&mut self.tasks, row.task_id);
            row.context_space_id = mapped(&mut self.contexts, row.context_space_id);
        }
        for row in &mut data.workflows {
            row.id = mapped(&mut self.workflows, row.id);
            self.definition(&mut row.definition)?;
        }
        for row in &mut data.runs {
            row.id = mapped(&mut self.runs, row.id);
            row.workflow_id = mapped(&mut self.workflows, row.workflow_id);
            self.run(&mut row.snapshot)?;
        }
        for row in &mut data.connections {
            row.id = mapped(&mut self.connections, row.id);
            self.board(&mut row.source);
        }
        for row in &mut data.revisions {
            row.id = mapped(&mut self.connections, row.id);
            self.connection(&mut row.snapshot)?;
        }
        for row in &mut data.generations {
            row.id = mapped(&mut self.generations, row.id);
            row.snapshot.id = mapped(&mut self.generations, row.snapshot.id);
            self.config(&mut row.snapshot.configuration)?;
        }
        for row in &mut data.decisions {
            row.id = mapped(&mut self.decisions, row.id);
            row.connection_id = mapped(&mut self.connections, row.connection_id);
            optional_id(&mut self.runs, &mut row.run_id);
            optional_id(&mut self.attempts, &mut row.gate_attempt);
            self.decision(&mut row.snapshot, project)?;
        }
        for row in &mut data.decision_events {
            row.decision_id = mapped(&mut self.decisions, row.decision_id);
            self.decision(&mut row.snapshot, project)?;
        }
        for row in &mut data.task_history {
            row.decision_id = mapped(&mut self.decisions, row.decision_id);
            row.task_id = mapped(&mut self.tasks, row.task_id);
            self.task(&mut row.snapshot, project);
        }
        for row in &mut data.queue_skips {
            row.task_id = mapped(&mut self.tasks, row.task_id);
            row.decision_id = mapped(&mut self.decisions, row.decision_id);
        }
        for row in &mut data.task_attempts {
            row.task_id = mapped(&mut self.tasks, row.task_id);
            row.attempt_id = mapped(&mut self.attempts, row.attempt_id);
        }
        for id in &mut data.dialog_bindings {
            *id = mapped(&mut self.tasks, *id);
        }
        checked(self.todos.remap(
            &mut data.todos,
            project,
            &self.tasks,
            &self.runs,
            &self.attempts,
            &self.todo_items,
        ))?;
        Ok(())
    }
}

fn unique_name(db: &Connection, table: &str, original: &str) -> Result<String> {
    // `table` is selected only by this module, never supplied by a save file.
    let maximum = if table == "context_spaces" { 200 } else { 100 };
    let mut candidate = original.to_owned();
    for suffix in 1..=MAX_ROWS {
        let exists: bool = db.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE name=?1)"),
            [&candidate],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(candidate);
        }
        let ending = format!(" ({})", suffix + 1);
        candidate = original
            .chars()
            .take(maximum - ending.chars().count())
            .collect::<String>()
            .trim_end()
            .to_owned()
            + &ending;
    }
    Err(SaveError::Conflict("No available imported name".into()))
}
fn source_extension(language: &str) -> Result<&'static str> {
    match language {
        "python" => Ok("py"),
        "javascript" => Ok("mjs"),
        "typescript" => Ok("ts"),
        "rust" => Ok("rs"),
        "shell" => Ok("sh"),
        "c" => Ok("c"),
        "cpp" => Ok("cpp"),
        "go" => Ok("go"),
        "ruby" => Ok("rb"),
        "php" => Ok("php"),
        "perl" => Ok("pl"),
        "lua" => Ok("lua"),
        "r" => Ok("R"),
        _ => Err(invalid("unsupported captured code language")),
    }
}
fn asset(directory: &Path, name: &str, text: &str) -> Result<PathBuf> {
    let path = directory.join(name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(path)
}
fn materialize_code(connection: &mut routing::Connection, assets: &Path) -> Result<()> {
    if connection.configuration.kind == routing::Kind::Composite {
        let mut parts = routing::condition_connections(connection)
            .map_err(|error| invalid(error.to_string()))?;
        let composition = connection
            .configuration
            .composition
            .as_mut()
            .expect("validated composition");
        for (index, (condition, part)) in composition
            .conditions
            .iter_mut()
            .zip(&mut parts)
            .enumerate()
        {
            if part.code.is_none() || part.configuration.code.is_none() {
                continue;
            }
            let directory = assets.join(format!("condition-{index}"));
            match DirBuilder::new().mode(0o700).create(&directory) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            materialize_code(part, &directory)?;
            File::open(&directory)?.sync_all()?;
            condition.code = part.configuration.code.take();
        }
        return Ok(());
    }
    let Some(code) = &connection.code else {
        return Ok(());
    };
    if let Some(contract) = &mut connection.configuration.code {
        let extension = if contract.language == "javascript"
            && contract.file.as_ref().is_some_and(|file| {
                Path::new(&file.path)
                    .extension()
                    .is_some_and(|ext| ext == "cjs")
            }) {
            "cjs"
        } else {
            source_extension(&contract.language)?
        };
        let root = assets.join(format!("connection-{}", connection.id));
        match DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let path = asset(
            &root,
            &format!("revision-{}.{}", connection.revision, extension),
            code,
        )?;
        File::open(&root)?.sync_all()?;
        contract.directory = Some(stored_asset_path(root)?);
        contract.file = Some(crate::routing_code::FileRef {
            path: stored_asset_path(path)?,
            sha256: routing::code_digest(code),
        });
    }
    Ok(())
}
fn update_gate_files(
    definition: &mut WorkflowDefinition,
    revisions: &BTreeMap<(Uuid, u64), routing::Connection>,
) -> Result<()> {
    for node in &mut definition.nodes {
        if let Operation::ConnectionGate {
            connection_id,
            revision,
            ..
        } = &node.operation
        {
            if let Value::Object(metadata) = &mut node.metadata {
                if let Some(connection) = revisions.get(&(*connection_id, *revision)) {
                    // Only owned file bindings change here; historical traversal/config snapshots remain exact.
                    if let Some(value) = metadata.get_mut("connection") {
                        let mut saved: routing::Connection = serde_json::from_value(value.clone())?;
                        if let (Some(saved), Some(current)) = (
                            &mut saved.configuration.code,
                            &connection.configuration.code,
                        ) {
                            saved.directory = current.directory.clone();
                            saved.file = current.file.clone();
                        }
                        if let (Some(saved), Some(current)) = (
                            &mut saved.configuration.composition,
                            &connection.configuration.composition,
                        ) {
                            for (saved, current) in
                                saved.conditions.iter_mut().zip(&current.conditions)
                            {
                                if let (Some(saved), Some(current)) =
                                    (&mut saved.code, &current.code)
                                {
                                    saved.directory = current.directory.clone();
                                    saved.file = current.file.clone();
                                }
                            }
                        }
                        *value = serde_json::to_value(saved)?;
                    }
                }
            }
        }
    }
    Ok(())
}
// File bindings are UTF-8 strings. Never commit a lossy spelling of a Unix path.
fn stored_asset_path(path: PathBuf) -> Result<String> {
    path.into_os_string().into_string().map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "import asset path cannot be represented as UTF-8",
        )
        .into()
    })
}

// The TempDir path is relative to the pinned root descriptor. Drop it first on rollback.
struct ImportAssets {
    files: tempfile::TempDir,
    _root: Directory,
}

fn stage_assets(database: &Path, data: &mut ProjectData) -> Result<Option<ImportAssets>> {
    let has_code_files = data.revisions.iter().any(|row| {
        let config = &row.snapshot.configuration;
        row.snapshot.code.is_some()
            && (config.code.is_some()
                || config.composition.as_ref().is_some_and(|composition| {
                    composition.conditions.iter().any(|part| part.code.is_some())
                }))
    });
    if data.contexts.is_empty() && !has_code_files {
        return Ok(None);
    }
    let parent = database
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let root = Directory::open(&parent.join(".project-imports"), true)?;
    let files = tempfile::Builder::new()
        .prefix("project-")
        .tempdir_in(root.anchored())?;
    let path = fs::canonicalize(files.path())?;
    for context in &mut data.contexts {
        context.file_path = stored_asset_path(asset(
            &path,
            &format!("context-{}.txt", context.id),
            &context.text,
        )?)?;
    }
    for revision in &mut data.revisions {
        materialize_code(&mut revision.snapshot, &path)?;
    }
    File::open(&path)?.sync_all()?;
    root.file.sync_all()?;
    File::open(parent)?.sync_all()?;
    Ok(Some(ImportAssets { files, _root: root }))
}

pub(crate) struct PreparedImport {
    project_id: Uuid,
    data: ProjectData,
    archive_json: Vec<String>,
}

pub(crate) fn prepare_import(directory: &Path, filename: &str) -> Result<PreparedImport> {
    validate_filename(filename)?;
    let directory = Directory::open(directory, false).map_err(|error| match error {
        SaveError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
            SaveError::NotFound("Save file not found".into())
        }
        error => error,
    })?;
    let mut snapshot = read_snapshot(&directory, filename)?;
    let source_project_id = snapshot.data.project.id;
    let project_id = Uuid::new_v4();
    let mut ids = Ids::default();
    ids.prepare(&snapshot.data)?;
    for archive in &snapshot.archives {
        ids.prepare(&archive.data)?;
    }
    ids.data(&mut snapshot.data, project_id)?;
    for archive in &mut snapshot.archives {
        ids.data(&mut archive.data, project_id)?;
    }
    // All typed metadata is decoded/remapped and validated before the write transaction or files.
    validate_snapshot(&snapshot)?;
    let archive = Archive {
        source_project_id,
        saved_at_ms: snapshot.saved_at_ms,
        data: snapshot.data.clone(),
    };
    snapshot.archives.push(archive);
    // Serialization/bounds failures must not occur after committing a project.
    let mut archive_json = Vec::with_capacity(snapshot.archives.len());
    let mut archive_bytes = 0u64;
    for archive in &snapshot.archives {
        let text = serde_json::to_string(archive)?;
        archive_bytes = archive_bytes
            .checked_add(text.len() as u64)
            .ok_or_else(|| invalid("archive size overflow"))?;
        if archive_bytes > MAX_SAVE_BYTES {
            return Err(invalid("imported history exceeds 512 MiB"));
        }
        archive_json.push(text);
    }
    Ok(PreparedImport { project_id, data: snapshot.data, archive_json })
}

pub(crate) fn import_prepared(database: &Path, prepared: PreparedImport) -> Result<LoadedProject> {
    let PreparedImport { project_id, mut data, archive_json } = prepared;
    let mut connection = connect(database)?;
    let data = &mut data;
    // Copy and sync private files before taking the shared database's write lock.
    let assets = stage_assets(database, data)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    data.project.name = unique_name(&transaction, "projects", &data.project.name)?;
    transaction.execute(
        "INSERT INTO projects(id,name,selected,ordering_version,max_parallel_tasks,max_agents) VALUES (?1,?2,0,?3,?4,?5)",
        params![
            project_id.to_string(),
            data.project.name,
            data.ordering_version,
            data.project.max_parallel_tasks,
            data.project.max_agents
        ],
    )?;
    data.project.workspace_binding = crate::project_binding::quarantine_import_db(
        &transaction,
        project_id,
        &data.project.workspace_binding,
    )
    .map_err(|error| SaveError::Internal(error.to_string()))?;
    for agent in &data.managed_agents {
        let retired = data.deleted_managed_agent_ids.contains(&agent.id);
        transaction.execute(
            "INSERT INTO managed_agents(id,project_id,name,model,color,paused,deleted,provision_pending) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                agent.id.to_string(),
                project_id.to_string(),
                agent.name,
                agent.model,
                agent.color,
                agent.paused,
                retired,
                !retired
            ],
        )?;
    }
    // Shared context ordinal defines prompt composition order, not UUID or JSON array order.
    data.contexts.sort_by_key(|context| context.ordinal);
    for context in &mut data.contexts {
        context.name = unique_name(&transaction, "context_spaces", &context.name)?;
        let ordinal: i64 = transaction.query_row(
            "SELECT next_ordinal FROM context_space_sequence WHERE id=1",
            [],
            |r| r.get(0),
        )?;
        let next = ordinal
            .checked_add(1)
            .ok_or_else(|| SaveError::Conflict("Context ordinal limit exhausted".into()))?;
        context.ordinal = ordinal
            .try_into()
            .map_err(|_| SaveError::Internal("Invalid context ordinal".into()))?;
        transaction.execute(
            "UPDATE context_space_sequence SET next_ordinal=?1 WHERE id=1",
            [next],
        )?;
        transaction.execute("INSERT INTO context_spaces(id,ordinal,name,file_path,text,file_sha256,revision) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![context.id.to_string(),ordinal,context.name,context.file_path,context.text,context.file_sha256,context.revision])?;
    }
    let mut rebound = 0;
    for row in &mut data.tasks {
        let task = &mut row.task;
        // Preserve saved blockers only in the archive. Live reads derive readiness
        // from the imported persisted graph after every task has been inserted.
        task.blocked_by.clear();
        store::hydrate_managed_agent_db(&transaction, task)
            .map_err(|error| invalid(error.to_string()))?;
        if task.native_source.is_none()
            && task.status != Status::Done
            && !data.deleted_native_task_ids.contains(&task.id)
        {
            task.execution_state = ExecutionState::Idle;
            task.execution_error = None;
            task.execution_output = None;
            task.subtasks.clear();
        }
        transaction.execute("INSERT INTO tasks(id,title,description,model,space_id,space_name,task_kind,task_config_json,subtasks_json,status,execution_state,execution_error,execution_output,project_id,ordering_position,native_source_json,images_json,loop_progress_json,agent_id,prerequisite_ids_json,trigger_mode,subagents_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)",
            params![task.id.to_string(),task.title,task.description,task.model,task.space_id,task.space_name,task.task_kind.as_str(),
                task.task_config.as_ref().map(serde_json::to_string).transpose()?,serde_json::to_string(&task.subtasks)?,
                task.status.as_str(),task.execution_state.as_str(),task.execution_error,task.execution_output,project_id.to_string(),row.ordering_position,
                task.native_source.as_ref().map(serde_json::to_string).transpose()?,serde_json::to_string(&task.images)?,
                task.loop_progress.as_ref().filter(|_| task.task_kind == crate::types::TaskKind::AgenticLoop && task.native_source.is_none()).map(serde_json::to_string).transpose()?,
                task.agent_id.map(|id| id.to_string()),serde_json::to_string(&task.prerequisite_ids)?,task.trigger_mode.as_str(),serde_json::to_string(&task.subagents)?])?;
        if matches!(task.task_config, Some(TaskConfig::AskUser { .. })) {
            transaction.execute(
                "INSERT INTO imported_dialog_bindings(project_id,task_id) VALUES (?1,?2)",
                params![project_id.to_string(), task.id.to_string()],
            )?;
            rebound += 1;
        }
    }
    for id in &data.deleted_native_task_ids {
        transaction.execute(
            "INSERT INTO native_runtime_task_deletions(task_id) VALUES(?1)",
            [id.to_string()],
        )?;
    }
    for assignment in &data.assignments {
        transaction.execute(
            "INSERT INTO task_context_spaces(task_id,context_space_id) VALUES (?1,?2)",
            params![
                assignment.task_id.to_string(),
                assignment.context_space_id.to_string()
            ],
        )?;
    }
    let revisions: BTreeMap<_, _> = data
        .revisions
        .iter()
        .map(|r| ((r.id, r.revision), r.snapshot.clone()))
        .collect();
    for row in &mut data.workflows {
        update_gate_files(&mut row.definition, &revisions)?;
        transaction.execute("INSERT INTO workflow_definitions(id,revision,definition,project_id) VALUES (?1,?2,?3,?4)",
            params![row.id.to_string(),row.revision,serde_json::to_string(&row.definition)?,project_id.to_string()])?;
    }
    for row in &data.connections {
        transaction.execute("INSERT INTO connections(id,source,revision,enabled,traversals,project_id) VALUES (?1,?2,?3,?4,?5,?6)",
            params![row.id.to_string(),serde_json::to_string(&row.source)?,row.revision,row.enabled,0,project_id.to_string()])?;
    }
    for row in &data.revisions {
        transaction.execute(
            "INSERT INTO connection_revisions(id,revision,snapshot) VALUES (?1,?2,?3)",
            params![
                row.id.to_string(),
                row.revision,
                serde_json::to_string(&row.snapshot)?
            ],
        )?;
    }
    // Generations are retained for code repair references but never retain an in-flight owner.
    for row in &mut data.generations {
        if row.snapshot.status == "running" {
            row.snapshot.status = "cancelled".into();
        }
        transaction.execute(
            "INSERT INTO connection_generations(id,snapshot,project_id) VALUES (?1,?2,?3)",
            params![
                row.id.to_string(),
                serde_json::to_string(&row.snapshot)?,
                project_id.to_string()
            ],
        )?;
    }
    todos_archive::import_db(&transaction, &data.todos)
        .map_err(|error| SaveError::Internal(error.to_string()))?;
    // Runs, decisions, attempts, receipts and queue skips exist only in the inspectable archives.
    for (sequence, text) in archive_json.iter().enumerate() {
        transaction.execute(
            "INSERT INTO project_import_archives(project_id,sequence,snapshot) VALUES (?1,?2,?3)",
            params![project_id.to_string(), sequence as i64, text],
        )?;
    }
    transaction.execute("UPDATE projects SET selected=0 WHERE selected=1", [])?;
    transaction.execute(
        "UPDATE projects SET selected=1 WHERE id=?1",
        [project_id.to_string()],
    )?;
    let project = data.project.clone();
    transaction.commit()?;
    // Before commit, TempDir compensates every ordinary failure. A crash can leave orphan assets.
    if let Some(assets) = assets {
        let _ = assets.files.keep();
    }
    let mut warnings = vec!["Loaded as a new paused project. A fresh Herdr workspace is provisioned automatically; earlier runs, attempts, decisions and outputs remain read-only history.".into(),
        "Saved workspace/session references are historical evidence, not execution authority. Commands and agents inherit the new workspace's directory. Imported AskUser conversations require explicit tab/agent configuration. Code/context files were cloned; tools, credentials and neighboring source files were not copied.".into()];
    if rebound > 0 {
        warnings.push(format!("{rebound} imported AskUser task(s) require explicit external tab/agent configuration save before execution."));
    }
    Ok(LoadedProject { project, warnings })
}

#[cfg(test)]
pub(crate) fn load(database: &Path, directory: &Path, filename: &str) -> Result<LoadedProject> {
    import_prepared(database, prepare_import(directory, filename)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        types::{AssignContextSpace, CreateContextSpace, DEFAULT_PROJECT_ID, TaskKind},
        workflow::{self, Join, StartInput},
    };

    fn task(database: &Path, title: &str) -> Task {
        store::create_in(
            database,
            DEFAULT_PROJECT_ID,
            CreateTask {
                trigger_mode: Default::default(),
                agent_id: None,
                title: title.into(),
                description: None,
                images: Vec::new(),
                prerequisite_ids: Vec::new(),
                model: None,
                space_id: None,
                space_name: None,
                task_kind: TaskKind::Standard,
                task_config: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn malformed_legacy_envelopes_refuse_before_import_and_keep_selection() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("tasks.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let source = task(&database, "Keep original");
        let before = store::projects(&database).unwrap();
        let saved = saves.join(save(&database, &saves, DEFAULT_PROJECT_ID).unwrap().filename);
        let original = fs::read(&saved).unwrap();
        for malformed in [
            json!({"format":FORMAT,"version":6,"data":false,"archives":[]}),
            json!({"format":FORMAT,"version":2,"data":{},"archives":[false]}),
        ] {
            let bytes = serde_json::to_vec(&malformed).unwrap();
            let path = saves.join("malformed.json");
            fs::write(&path, &bytes).unwrap();
            assert!(matches!(load(&database, &saves, "malformed.json"), Err(SaveError::Invalid(_))));
            assert_eq!(fs::read(path).unwrap(), bytes);
            assert_eq!(store::projects(&database).unwrap(), before);
            assert_eq!(store::get(&database, source.id).unwrap().title, source.title);
            assert!(!root.path().join(".project-imports").exists());
        }
        assert_eq!(fs::read(saved).unwrap(), original);
    }

    #[test]
    fn save_load_and_history_leave_a_missing_database_missing() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("source.db");
        let missing = root.path().join("missing.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();

        assert!(save(&missing, &saves, DEFAULT_PROJECT_ID).is_err());
        assert!(!missing.exists());
        assert!(history(&missing, DEFAULT_PROJECT_ID).is_err());
        assert!(!missing.exists());
        assert!(load(&missing, &saves, &saved.filename).is_err());
        assert!(!missing.exists());
        assert!(!root.path().join(".project-imports").exists());
    }

    #[test]
    fn parallel_project_save_preserves_cap_but_never_imports_running_authority() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("parallel-save.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        store::control_parallelism_in(
            &database,
            DEFAULT_PROJECT_ID,
            crate::types::ProjectParallelism {
                max_parallel_tasks: 2,
            },
        )
        .unwrap();
        let mut originals = Vec::new();
        for name in ["A", "B"] {
            let agent = store::create_managed_agent_in(
                &database,
                DEFAULT_PROJECT_ID,
                CreateManagedAgent {
                    name: name.into(),
                    model: "provider/model".into(),
                    color: "#123abc".into(),
                },
            )
            .unwrap();
            originals.push(
                store::create(
                    &database,
                    serde_json::from_value(json!({"title":name,"agent_id":agent.id})).unwrap(),
                )
                .unwrap(),
            );
        }
        let first = store::claim_task(&database, false).unwrap().unwrap();
        let second = store::claim_task(&database, false).unwrap().unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let file = saves.join(&saved.filename);
        let original: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let before = store::projects(&database).unwrap();
        // A live cap reduction may leave more retained attempts than the new cap.
        // Such snapshots remain valid; import still discards running authority.
        let mut draining = original.clone();
        draining["data"]["project"]["max_parallel_tasks"] = json!(1);
        let mut shared_owner = original.clone();
        shared_owner["data"]["tasks"][1]["task"]["agent_id"] = json!(originals[0].agent_id);
        for invalid in [shared_owner] {
            fs::write(&file, serde_json::to_vec(&invalid).unwrap()).unwrap();
            assert!(matches!(
                load(&database, &saves, &saved.filename),
                Err(SaveError::Invalid(_))
            ));
            assert_eq!(store::projects(&database).unwrap(), before);
            assert!(!root.path().join(".project-imports").exists());
        }
        fs::write(&file, serde_json::to_vec(&draining).unwrap()).unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        assert!(!root.path().join(".project-imports").exists());
        assert_eq!(loaded.project.max_parallel_tasks, 1);
        let imported = store::list_in(&database, loaded.project.id).unwrap();
        assert!(imported.iter().all(|task| {
            task.execution_state == ExecutionState::Idle
                && task.execution_attempt.is_none()
                && originals
                    .iter()
                    .all(|original| original.id != task.id && original.agent_id != task.agent_id)
        }));
        assert!(store::claim_task_in(&database, loaded.project.id, false).is_err());
        crate::project_binding::test_authorize(&database, loaded.project.id).unwrap();
        let admitted_a = store::claim_task_in(&database, loaded.project.id, false)
            .unwrap()
            .unwrap();
        assert!(
            store::claim_task_in(&database, loaded.project.id, false)
                .unwrap()
                .is_none()
        );
        store::control_parallelism_in(
            &database,
            loaded.project.id,
            crate::types::ProjectParallelism {
                max_parallel_tasks: 2,
            },
        )
        .unwrap();
        let admitted_b = store::claim_task_in(&database, loaded.project.id, false)
            .unwrap()
            .unwrap();
        assert_ne!(admitted_a.agent_id, admitted_b.agent_id);
        assert_ne!(admitted_a.execution_attempt, first.execution_attempt);
        assert_ne!(admitted_b.execution_attempt, second.execution_attempt);
        assert!(
            store::claim_task_in(&database, loaded.project.id, false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn invalid_import_parallelism_is_atomic_and_legacy_absence_migrates_to_serial() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("parallel-import.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let file = saves.join(&saved.filename);
        let original: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let before = store::projects(&database).unwrap();
        for cap in [json!(0), json!(17), json!(null), json!(2.5), json!("2")] {
            let mut invalid = original.clone();
            invalid["data"]["project"]["max_parallel_tasks"] = cap;
            fs::write(&file, serde_json::to_vec(&invalid).unwrap()).unwrap();
            assert!(matches!(
                load(&database, &saves, &saved.filename),
                Err(SaveError::Invalid(_))
            ));
            assert_eq!(store::projects(&database).unwrap(), before);
            assert!(!root.path().join(".project-imports").exists());
        }
        let mut legacy = original;
        legacy["data"]["project"]
            .as_object_mut()
            .unwrap()
            .remove("max_parallel_tasks");
        fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert!(matches!(
            load(&database, &saves, &saved.filename),
            Err(SaveError::Invalid(_))
        ));
        assert_eq!(store::projects(&database).unwrap(), before);
        legacy["version"] = json!(9);
        legacy["archives"] = json!([{"source_project_id":DEFAULT_PROJECT_ID,
            "saved_at_ms":legacy["saved_at_ms"],"data":legacy["data"]}]);
        fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        assert_eq!(loaded.project.max_parallel_tasks, 1);
        let db = connect(&database).unwrap();
        let archives = read_archives(&db, loaded.project.id).unwrap();
        assert!(
            archives
                .iter()
                .all(|archive| archive.data.project.max_parallel_tasks == 1)
        );
    }

    #[test]
    fn agent_limit_roundtrip_and_legacy_over_capacity_import_preserve_roster() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("agent-limit-save.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        store::control_agent_limit_in(
            &database,
            DEFAULT_PROJECT_ID,
            crate::types::ProjectAgentLimit { max_agents: 17 },
        )
        .unwrap();
        for index in 0..17 {
            store::create_managed_agent_in(
                &database,
                DEFAULT_PROJECT_ID,
                CreateManagedAgent {
                    name: format!("Retained {index}"),
                    model: "provider/model".into(),
                    color: "#123abc".into(),
                },
            )
            .unwrap();
        }
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let file = saves.join(&saved.filename);
        let original: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        assert_eq!(loaded.project.max_agents, 17);
        assert_eq!(
            store::list_managed_agents_in(&database, loaded.project.id)
                .unwrap()
                .agents
                .len(),
            17
        );
        let authorized: usize = Connection::open(&database)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM managed_agents WHERE project_id=?1 AND provision_pending=1",
                [loaded.project.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(authorized, 17, "explicit import must authorize its new owners");
        let before = store::projects(&database).unwrap();
        for cap in [json!(0), json!(65536), json!(null), json!(2.0), json!("2")] {
            let mut invalid = original.clone();
            invalid["data"]["project"]["max_agents"] = cap;
            fs::write(&file, serde_json::to_vec(&invalid).unwrap()).unwrap();
            assert!(matches!(
                load(&database, &saves, &saved.filename),
                Err(SaveError::Invalid(_))
            ));
            assert_eq!(store::projects(&database).unwrap(), before);
        }
        let mut legacy = original;
        legacy["data"]["project"]
            .as_object_mut()
            .unwrap()
            .remove("max_agents");
        fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert!(matches!(
            load(&database, &saves, &saved.filename),
            Err(SaveError::Invalid(_))
        ));
        legacy["version"] = json!(10);
        legacy["archives"] = json!([{"source_project_id":DEFAULT_PROJECT_ID,
            "saved_at_ms":legacy["saved_at_ms"],"data":legacy["data"]}]);
        fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let imported = load(&database, &saves, &saved.filename).unwrap();
        assert_eq!(imported.project.max_agents, 16);
        assert_eq!(
            store::list_managed_agents_in(&database, imported.project.id)
                .unwrap()
                .agents
                .len(),
            17
        );
        let archives = read_archives(&connect(&database).unwrap(), imported.project.id).unwrap();
        assert!(
            archives
                .iter()
                .all(|archive| archive.data.project.max_agents == 16
                    && archive.data.managed_agents.len() == 17)
        );
        assert!(matches!(
            store::create_managed_agent_in(
                &database,
                imported.project.id,
                CreateManagedAgent {
                    name: "Blocked".into(),
                    model: "provider/model".into(),
                    color: "#123abc".into(),
                }
            ),
            Err(store::StoreError::ManagedAgentConflict(_))
        ));
        assert_eq!(
            store::list_managed_agents_in(&database, DEFAULT_PROJECT_ID)
                .unwrap()
                .agents
                .len(),
            17
        );
    }

    #[test]
    fn deleted_owner_roundtrip_retains_tasks_without_recreating_roster_authority() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("deleted-owner.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let owner = store::create_managed_agent_in(
            &database,
            DEFAULT_PROJECT_ID,
            CreateManagedAgent {
                name: "Deleted".into(),
                model: "provider/model".into(),
                color: "#123abc".into(),
            },
        )
        .unwrap();
        let task: CreateTask =
            serde_json::from_value(json!({"title":"Retained result","agent_id":owner.id})).unwrap();
        let task = store::create_in(&database, DEFAULT_PROJECT_ID, task).unwrap();
        store::delete_managed_agent_in(&database, DEFAULT_PROJECT_ID, owner.id).unwrap();
        let shared = store::create_in(
            &database,
            DEFAULT_PROJECT_ID,
            serde_json::from_value(json!({"title":"Retired shared task","model":"provider/model"}))
                .unwrap(),
        )
        .unwrap();
        store::retire_native_runtime_tasks(
            &database,
            DEFAULT_PROJECT_ID,
            &shared.agent_slot(),
            Uuid::new_v4(),
            std::slice::from_ref(&shared),
        )
        .unwrap();
        assert!(
            store::claim_task_in(&database, DEFAULT_PROJECT_ID, true)
                .unwrap()
                .is_none()
        );
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        let snapshot = store::snapshot_in(&database, loaded.project.id).unwrap();
        assert!(snapshot.managed_agents.is_empty());
        let retained = snapshot
            .tasks
            .iter()
            .find(|row| row.title == task.title)
            .unwrap();
        assert_ne!(retained.id, task.id);
        let deleted = retained.assigned_agent.as_ref().unwrap();
        assert!(deleted.paused);
        assert_ne!(deleted.id, owner.id);
        let authorized: bool = Connection::open(&database)
            .unwrap()
            .query_row(
                "SELECT provision_pending FROM managed_agents WHERE id=?1",
                [deleted.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!authorized, "import must not provision a retired owner");
        assert!(matches!(
            store::get_managed_agent_in(&database, loaded.project.id, deleted.id),
            Err(store::StoreError::ManagedAgentNotFound)
        ));
        crate::project_binding::test_authorize(&database, loaded.project.id).unwrap();
        assert!(
            store::claim_task_in(&database, loaded.project.id, true)
                .unwrap()
                .is_none(),
            "Play must not revive a deleted shared runtime after import"
        );
        let shared = snapshot
            .tasks
            .iter()
            .find(|row| row.title == shared.title)
            .unwrap();
        store::update_in(
            &database,
            loaded.project.id,
            shared.id,
            serde_json::from_value(json!({"title":"Edited retained history"})).unwrap(),
        )
        .unwrap();
        assert!(
            store::claim_task_in(&database, loaded.project.id, true)
                .unwrap()
                .is_none(),
            "editing retained text must not authorize replacement execution"
        );
        store::set_status_in(&database, loaded.project.id, shared.id, Status::Todo).unwrap();
        assert_eq!(
            store::claim_task_in(&database, loaded.project.id, true)
                .unwrap()
                .unwrap()
                .id,
            shared.id,
            "explicit task requeue may create a new shared runtime"
        );
    }

    #[test]
    fn roster_roundtrip_remaps_tasks_workflows_runs_and_ignores_stale_projection_authority() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("roster.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let first = store::create_managed_agent_in(
            &database,
            DEFAULT_PROJECT_ID,
            CreateManagedAgent {
                name: "First".into(),
                model: "provider/model".into(),
                color: "#123abc".into(),
            },
        )
        .unwrap();
        let second = store::create_managed_agent_in(
            &database,
            DEFAULT_PROJECT_ID,
            CreateManagedAgent {
                name: "Second".into(),
                model: "provider/model".into(),
                color: "#def456".into(),
            },
        )
        .unwrap();
        let unused = store::create_managed_agent_in(
            &database,
            DEFAULT_PROJECT_ID,
            CreateManagedAgent {
                name: "Unused".into(),
                model: "provider/model".into(),
                color: "#aabbcc".into(),
            },
        )
        .unwrap();
        store::control_managed_agent_in(
            &database,
            DEFAULT_PROJECT_ID,
            first.id,
            crate::types::ControlManagedAgent { playing: false },
        )
        .unwrap();
        let authored: CreateTask =
            serde_json::from_value(json!({"title":"Assigned","agent_id":first.id})).unwrap();
        let original = store::create(&database, authored).unwrap();
        let prerequisite = store::create(
            &database,
            serde_json::from_value(json!({"title":"Prerequisite","agent_id":second.id})).unwrap(),
        )
        .unwrap();
        // A dependent may precede its prerequisite in the canonical saved order.
        store::update_in(
            &database,
            DEFAULT_PROJECT_ID,
            original.id,
            serde_json::from_value(
                json!({"title":original.title,"prerequisite_ids":[prerequisite.id]}),
            )
            .unwrap(),
        )
        .unwrap();
        let definition = WorkflowDefinition {
            name: "Assigned workflow".into(),
            nodes: vec![Node {
                id: "named".into(),
                title: "Named".into(),
                operation: Operation::Task {
                    task: serde_json::from_value(json!({
                        "title":"Workflow task","agent_id":second.id
                    }))
                    .unwrap(),
                },
                metadata: json!({"opaque_agent_id":first.id}),
            }],
            edges: vec![],
            loops: vec![],
            max_steps: 10,
            time_limit_seconds: 100,
            metadata: json!({}),
        };
        let flow = workflow::create_in(&database, DEFAULT_PROJECT_ID, definition).unwrap();
        workflow::start_in(
            &database,
            DEFAULT_PROJECT_ID,
            flow.id,
            StartInput { inputs: json!({}) },
        )
        .unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let saved_path = saves.join(&saved.filename);
        let mut value: Value = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
        // A projection may be stale or hostile; the authoritative roster wins.
        value["data"]["tasks"][0]["task"]["assigned_agent"] = json!({
            "id":Uuid::new_v4(), "project_id":Uuid::new_v4(),
            "name":"Forged", "model":"other/model", "color":"#000000", "paused":false
        });
        // Saved execution/readiness projections must never authorize imported work.
        value["data"]["tasks"][0]["task"]["status"] = json!("doing");
        value["data"]["tasks"][0]["task"]["execution_state"] = json!("running");
        value["data"]["tasks"][0]["task"]["blocked_by"] = json!([]);
        fs::write(&saved_path, serde_json::to_vec(&value).unwrap()).unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        let board = store::snapshot_in(&database, loaded.project.id).unwrap();
        let mapped_first = board
            .managed_agents
            .iter()
            .find(|agent| agent.name == first.name)
            .unwrap();
        let mapped_second = board
            .managed_agents
            .iter()
            .find(|agent| agent.name == second.name)
            .unwrap();
        assert_ne!(mapped_first.id, first.id);
        assert_ne!(mapped_second.id, second.id);
        assert_ne!(mapped_first.id, mapped_second.id);
        assert_eq!(mapped_first.color, first.color);
        assert_eq!(mapped_second.color, second.color);
        assert!(mapped_first.paused);
        assert!(!mapped_second.paused);
        assert!(
            board
                .managed_agents
                .iter()
                .any(|agent| agent.name == unused.name && agent.id != unused.id)
        );
        let imported_task = &board.tasks[0];
        assert_ne!(imported_task.id, original.id);
        assert_eq!(imported_task.agent_id, Some(mapped_first.id));
        assert_eq!(imported_task.assigned_agent.as_ref(), Some(mapped_first));
        assert_eq!(imported_task.agent_binding, None);
        let imported_prerequisite = board
            .tasks
            .iter()
            .find(|task| task.title == prerequisite.title)
            .unwrap();
        assert_ne!(imported_prerequisite.id, prerequisite.id);
        assert_eq!(imported_prerequisite.agent_id, Some(mapped_second.id));
        assert_eq!(imported_task.prerequisite_ids, [imported_prerequisite.id]);
        assert_eq!(imported_task.blocked_by, [imported_prerequisite.id]);
        assert_eq!(imported_task.execution_state, ExecutionState::Idle);
        assert_eq!(imported_task.execution_attempt, None);
        assert!(
            board
                .managed_agents
                .iter()
                .all(|agent| agent.project_id == loaded.project.id)
        );
        let db = connect(&database).unwrap();
        let imported = read_data(&db, loaded.project.id).unwrap();
        let Operation::Task { task: node_task } =
            &imported.workflows[0].definition.nodes[0].operation
        else {
            panic!()
        };
        assert_eq!(node_task.agent_id, Some(mapped_second.id));
        assert_eq!(
            imported.workflows[0].definition.nodes[0].metadata["opaque_agent_id"],
            json!(first.id)
        );
        let archives = read_archives(&db, loaded.project.id).unwrap();
        let archived = &archives.last().unwrap().data;
        assert_eq!(archived.tasks[0].task.agent_id, Some(mapped_first.id));
        assert_eq!(archived.tasks[0].task.assigned_agent, None);
        assert_eq!(
            archived.tasks[0].task.prerequisite_ids,
            [imported_prerequisite.id]
        );
        assert!(archived.tasks[0].task.blocked_by.is_empty());
        assert_eq!(
            archived.tasks[0].task.execution_state,
            ExecutionState::Running
        );
        assert!(imported.runs.is_empty() && imported.task_attempts.is_empty());
        assert!(
            archived
                .managed_agents
                .iter()
                .find(|agent| agent.id == mapped_first.id)
                .unwrap()
                .paused
        );
        let Operation::Task { task: historical } =
            &archived.runs[0].snapshot.definition.nodes[0].operation
        else {
            panic!()
        };
        assert_eq!(historical.agent_id, Some(mapped_second.id));
        let live_runtimes: u64 = db
            .query_row(
                "SELECT COUNT(*) FROM project_managed_runtimes WHERE project_id=?1",
                [loaded.project.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(live_runtimes, 0);
        let again = save(&database, &saves, loaded.project.id).unwrap();
        let reloaded = load(&database, &saves, &again.filename).unwrap();
        let reloaded_board = store::snapshot_in(&database, reloaded.project.id).unwrap();
        let newest = reloaded_board
            .managed_agents
            .iter()
            .find(|agent| agent.name == first.name)
            .unwrap();
        assert_ne!(newest.id, mapped_first.id);
        assert_eq!(reloaded_board.tasks[0].agent_id, Some(newest.id));
        assert!(newest.paused);
        let newest_prerequisite = reloaded_board
            .tasks
            .iter()
            .find(|task| task.title == prerequisite.title)
            .unwrap();
        assert_ne!(newest_prerequisite.id, imported_prerequisite.id);
        assert_ne!(newest_prerequisite.id, prerequisite.id);
        assert_eq!(
            reloaded_board.tasks[0].prerequisite_ids,
            [newest_prerequisite.id]
        );
        assert_eq!(reloaded_board.tasks[0].blocked_by, [newest_prerequisite.id]);
    }

    #[test]
    fn imports_reject_invalid_roster_references_before_creating_projects() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("roster-invalid.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let agent = store::create_managed_agent_in(
            &database,
            DEFAULT_PROJECT_ID,
            CreateManagedAgent {
                name: "Owner".into(),
                model: "provider/model".into(),
                color: "#aabbcc".into(),
            },
        )
        .unwrap();
        store::create(
            &database,
            serde_json::from_value(json!({"title":"Task","agent_id":agent.id})).unwrap(),
        )
        .unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let value: Value =
            serde_json::from_slice(&fs::read(saves.join(&saved.filename)).unwrap()).unwrap();
        let before = store::projects(&database).unwrap();
        for (pointer, replacement) in [
            ("/data/tasks/0/task/agent_id", json!(Uuid::new_v4())),
            ("/data/tasks/0/task/model", json!("provider/conflict")),
            ("/data/managed_agents/0/project_id", json!(Uuid::new_v4())),
            ("/data/managed_agents", json!([])),
        ] {
            let mut invalid = value.clone();
            *invalid.pointer_mut(pointer).unwrap() = replacement;
            fs::write(
                saves.join("invalid.json"),
                serde_json::to_vec(&invalid).unwrap(),
            )
            .unwrap();
            assert!(load(&database, &saves, "invalid.json").is_err());
            assert_eq!(store::projects(&database).unwrap(), before);
        }
        let mut historical = value;
        historical["data"]["tasks"][0]["task"]["status"] = json!("done");
        historical["data"]["managed_agents"][0]["model"] = json!("provider/new-policy");
        fs::write(
            saves.join("historical.json"),
            serde_json::to_vec(&historical).unwrap(),
        )
        .unwrap();
        let imported = load(&database, &saves, "historical.json").unwrap();
        let tasks = store::list_in(&database, imported.project.id).unwrap();
        assert_eq!(tasks[0].model.as_deref(), Some("provider/model"));
        assert_eq!(
            store::list_managed_agents_in(&database, imported.project.id)
                .unwrap()
                .agents[0]
                .model,
            "provider/new-policy"
        );
    }

    #[test]
    fn version_seven_rosters_and_historical_projections_default_to_permitted() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("legacy-agent-pause.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let agent = store::create_managed_agent_in(
            &database,
            DEFAULT_PROJECT_ID,
            CreateManagedAgent {
                name: "Legacy owner".into(),
                model: "provider/model".into(),
                color: "#123abc".into(),
            },
        )
        .unwrap();
        store::control_managed_agent_in(
            &database,
            DEFAULT_PROJECT_ID,
            agent.id,
            crate::types::ControlManagedAgent { playing: false },
        )
        .unwrap();
        store::create(
            &database,
            serde_json::from_value(json!({"title":"Legacy task","agent_id":agent.id})).unwrap(),
        )
        .unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let path = saves.join(&saved.filename);
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["version"] = json!(7);
        value["data"]["managed_agents"][0]
            .as_object_mut()
            .unwrap()
            .remove("paused");
        value["data"]["tasks"][0]["task"]["assigned_agent"]
            .as_object_mut()
            .unwrap()
            .remove("paused");
        value["archives"] = json!([{
            "source_project_id":DEFAULT_PROJECT_ID,
            "saved_at_ms":value["saved_at_ms"],
            "data":value["data"]
        }]);
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let decoded =
            read_snapshot(&Directory::open(&saves, false).unwrap(), &saved.filename).unwrap();
        assert!(!decoded.data.managed_agents[0].paused);
        assert!(!decoded.archives[0].data.managed_agents[0].paused);
        assert!(
            !decoded.archives[0].data.tasks[0]
                .task
                .assigned_agent
                .as_ref()
                .unwrap()
                .paused
        );
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        let board = store::snapshot_in(&database, loaded.project.id).unwrap();
        let imported = &board.managed_agents[0];
        assert!(!imported.paused);
        assert_ne!(imported.id, agent.id);
        assert_eq!(board.tasks[0].assigned_agent.as_ref(), Some(imported));
        let archives = read_archives(&connect(&database).unwrap(), loaded.project.id).unwrap();
        assert!(archives.iter().all(|archive| {
            archive.data.managed_agents[0].id == imported.id
                && !archive.data.managed_agents[0].paused
        }));
        assert!(
            store::get_managed_agent_in(&database, DEFAULT_PROJECT_ID, agent.id)
                .unwrap()
                .paused
        );
    }

    #[test]
    fn legacy_save_without_roster_stays_in_shared_model_mode() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("legacy-roster.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let original = task(&database, "Shared");
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let path = saves.join(&saved.filename);
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["data"]
            .as_object_mut()
            .unwrap()
            .remove("managed_agents");
        let legacy_task = value["data"]["tasks"][0]["task"].as_object_mut().unwrap();
        legacy_task.remove("agent_id");
        legacy_task.remove("prerequisite_ids");
        legacy_task.remove("blocked_by");
        value["archives"] = json!([{
            "source_project_id":DEFAULT_PROJECT_ID,
            "saved_at_ms":value["saved_at_ms"],
            "data":value["data"]
        }]);
        for version in [8, 6] {
            value["version"] = json!(version);
            fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            let loaded = load(&database, &saves, &saved.filename).unwrap();
            let board = store::snapshot_in(&database, loaded.project.id).unwrap();
            assert!(board.managed_agents.is_empty());
            assert_eq!(board.tasks[0].agent_id, None);
            assert_eq!(board.tasks[0].assigned_agent, None);
            assert_ne!(board.tasks[0].id, original.id);
            assert!(board.tasks[0].prerequisite_ids.is_empty());
            assert!(board.tasks[0].blocked_by.is_empty());
            let archives = read_archives(&connect(&database).unwrap(), loaded.project.id).unwrap();
            assert!(archives.iter().all(|archive| {
                let task = &archive.data.tasks[0].task;
                task.id == board.tasks[0].id
                    && task.prerequisite_ids.is_empty()
                    && task.blocked_by.is_empty()
            }));
        }
    }
    fn human(source: BoardRef, target: BoardRef) -> Configuration {
        Configuration {
            composition: None,
            source,
            kind: routing::Kind::Human,
            description: "Choose next".into(),
            model: None,
            space_id: None,
            human_message_mode: routing::HumanMessageMode::Written,
            normal_label: None,
            options: vec![Choice {
                id: Uuid::new_v4(),
                target,
                label: "Continue".into(),
                condition: None,
            }],
            max_traversals: 12,
            timeout_seconds: 100,
            code: None,
        }
    }
    fn save_connection(database: &Path, configuration: Configuration) -> routing::Connection {
        routing::save_in(
            database,
            DEFAULT_PROJECT_ID,
            None,
            routing::SaveBody {
                expected_revision: None,
                configuration,
                generation_id: None,
                approve_code: false,
                replay_native_tasks: false,
            },
        )
        .unwrap()
    }

    #[test]
    fn imported_loop_progress_remains_historical_until_a_fresh_claim() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("loop-save.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let task = store::create(
            &database,
            serde_json::from_value(json!({
                "title":"Loop", "model":"provider/model", "task_kind":"agentic_loop",
                "task_config":{"type":"agentic_loop","loop_pattern":"autonomous",
                    "end_condition":"Verified","time_limit_minutes":10,"max_iterations":10}
            }))
            .unwrap(),
        )
        .unwrap();
        let observed = crate::types::LoopProgress {
            iteration: 7,
            elapsed_ms: 42_000,
        };
        let admitted = store::claim_task(&database, false).unwrap().unwrap();
        let attempt = admitted.execution_attempt.unwrap();
        store::save_loop_progress(&database, task.project_id, task.id, attempt, observed).unwrap();
        let child = crate::types::TaskSubagent { id: "Probe".into(), agent: "sonic".into(), task: "Read input".into(),
            status: crate::types::SubagentStatus::Failed, result: Some("File unavailable".into()) };
        store::save_subagents(&database, task.project_id, task.id, attempt, std::slice::from_ref(&child)).unwrap();
        store::retry_execution(&database, task.id, attempt, "Iteration limit").unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        let archived = store::list_in(&database, loaded.project.id)
            .unwrap()
            .remove(0);
        assert_ne!(archived.id, task.id);
        assert_eq!(archived.execution_state, ExecutionState::Idle);
        assert_eq!(archived.loop_progress, Some(observed));
        assert_eq!(archived.subagents.as_slice(), std::slice::from_ref(&child));
        crate::project_binding::test_authorize(&database, loaded.project.id).unwrap();
        let claimed = store::claim_task_in(&database, loaded.project.id, false)
            .unwrap()
            .unwrap();
        assert_eq!(claimed.id, archived.id);
        assert_eq!(claimed.loop_progress, None);
        assert!(claimed.subagents.is_empty());
        assert!(store::save_subagents(&database, loaded.project.id, claimed.id, attempt, &[child]).is_err());
        assert!(!store::save_loop_progress(
            &database, loaded.project.id, claimed.id, attempt, observed,
        ).unwrap());
        assert_eq!(
            store::get_in(&database, loaded.project.id, claimed.id)
                .unwrap()
                .loop_progress,
            None,
        );
        assert_eq!(
            store::get(&database, task.id).unwrap().loop_progress,
            Some(observed)
        );
    }

    #[test]
    fn legacy_native_failure_is_done_in_imported_board_and_nested_archives() {
        use crate::types::NativeTaskActivity;

        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("failed-native-save.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let mut failed =
            store::test_native_observation(&database, DEFAULT_PROJECT_ID, "session", "steer", true);
        failed.source.steering = true;
        failed.source.parent_prompt_id = Some("root".into());
        failed.source.activity = NativeTaskActivity::Offline;
        failed.title = "OMP Steering - Nov 4, 14:32".into();
        failed.execution_state = ExecutionState::Failed;
        failed.execution_error = Some("Aborted\nexact detail".into());
        let mut source = failed.source.clone();
        store::upsert_native_observations(&database, DEFAULT_PROJECT_ID, &[failed]).unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let file = saves.join(&saved.filename);
        let mut snapshot: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        snapshot["archives"] = json!([{
            "source_project_id": DEFAULT_PROJECT_ID,
            "saved_at_ms": snapshot["saved_at_ms"],
            "data": snapshot["data"],
        }]);
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        fs::write(&file, &bytes).unwrap();

        let loaded = load(&database, &saves, &saved.filename).unwrap();
        assert_eq!(fs::read(file).unwrap(), bytes);
        let board = store::list_in(&database, loaded.project.id).unwrap();
        let card = &board[0];
        source.activity = NativeTaskActivity::Archived;
        assert_eq!(card.native_source.as_ref(), Some(&source));
        assert_eq!((card.status, card.execution_state), (Status::Done, ExecutionState::Failed));
        assert_eq!(card.execution_error.as_deref(), Some("Aborted\nexact detail"));
        assert_eq!(card.execution_output, None);
        let archives = read_archives(&connect(&database).unwrap(), loaded.project.id).unwrap();
        assert_eq!(archives.len(), 2);
        for archive in archives {
            assert_eq!(archive.data.tasks[0].task, *card);
            assert_eq!(archive.data.tasks[0].ordering_position, 0);
        }
    }

    #[test]
    fn initialization_repairs_archived_board_rows_without_rewriting_captured_evidence() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("legacy-archives.db");
        let db = Connection::open(&path).unwrap();
        initialize(&db).unwrap(); // Legacy archive tables; no migration stamp.
        let native = json!({"native_source":{"activity":"archived","prompt_id":"p"},
            "status":"doing","execution_state":"failed","execution_error":"limit\nreached"});
        let mut archive = json!({"data":{
            "tasks":[{"task":native,"ordering_position":0},
                     {"task":{"native_source":null,"status":"doing","execution_state":"failed"},"ordering_position":1}],
            "decisions":[{"snapshot":{"context":{"outputs":native}}}]
        }});
        let mut retired = archive.clone();
        retired["archives"] = json!([archive]);
        db.execute("INSERT INTO project_import_archives VALUES('active',1,?1)", [archive.to_string()]).unwrap();
        db.execute("INSERT INTO retired_project_history VALUES('retired',?1)", [retired.to_string()]).unwrap();
        archive["data"]["tasks"][0]["task"]["status"] = json!("done");
        retired["data"]["tasks"][0]["task"]["status"] = json!("done");
        retired["archives"] = json!([archive]);
        for _ in 0..2 {
            store::initialize(&path).unwrap();
            assert_eq!(db.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0)).unwrap(), 1);
            for (table, expected) in [
                ("project_import_archives", &archive),
                ("retired_project_history", &retired),
            ] {
                let actual: Value = db.query_row(&format!("SELECT snapshot FROM {table}"), [], |r| sql_json(r, 0)).unwrap();
                assert_eq!(&actual, expected);
            }
        }
    }

    #[test]
    fn imported_native_observations_remain_archived_and_do_not_own_live_prompt_ids() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("native-save.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let mut observation = store::test_native_observation(
            &database,
            DEFAULT_PROJECT_ID,
            "session",
            "prompt",
            true,
        );
        observation.description = Some("Native prompt text\n".repeat(400));
        observation.images = vec![crate::types::TaskImage {
            kind: "image".into(),
            data: "AQID".into(),
            mime_type: "image/png".into(),
        }];
        observation.execution_output = Some("Partial native evidence".into());
        observation.source.steering = true;
        observation.source.parent_prompt_id = Some("original-native-parent".into());
        observation.title = "OMP Steering - Nov 4, 14:32".into();
        store::upsert_native_observations(&database, DEFAULT_PROJECT_ID, &[observation]).unwrap();
        let native = store::list(&database).unwrap().remove(0);
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        let archived = store::list_in(&database, loaded.project.id)
            .unwrap()
            .remove(0);
        assert_ne!(archived.id, native.id);
        assert_eq!(
            archived.native_source.as_ref().unwrap().activity,
            crate::types::NativeTaskActivity::Archived
        );
        assert_eq!(archived.description, native.description);
        assert_eq!(archived.images, native.images);
        assert_eq!(archived.title, native.title);
        assert_eq!(archived.execution_output, native.execution_output);
        assert!(archived.native_source.as_ref().unwrap().steering);
        assert_eq!(
            archived
                .native_source
                .as_ref()
                .unwrap()
                .parent_prompt_id
                .as_deref(),
            Some("original-native-parent")
        );
        assert!(!archived.owns_agent());
        let replay = store::duplicate_in(&database, loaded.project.id, archived.id).unwrap();
        assert_eq!(replay.description, archived.description);
        assert_eq!(replay.images, archived.images);
        assert_eq!(replay.model, archived.model);
        assert!(replay.native_source.is_none());
        assert!(replay.owns_agent());
        assert_eq!(replay.status, Status::Todo);
        store::delete_in(&database, loaded.project.id, replay.id).unwrap();
        crate::project_binding::test_authorize(&database, loaded.project.id).unwrap();
        assert!(
            store::claim_task_in(&database, loaded.project.id, true)
                .unwrap()
                .is_none()
        );
        store::mark_native_observations_offline(&database, &[], "Disconnected", &[]).unwrap();
        assert_eq!(
            store::get_in(&database, loaded.project.id, archived.id).unwrap(),
            archived
        );
        store::delete_project(&database, DEFAULT_PROJECT_ID).unwrap();
        let mut live =
            store::test_native_observation(&database, loaded.project.id, "session", "prompt", true);
        // Rebinding can point a saved project at precisely its historical native
        // session: archived row identity must still not be revived or overwritten.
        let mut project = crate::project_binding::project(&database, loaded.project.id).unwrap();
        let original = native.native_source.as_ref().unwrap();
        project.workspace_binding.endpoint = Some(original.endpoint.clone());
        project.workspace_binding.durable_id = Some(original.workspace_durable_id);
        live.source.endpoint = original.endpoint.clone();
        live.source.workspace_durable_id = original.workspace_durable_id;
        let db = connect(&database).unwrap();
        db.execute(
            "UPDATE project_workspace_bindings SET endpoint=?2,binding=?3 WHERE project_id=?1",
            params![
                loaded.project.id.to_string(),
                original.endpoint,
                serde_json::to_string(&project.workspace_binding).unwrap()
            ],
        )
        .unwrap();
        store::upsert_native_observations(&database, loaded.project.id, &[live]).unwrap();
        let rows = store::list_in(&database, loaded.project.id).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], archived);
        assert_ne!(rows[1].id, archived.id);
        assert_eq!(
            rows[1].native_source.as_ref().unwrap().activity,
            crate::types::NativeTaskActivity::Working
        );
        assert!(
            store::claim_task_in(&database, loaded.project.id, true)
                .unwrap()
                .is_none()
        );
        let resaved = save(&database, &saves, loaded.project.id).unwrap();
        let reloaded = load(&database, &saves, &resaved.filename).unwrap();
        let rows = store::list_in(&database, reloaded.project.id).unwrap();
        assert!(
            rows.iter()
                .all(|task| task.native_source.as_ref().unwrap().activity
                    == crate::types::NativeTaskActivity::Archived)
        );
    }

    #[test]
    fn remapped_gates_and_archived_receipts_never_become_execution_owners() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("tasks.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let done = task(&database, "Completed source");
        let prerequisite = task(&database, "Historical prerequisite");
        store::set_status_in(&database, DEFAULT_PROJECT_ID, prerequisite.id, Status::Done).unwrap();
        let done = store::update_in(
            &database,
            DEFAULT_PROJECT_ID,
            done.id,
            serde_json::from_value(json!({
                "title":done.title,
                "images":[{"type":"image","data":"AQID","mimeType":"image/png"}],
                "prerequisite_ids":[prerequisite.id]
            }))
            .unwrap(),
        )
        .unwrap();
        let todo = task(&database, "Next destination");
        let code_task = task(&database, "Code source");
        store::update_in(
            &database,
            DEFAULT_PROJECT_ID,
            todo.id,
            serde_json::from_value(json!({"title":todo.title,"prerequisite_ids":[code_task.id]}))
                .unwrap(),
        )
        .unwrap();
        let source_path = root.path().join("source.cjs");
        let source = format!(
            "process.stdout.write(JSON.stringify(true)); // opaque {done_id}",
            done_id = done.id
        );
        fs::write(&source_path, &source).unwrap();
        let mut coded = human(
            BoardRef::Task {
                task_id: code_task.id,
            },
            BoardRef::Task { task_id: todo.id },
        );
        coded.kind = routing::Kind::LinkedCode;
        coded.code = Some(crate::routing_code::CodeConfiguration {
            language: "javascript".into(),
            entrypoint: "program".into(),
            directory: None,
            file: Some(crate::routing_code::FileRef {
                path: source_path.to_string_lossy().into_owned(),
                sha256: String::new(),
            }),
            repair_from: None,
            returns: vec![json!(true)],
            mappings: vec![crate::routing_code::ReturnMapping {
                value: json!(true),
                choice: coded.options[0].id.to_string(),
            }],
        });
        let coded = routing::save_in(
            &database,
            DEFAULT_PROJECT_ID,
            None,
            routing::SaveBody {
                expected_revision: None,
                configuration: coded,
                generation_id: None,
                approve_code: true,
                replay_native_tasks: false,
            },
        )
        .unwrap();
        let mut repair_config = coded.configuration.clone();
        repair_config.kind = routing::Kind::PreCoded;
        repair_config.model = Some("provider/model".into());
        repair_config.space_id = Some("external-space".into());
        repair_config.code.as_mut().unwrap().repair_from = Some(RepairRef::Connection {
            id: coded.id,
            revision: coded.revision,
            sha256: coded.code_sha256.clone().unwrap(),
        });
        let generation = Generation {
            id: Uuid::new_v4(),
            status: "running".into(),
            configuration: repair_config,
            code: None,
            code_sha256: None,
            error: None,
        };
        let connection = save_connection(
            &database,
            human(
                BoardRef::Task { task_id: done.id },
                BoardRef::Task { task_id: todo.id },
            ),
        );
        store::set_status_in(&database, DEFAULT_PROJECT_ID, done.id, Status::Doing).unwrap();
        let admitted = store::claim_task_in(&database, DEFAULT_PROJECT_ID, false)
            .unwrap()
            .unwrap();
        store::finish_execution_in(
            &database,
            DEFAULT_PROJECT_ID,
            done.id,
            admitted.execution_attempt.unwrap(),
            true,
            "retained output",
            None,
            &["retained subtask".into()],
            false,
        )
        .unwrap();
        connect(&database)
            .unwrap()
            .execute(
                "INSERT INTO connection_generations(id,snapshot,project_id) VALUES (?1,?2,?3)",
                params![
                    generation.id.to_string(),
                    serde_json::to_string(&generation).unwrap(),
                    DEFAULT_PROJECT_ID.to_string()
                ],
            )
            .unwrap();
        // Captured prerequisite identities can outlive both the authored edge and
        // the referenced task. Import must preserve evidence without reviving it.
        store::update_in(
            &database,
            DEFAULT_PROJECT_ID,
            done.id,
            serde_json::from_value(json!({"title":done.title,"prerequisite_ids":[]})).unwrap(),
        )
        .unwrap();
        store::delete_in(&database, DEFAULT_PROJECT_ID, prerequisite.id).unwrap();

        let definition = WorkflowDefinition {
            name: "Routing graph".into(),
            nodes: ["a", "b", "c"]
                .into_iter()
                .map(|id| Node {
                    id: id.into(),
                    title: id.into(),
                    operation: Operation::Value {
                        value: json!(done.id),
                    },
                    metadata: json!({"opaque_user_uuid":done.id}),
                })
                .collect(),
            edges: vec![
                Edge {
                    id: "a-b".into(),
                    sources: vec!["a".into()],
                    target: "b".into(),
                    join: Join::All,
                    condition: None,
                    loop_back: false,
                },
                Edge {
                    id: "b-c".into(),
                    sources: vec!["b".into()],
                    target: "c".into(),
                    join: Join::All,
                    condition: None,
                    loop_back: false,
                },
            ],
            loops: Vec::new(),
            max_steps: 20,
            time_limit_seconds: 1000,
            metadata: json!({"opaque_user_uuid":done.id}),
        };
        let workflow = workflow::create_in(&database, DEFAULT_PROJECT_ID, definition).unwrap();
        let gate_connection = save_connection(
            &database,
            human(
                BoardRef::Node {
                    workflow_id: workflow.id,
                    node_id: "a".into(),
                },
                BoardRef::Node {
                    workflow_id: workflow.id,
                    node_id: "c".into(),
                },
            ),
        );
        let mut run = workflow::start_in(
            &database,
            DEFAULT_PROJECT_ID,
            workflow.id,
            StartInput {
                inputs: json!({"opaque_user_uuid":done.id}),
            },
        )
        .unwrap();
        let (attempt, _) = run.claim(true).unwrap().unwrap();
        run.finish(attempt, Some(json!({"opaque_user_uuid":done.id})), None)
            .unwrap();
        let claim = run.claim(true).unwrap();
        routing::save_run_with_gate_in(&database, DEFAULT_PROJECT_ID, &run, &claim)
            .unwrap()
            .unwrap();
        let db = connect(&database).unwrap();
        let source_before =
            serde_json::to_value(read_data(&db, DEFAULT_PROJECT_ID).unwrap()).unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        let imported = read_data(&db, loaded.project.id).unwrap();
        assert_eq!(
            serde_json::to_value(read_data(&db, DEFAULT_PROJECT_ID).unwrap()).unwrap(),
            source_before
        );
        assert!(
            imported.runs.is_empty()
                && imported.decisions.is_empty()
                && imported.task_attempts.is_empty()
                && imported.queue_skips.is_empty()
        );
        let imported_done = imported
            .tasks
            .iter()
            .find(|r| r.task.title == done.title)
            .unwrap();
        assert_eq!(imported_done.task.status, Status::Done);
        assert_eq!(imported_done.task.images, done.images);
        assert_eq!(
            imported_done.task.execution_output.as_deref(),
            Some("retained output")
        );
        assert_eq!(imported_done.task.subtasks, ["retained subtask"]);
        let imported_plain = imported
            .revisions
            .iter()
            .find(|r| {
                r.snapshot.configuration.kind == routing::Kind::Human
                    && matches!(r.snapshot.configuration.source, BoardRef::Task { .. })
            })
            .unwrap();
        assert_ne!(imported_plain.id, connection.id);
        assert_eq!(
            imported_plain.snapshot.configuration.source,
            BoardRef::Task {
                task_id: imported_done.task.id
            }
        );
        let imported_code = &imported
            .revisions
            .iter()
            .find(|r| r.snapshot.configuration.kind == routing::Kind::LinkedCode)
            .unwrap()
            .snapshot;
        let code_contract = imported_code.configuration.code.as_ref().unwrap();
        let cloned_file = &code_contract.file.as_ref().unwrap().path;
        assert_ne!(Path::new(cloned_file), source_path);
        assert_eq!(Path::new(cloned_file).extension().unwrap(), "cjs");
        assert_eq!(fs::read_to_string(cloned_file).unwrap(), source);
        assert_eq!(fs::read_to_string(&source_path).unwrap(), source);
        assert_eq!(
            code_contract.mappings[0].choice,
            imported_code.configuration.options[0].id.to_string()
        );
        assert_ne!(
            code_contract.mappings[0].choice,
            coded.configuration.options[0].id.to_string()
        );
        assert_eq!(imported.generations[0].snapshot.status, "cancelled");
        assert!(
            matches!(imported.generations[0].snapshot.configuration.code.as_ref().unwrap().repair_from,
            Some(RepairRef::Connection { id,.. }) if id == imported_code.id)
        );
        let imported_flow = imported
            .workflows
            .iter()
            .max_by_key(|w| w.revision)
            .unwrap();
        assert_eq!(
            imported_flow.definition.metadata["opaque_user_uuid"],
            json!(done.id)
        );
        let gate = imported_flow
            .definition
            .nodes
            .iter()
            .find(|n| matches!(n.operation, Operation::ConnectionGate { .. }))
            .unwrap();
        let Operation::ConnectionGate {
            connection_id,
            revision,
            ..
        } = gate.operation
        else {
            unreachable!()
        };
        assert_ne!(connection_id, gate_connection.id);
        assert_eq!(gate.id, format!("connection-{connection_id}"));
        let retained = imported
            .revisions
            .iter()
            .find(|r| r.id == connection_id && r.revision == revision)
            .unwrap();
        let choice = retained.snapshot.configuration.options[0].id;
        assert!(imported_flow.definition.edges.iter().any(|e| {
            e.id == format!("choice-{choice}")
                && e.condition
                    .as_ref()
                    .is_some_and(|c| c.equals == json!(choice))
        }));
        let archived: Archive = serde_json::from_value(
            history(&database, loaded.project.id)
                .unwrap()
                .archives
                .remove(0),
        )
        .unwrap();
        assert_eq!(archived.data.runs.len(), 1);
        let historical_task = archived
            .data
            .task_history
            .iter()
            .find(|row| row.snapshot.title == done.title)
            .unwrap();
        assert_eq!(historical_task.snapshot.images, done.images);
        let historical_prerequisite = archived
            .data
            .decisions
            .iter()
            .flat_map(|row| decision_tasks(&row.snapshot).unwrap())
            .find(|task| task.title == prerequisite.title)
            .unwrap();
        assert_ne!(historical_prerequisite.id, prerequisite.id);
        assert_eq!(
            historical_task.snapshot.prerequisite_ids,
            [historical_prerequisite.id]
        );
        assert!(historical_task.snapshot.blocked_by.is_empty());
        assert!(
            imported
                .tasks
                .iter()
                .all(|row| row.task.id != historical_prerequisite.id)
        );
        let historical_source = archived
            .data
            .decisions
            .iter()
            .flat_map(|row| decision_tasks(&row.snapshot).unwrap())
            .find(|task| task.title == done.title)
            .unwrap();
        assert_eq!(historical_source.images, done.images);
        assert_eq!(
            historical_source.prerequisite_ids,
            [historical_prerequisite.id]
        );
        let imported_code_task = imported
            .tasks
            .iter()
            .find(|row| row.task.title == code_task.title)
            .unwrap();
        assert_ne!(imported_code_task.task.id, code_task.id);
        let mut captured_blockers = 0;
        for decision in archived
            .data
            .decisions
            .iter()
            .map(|row| &row.snapshot)
            .chain(
                archived
                    .data
                    .decision_events
                    .iter()
                    .map(|row| &row.snapshot),
            )
        {
            for task in decision_tasks(decision).unwrap() {
                if task.title == todo.title {
                    assert_eq!(task.prerequisite_ids, [imported_code_task.task.id]);
                    assert_eq!(task.blocked_by, [imported_code_task.task.id]);
                    captured_blockers += 1;
                }
            }
        }
        assert!(captured_blockers > 0);
        let archived_run = &archived.data.runs[0].snapshot;
        assert_ne!(archived_run.id, run.id);
        assert_ne!(archived_run.attempts[0].id, attempt);
        assert_eq!(archived_run.inputs, json!({"opaque_user_uuid":done.id}));
        let gate_decision = archived
            .data
            .decisions
            .iter()
            .find(|d| d.run_id.is_some())
            .unwrap();
        assert_eq!(gate_decision.run_id, Some(archived_run.id));
        assert_eq!(
            gate_decision.gate_attempt,
            archived_run
                .nodes
                .iter()
                .find(|n| n.id == gate.id)
                .unwrap()
                .attempt_id
        );
        assert_eq!(gate_decision.snapshot.connection_id, connection_id);
        assert!(!routing::has_pending_db_in(&db, loaded.project.id).unwrap());

        let second_file = save(&database, &saves, loaded.project.id).unwrap();
        let second = load(&database, &saves, &second_file.filename).unwrap();
        let second_history = history(&database, second.project.id).unwrap();
        assert_eq!(second_history.archives.len(), 2);
        assert!(
            second_history
                .archives
                .iter()
                .all(|a| a.get("archives").is_none())
        );
        assert_ne!(second.project.id, loaded.project.id);
        assert_eq!(
            store::selected_project(&database).unwrap(),
            second.project.id
        );
        let second_tasks = store::list_in(&database, second.project.id).unwrap();
        assert!(
            second_tasks
                .iter()
                .all(|t| imported.tasks.iter().all(|old| old.task.id != t.id))
        );
        let second_archive: Archive =
            serde_json::from_value(second_history.archives[0].clone()).unwrap();
        let second_historical = second_archive
            .data
            .task_history
            .iter()
            .find(|row| row.snapshot.title == done.title)
            .unwrap();
        let second_prerequisite = second_archive
            .data
            .decisions
            .iter()
            .flat_map(|row| decision_tasks(&row.snapshot).unwrap())
            .find(|task| task.title == prerequisite.title)
            .unwrap();
        assert_ne!(second_prerequisite.id, prerequisite.id);
        assert_ne!(second_prerequisite.id, historical_prerequisite.id);
        assert_eq!(
            second_historical.snapshot.prerequisite_ids,
            [second_prerequisite.id]
        );
        assert!(
            second_tasks
                .iter()
                .all(|task| task.id != second_prerequisite.id)
        );
    }

    #[test]
    fn import_failure_rolls_back_selection_context_sequence_and_owned_files() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("tasks.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let task = task(&database, "With shared context");
        let prerequisite = store::create(
            &database,
            serde_json::from_value(json!({"title":"Prerequisite"})).unwrap(),
        )
        .unwrap();
        store::update_in(
            &database,
            DEFAULT_PROJECT_ID,
            task.id,
            serde_json::from_value(
                json!({"title":task.title,"prerequisite_ids":[prerequisite.id]}),
            )
            .unwrap(),
        )
        .unwrap();
        let observation = store::test_native_observation(
            &database,
            DEFAULT_PROJECT_ID,
            "session",
            "prompt",
            false,
        );
        let native_source = serde_json::to_value(observation.source).unwrap();
        let original_file = root.path().join("original.txt");
        let context = store::create_context_space(
            &database,
            CreateContextSpace {
                name: "Shared original".into(),
                file_path: original_file.to_string_lossy().into_owned(),
                text: Some("captured text".into()),
            },
        )
        .unwrap();
        store::assign_context_space_in(
            &database,
            DEFAULT_PROJECT_ID,
            task.id,
            AssignContextSpace {
                context_space_id: context.id,
            },
        )
        .unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let db = connect(&database).unwrap();
        let before = serde_json::to_value(read_data(&db, DEFAULT_PROJECT_ID).unwrap()).unwrap();
        let ordinal: i64 = db
            .query_row(
                "SELECT next_ordinal FROM context_space_sequence WHERE id=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let saved_value: Value =
            serde_json::from_slice(&fs::read(saves.join(&saved.filename)).unwrap()).unwrap();
        let mut cyclic_archive = saved_value["data"].clone();
        cyclic_archive["tasks"][1]["task"]["prerequisite_ids"] = json!([task.id]);
        let too_many: Vec<_> = (0..65).map(|_| Uuid::new_v4()).collect();
        for changes in [
            vec![("/data/tasks/0/task/prerequisite_ids", json!([task.id]))],
            vec![(
                "/data/tasks/0/task/prerequisite_ids",
                json!([prerequisite.id, prerequisite.id]),
            )],
            vec![(
                "/data/tasks/0/task/prerequisite_ids",
                json!([Uuid::new_v4()]),
            )],
            vec![("/data/tasks/1/task/native_source", native_source.clone())],
            vec![("/data/tasks/1/task/project_id", json!(Uuid::new_v4()))],
            vec![("/data/tasks/1/task/prerequisite_ids", json!([task.id]))],
            vec![
                ("/data/tasks/1/task/native_source", native_source),
                ("/data/tasks/1/task/prerequisite_ids", json!([task.id])),
            ],
            vec![("/data/tasks/0/task/prerequisite_ids", json!(too_many))],
            vec![("/data/tasks/0/task/prerequisite_ids", Value::Null)],
            vec![("/data/tasks/0/task/prerequisite_ids", json!(["not-a-uuid"]))],
            vec![("/data/tasks/0/task/blocked_by", json!([Uuid::new_v4()]))],
            vec![(
                "/archives",
                json!([{
                    "source_project_id":DEFAULT_PROJECT_ID,
                    "saved_at_ms":saved_value["saved_at_ms"],
                    "data":cyclic_archive
                }]),
            )],
        ] {
            let mut malformed = saved_value.clone();
            malformed["data"]["tasks"][0]["task"]["blocked_by"] = json!([]);
            for (pointer, replacement) in changes {
                *malformed.pointer_mut(pointer).unwrap() = replacement;
            }
            fs::write(
                saves.join("malformed.json"),
                serde_json::to_vec(&malformed).unwrap(),
            )
            .unwrap();
            assert!(matches!(
                load(&database, &saves, "malformed.json"),
                Err(SaveError::Invalid(_))
            ));
            assert_eq!(store::projects(&database).unwrap().0.len(), 1);
            assert_eq!(
                store::selected_project(&database).unwrap(),
                DEFAULT_PROJECT_ID
            );
            assert_eq!(
                serde_json::to_value(read_data(&db, DEFAULT_PROJECT_ID).unwrap()).unwrap(),
                before
            );
            assert_eq!(
                db.query_row(
                    "SELECT next_ordinal FROM context_space_sequence WHERE id=1",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                ordinal
            );
            assert!(!root.path().join(".project-imports").exists());
            assert_eq!(fs::read_to_string(&original_file).unwrap(), "captured text");
        }
        db.execute_batch("CREATE TRIGGER reject_import BEFORE INSERT ON project_import_archives BEGIN SELECT RAISE(ABORT,'injected archive failure'); END;").unwrap();
        assert!(load(&database, &saves, &saved.filename).is_err());
        assert_eq!(store::projects(&database).unwrap().0.len(), 1);
        assert_eq!(
            store::selected_project(&database).unwrap(),
            DEFAULT_PROJECT_ID
        );
        assert_eq!(
            serde_json::to_value(read_data(&db, DEFAULT_PROJECT_ID).unwrap()).unwrap(),
            before
        );
        assert_eq!(
            db.query_row(
                "SELECT next_ordinal FROM context_space_sequence WHERE id=1",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            ordinal
        );
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM context_spaces", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(fs::read_to_string(&original_file).unwrap(), "captured text");
        assert_eq!(
            fs::read_dir(root.path().join(".project-imports"))
                .unwrap()
                .count(),
            0
        );
        db.execute_batch("DROP TRIGGER reject_import").unwrap();
        fs::remove_file(&original_file).unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        let task = store::list_in(&database, loaded.project.id)
            .unwrap()
            .remove(0);
        let clones =
            store::execution_context_spaces_in(&database, loaded.project.id, task.id).unwrap();
        assert_eq!(clones[0].text, "captured text");
        assert_ne!(clones[0].id, context.id);
        assert_ne!(clones[0].file_path, context.file_path);
        assert_eq!(
            fs::read_to_string(&clones[0].file_path).unwrap(),
            "captured text"
        );
        assert!(!original_file.exists());
    }

    #[test]
    fn import_rejects_unrepresentable_asset_paths_before_locking_the_database() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join(OsStr::from_bytes(b"data-\xff"));
        fs::create_dir(&parent).unwrap();
        let database = parent.join("tasks.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let task = task(&database, "Context owner");
        let context = store::create_context_space(
            &database,
            CreateContextSpace {
                name: "Source".into(),
                file_path: root.path().join("context.txt").to_str().unwrap().into(),
                text: Some("original text".into()),
            },
        )
        .unwrap();
        store::assign_context_space_in(
            &database,
            DEFAULT_PROJECT_ID,
            task.id,
            AssignContextSpace {
                context_space_id: context.id,
            },
        )
        .unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let mut db = connect(&database).unwrap();
        let writer = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert!(matches!(
            load(&database, &saves, &saved.filename),
            Err(SaveError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData
        ));
        writer.rollback().unwrap();
        assert_eq!(store::projects(&database).unwrap().0.len(), 1);
        assert_eq!(
            fs::read_dir(parent.join(".project-imports")).unwrap().count(),
            0
        );
    }

    #[test]
    fn imported_context_composition_preserves_ordinal_not_uuid_or_json_order() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("tasks.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let task = task(&database, "Ordered contexts");
        let db = connect(&database).unwrap();
        for (name, text, id) in [
            ("First", "first context", Uuid::from_bytes([0xf0; 16])),
            ("Second", "second context", Uuid::from_bytes([0x10; 16])),
        ] {
            let context = store::create_context_space(
                &database,
                CreateContextSpace {
                    name: name.into(),
                    file_path: root
                        .path()
                        .join(format!("{name}.txt"))
                        .to_string_lossy()
                        .into_owned(),
                    text: Some(text.into()),
                },
            )
            .unwrap();
            db.execute(
                "UPDATE context_spaces SET id=?1 WHERE id=?2",
                params![id.to_string(), context.id.to_string()],
            )
            .unwrap();
            store::assign_context_space_in(
                &database,
                DEFAULT_PROJECT_ID,
                task.id,
                AssignContextSpace {
                    context_space_id: id,
                },
            )
            .unwrap();
        }
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let directory = Directory::open(&saves, false).unwrap();
        let mut snapshot = read_snapshot(&directory, &saved.filename).unwrap();
        snapshot
            .data
            .contexts
            .sort_by_key(|context| std::cmp::Reverse(context.ordinal));
        fs::write(
            saves.join(&saved.filename),
            serde_json::to_vec(&snapshot).unwrap(),
        )
        .unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        let imported_task = store::list_in(&database, loaded.project.id)
            .unwrap()
            .remove(0);
        let imported =
            store::execution_context_spaces_in(&database, loaded.project.id, imported_task.id)
                .unwrap();
        assert_eq!(
            imported
                .iter()
                .map(|context| context.text.as_str())
                .collect::<Vec<_>>(),
            ["first context", "second context"]
        );
        let original =
            store::execution_context_spaces_in(&database, DEFAULT_PROJECT_ID, task.id).unwrap();
        assert_eq!(
            original
                .iter()
                .map(|context| context.text.as_str())
                .collect::<Vec<_>>(),
            ["first context", "second context"]
        );
    }

    #[test]
    fn invalid_digest_and_symlink_cannot_create_a_project_or_overwrite_source() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("tasks.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let task = task(&database, "Context owner");
        let original = root.path().join("do-not-overwrite.txt");
        let context = store::create_context_space(
            &database,
            CreateContextSpace {
                name: "Original".into(),
                file_path: original.to_string_lossy().into_owned(),
                text: Some("keep me".into()),
            },
        )
        .unwrap();
        store::assign_context_space_in(
            &database,
            DEFAULT_PROJECT_ID,
            task.id,
            AssignContextSpace {
                context_space_id: context.id,
            },
        )
        .unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let directory = Directory::open(&saves, false).unwrap();
        let mut snapshot = read_snapshot(&directory, &saved.filename).unwrap();
        snapshot.data.contexts[0].text = "unapproved modification".into();
        fs::write(
            saves.join("invalid.json"),
            serde_json::to_vec(&snapshot).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            load(&database, &saves, "invalid.json"),
            Err(SaveError::Invalid(_))
        ));
        symlink(saves.join(&saved.filename), saves.join("linked.json")).unwrap();
        assert!(matches!(
            load(&database, &saves, "linked.json"),
            Err(SaveError::Invalid(_))
        ));
        assert!(matches!(
            load(&database, &saves, "../outside.json"),
            Err(SaveError::Invalid(_))
        ));
        assert_eq!(store::projects(&database).unwrap().0.len(), 1);
        assert_eq!(
            store::selected_project(&database).unwrap(),
            DEFAULT_PROJECT_ID
        );
        assert_eq!(fs::read_to_string(original).unwrap(), "keep me");
        assert!(!root.path().join(".project-imports").exists());
    }

    #[test]
    fn ordinary_prefixed_nodes_preserve_choice_values_in_graph_and_history() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("tasks.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let source = task(&database, "Plain source");
        let target = task(&database, "Plain target");
        let plain = save_connection(
            &database,
            human(
                BoardRef::Task { task_id: source.id },
                BoardRef::Task { task_id: target.id },
            ),
        );
        let opaque = json!(plain.configuration.options[0].id);
        let prefixed = format!("connection-{}", plain.id);
        let definition = WorkflowDefinition {
            name: "Ordinary choice data".into(),
            nodes: vec![
                Node {
                    id: "connection-result".into(),
                    title: "Boolean".into(),
                    operation: Operation::Value {
                        value: json!({"choice":true}),
                    },
                    metadata: json!({}),
                },
                Node {
                    id: prefixed.clone(),
                    title: "Opaque UUID".into(),
                    operation: Operation::Value {
                        value: json!({"choice":opaque}),
                    },
                    metadata: json!({}),
                },
                Node {
                    id: "routing".into(),
                    title: "Routing source".into(),
                    operation: Operation::Value { value: json!(0) },
                    metadata: json!({}),
                },
                Node {
                    id: "end".into(),
                    title: "End".into(),
                    operation: Operation::Value { value: json!(0) },
                    metadata: json!({}),
                },
            ],
            edges: vec![
                Edge {
                    id: "boolean-edge".into(),
                    sources: vec!["connection-result".into()],
                    target: prefixed.clone(),
                    join: Join::All,
                    condition: Some(workflow::Condition {
                        node: "connection-result".into(),
                        pointer: "/choice".into(),
                        equals: json!(true),
                    }),
                    loop_back: false,
                },
                Edge {
                    id: "opaque-edge".into(),
                    sources: vec![prefixed.clone()],
                    target: "routing".into(),
                    join: Join::All,
                    condition: Some(workflow::Condition {
                        node: prefixed.clone(),
                        pointer: "/choice".into(),
                        equals: opaque.clone(),
                    }),
                    loop_back: false,
                },
                Edge {
                    id: "routing-end".into(),
                    sources: vec!["routing".into()],
                    target: "end".into(),
                    join: Join::All,
                    condition: None,
                    loop_back: false,
                },
            ],
            loops: Vec::new(),
            max_steps: 20,
            time_limit_seconds: 1000,
            metadata: json!({}),
        };
        let flow = workflow::create_in(&database, DEFAULT_PROJECT_ID, definition).unwrap();
        save_connection(
            &database,
            human(
                BoardRef::Node {
                    workflow_id: flow.id,
                    node_id: "routing".into(),
                },
                BoardRef::Node {
                    workflow_id: flow.id,
                    node_id: "end".into(),
                },
            ),
        );
        let mut run = workflow::start_in(
            &database,
            DEFAULT_PROJECT_ID,
            flow.id,
            StartInput { inputs: json!({}) },
        )
        .unwrap();
        for output in [json!({"choice":true}), json!({"choice":opaque}), json!(0)] {
            let (attempt, _) = run.claim(true).unwrap().unwrap();
            run.finish(attempt, Some(output), None).unwrap();
        }
        let gate = run.claim(true).unwrap();
        routing::save_run_with_gate_in(&database, DEFAULT_PROJECT_ID, &run, &gate)
            .unwrap()
            .unwrap();
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        let imported = read_data(&connect(&database).unwrap(), loaded.project.id).unwrap();
        let latest = imported
            .workflows
            .iter()
            .max_by_key(|row| row.revision)
            .unwrap();
        let conditions = |edges: &[Edge]| {
            edges
                .iter()
                .filter_map(|edge| edge.condition.as_ref())
                .filter(|condition| {
                    condition.node == "connection-result" || condition.node == prefixed
                })
                .map(|condition| condition.equals.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            conditions(&latest.definition.edges),
            [json!(true), opaque.clone()]
        );
        let gate = latest
            .definition
            .nodes
            .iter()
            .find(|node| matches!(node.operation, Operation::ConnectionGate { .. }))
            .unwrap();
        let original_edges: Vec<Edge> =
            serde_json::from_value(gate.metadata["original_edges"].clone()).unwrap();
        assert_eq!(conditions(&original_edges), [json!(true), opaque.clone()]);
        let archived: Archive = serde_json::from_value(
            history(&database, loaded.project.id)
                .unwrap()
                .archives
                .remove(0),
        )
        .unwrap();
        let run = &archived.data.runs[0].snapshot;
        assert_eq!(
            run.nodes
                .iter()
                .find(|node| node.id == prefixed)
                .unwrap()
                .output,
            Some(json!({"choice":opaque}))
        );
        assert_eq!(
            run.attempts
                .iter()
                .find(|attempt| attempt.node_id == prefixed)
                .unwrap()
                .output,
            Some(json!({"choice":opaque}))
        );
        assert!(
            run.events
                .iter()
                .any(|event| event.node_id.as_deref() == Some(prefixed.as_str()))
        );
        let decision = &archived
            .data
            .decisions
            .iter()
            .find(|row| row.run_id.is_some())
            .unwrap()
            .snapshot;
        assert_eq!(
            decision.context["outputs"][&prefixed]["output"],
            json!({"choice":opaque})
        );
        assert_eq!(
            decision.context["outputs"]["connection-result"]["output"],
            json!({"choice":true})
        );
    }

    #[test]
    fn legacy_save_ingress_quarantines_and_freshens_corresponding_authored_copies() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("tasks.db");
        let saves = root.path().join("saves");
        store::test_initialize(&database).unwrap();
        let original = task(&database, "Legacy source");
        let saved = save(&database, &saves, DEFAULT_PROJECT_ID).unwrap();
        let mut value: Value =
            serde_json::from_slice(&fs::read(saves.join(&saved.filename)).unwrap()).unwrap();
        let legacy = json!({"type":"meta_task","steps":[
            {"instructions":"Same instructions","agent":"scout","model":"provider/one"},
            {"instructions":"Same instructions","agent":"task","model":"provider/two"}
        ]});
        value["version"] = json!(3);
        let task = &mut value["data"]["tasks"][0]["task"];
        task["task_kind"] = json!("meta_task");
        task["task_config"] = legacy.clone();
        task["status"] = json!("doing");
        task["execution_state"] = json!("running");
        task["execution_output"] = json!("MetaStep01: retained original evidence");
        let old_data = value["data"].clone();
        value["archives"] = json!([{"source_project_id":DEFAULT_PROJECT_ID,"saved_at_ms":value["saved_at_ms"],"data":old_data}]);
        fs::write(
            saves.join(&saved.filename),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        let loaded = load(&database, &saves, &saved.filename).unwrap();
        let live = store::list_in(&database, loaded.project.id).unwrap();
        assert_eq!(live.len(), 1);
        assert_ne!(live[0].id, original.id);
        assert_eq!(live[0].execution_state, ExecutionState::Idle);
        assert_eq!(live[0].status, Status::Doing);
        assert_eq!(live[0].execution_output, None);
        assert!(
            crate::project_binding::require_ready_db(
                &connect(&database).unwrap(),
                loaded.project.id
            )
            .is_err()
        );
        let TaskConfig::TodoList { phases } = live[0].task_config.as_ref().unwrap() else {
            panic!()
        };
        assert_eq!(phases[0].items[0].content, "1. Same instructions");
        assert_eq!(phases[0].items[1].content, "2. Same instructions");
        let archives = read_archives(&connect(&database).unwrap(), loaded.project.id).unwrap();
        for archive in &archives {
            let retained = &archive.data.tasks[0].task;
            assert_eq!(retained.id, live[0].id);
            assert_eq!(retained.task_config, live[0].task_config);
            assert_eq!(retained.execution_state, ExecutionState::Running);
            assert_eq!(
                retained.execution_output.as_deref(),
                Some("MetaStep01: retained original evidence")
            );
        }
        // The on-disk legacy source is evidence, not an in-place migration target.
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(saves.join(&saved.filename)).unwrap())
                .unwrap(),
            value
        );
        value["version"] = json!(1);
        value["data"]["project"]
            .as_object_mut()
            .unwrap()
            .remove("workspace_binding");
        value["archives"][0]["data"]["project"]
            .as_object_mut()
            .unwrap()
            .remove("workspace_binding");
        fs::write(
            saves.join(&saved.filename),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        let loaded_again = load(&database, &saves, &saved.filename).unwrap();
        let again = store::list_in(&database, loaded_again.project.id).unwrap();
        assert_ne!(again[0].id, live[0].id);
        let Some(TaskConfig::TodoList { phases: again }) = &again[0].task_config else {
            panic!()
        };
        assert_ne!(again[0].id, phases[0].id);
        assert_ne!(again[0].items[0].id, phases[0].items[0].id);
    }

    #[test]
    fn imported_native_links_follow_shared_authored_and_workflow_identity_maps() {
        use crate::todos::*;
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("tasks.db");
        store::test_initialize(&database).unwrap();
        let request: CreateTask = serde_json::from_value(json!({
            "title":"Assigned work","model":"provider/root","task_kind":"standard","task_config":{
                "type":"todo_list","phases":[{"id":Uuid::new_v4(),"title":"Work","items":[{
                    "id":Uuid::new_v4(),"content":"Exact work","execution":{"instructions":"Exact instructions","agent":"task","model":"provider/exact"}
                }]}]
            }
        })).unwrap();
        let flow = workflow::create(
            &database,
            WorkflowDefinition {
                name: "Todo workflow".into(),
                nodes: vec![Node {
                    id: "scoped-node/文字".into(),
                    title: "Assigned work".into(),
                    operation: Operation::Task { task: request },
                    metadata: json!({"type":"meta_task","steps":[]}),
                }],
                edges: vec![],
                loops: vec![],
                max_steps: 10,
                time_limit_seconds: 60,
                metadata: json!({}),
            },
        )
        .unwrap();
        let mut run =
            workflow::start(&database, flow.id, StartInput { inputs: json!({}) }).unwrap();
        let (attempt, _) = run.claim(true).unwrap().unwrap();
        workflow::save_run(&database, &run).unwrap();
        let mut data = read_data(&connect(&database).unwrap(), DEFAULT_PROJECT_ID).unwrap();
        let Operation::Task { task } = &data.workflows[0].definition.nodes[0].operation else {
            panic!()
        };
        let Some(TaskConfig::TodoList { phases }) = &task.task_config else {
            panic!()
        };
        let authored = phases[0].items[0].clone();
        let binding = TodoBinding {
            id: Uuid::new_v4(),
            project_id: DEFAULT_PROJECT_ID,
            source_id: Uuid::new_v4(),
            revision: 1,
            capability: TodoCapability::Edit,
            active: true,
            workspace: TodoWorkspaceWitness {
                endpoint: "http://localhost:1".into(),
                server_incarnation: "historical-server".into(),
                workspace_id: "historical-workspace".into(),
                cwd: "/historical".into(),
            },
        };
        data.todos = TodoArchive {
            bindings: vec![binding.clone()],
            lists: vec![TodoList {
                present: true,
                id: Uuid::new_v4(),
                project_id: DEFAULT_PROJECT_ID,
                source_id: binding.source_id,
                binding_id: binding.id,
                task_id: None,
                workflow: Some(TodoWorkflowOwner {
                    run_id: run.id,
                    node_id: "scoped-node/文字".into(),
                    attempt_id: attempt,
                }),
                session_id: "native-session".into(),
                source_instance_id: Uuid::new_v4(),
                branch_id: "native-branch".into(),
                generation_id: Some("native-generation".into()),
                native_revision: "native-revision".into(),
                source_sequence: 1,
                current: true,
                synchronization: TodoSynchronization::Live,
                identity_ambiguous: false,
                phases: vec![TodoPhase {
                    id: Uuid::new_v4(),
                    title: "Work".into(),
                    closed: 0,
                    completed: 0,
                    abandoned: 0,
                    total: 1,
                    items: vec![TodoItem {
                        id: Uuid::new_v4(),
                        content: authored.content.clone(),
                        status: TodoStatus::Pending,
                        blocker: None,
                        execution: Some(TodoExecutionLink {
                            definition_item_id: authored.id,
                            assignment: authored.execution.clone().unwrap(),
                        }),
                    }],
                }],
            }],
            history: vec![],
            transitions: vec![],
        };
        validate_data(&data).unwrap();
        let mut bad = data.clone();
        bad.todos.lists[0].workflow.as_mut().unwrap().attempt_id = Uuid::new_v4();
        assert!(validate_data(&bad).is_err());
        bad = data.clone();
        bad.todos.lists[0].workflow.as_mut().unwrap().node_id = "wrong-node".into();
        assert!(validate_data(&bad).is_err());
        bad = data.clone();
        bad.todos.lists[0].phases[0].items[0]
            .execution
            .as_mut()
            .unwrap()
            .definition_item_id = Uuid::new_v4();
        assert!(validate_data(&bad).is_err());
        let mut archive = data.clone();
        let original_list = data.todos.lists[0].clone();
        let project = Uuid::new_v4();
        let mut ids = Ids::default();
        ids.prepare(&data).unwrap();
        ids.prepare(&archive).unwrap();
        ids.data(&mut data, project).unwrap();
        ids.data(&mut archive, project).unwrap();
        validate_data(&data).unwrap();
        validate_data(&archive).unwrap();
        let Operation::Task { task } = &data.workflows[0].definition.nodes[0].operation else {
            panic!()
        };
        let Some(TaskConfig::TodoList { phases }) = &task.task_config else {
            panic!()
        };
        let list = &data.todos.lists[0];
        let owner = list.workflow.as_ref().unwrap();
        assert_eq!(owner.run_id, data.runs[0].id);
        assert_eq!(owner.attempt_id, data.runs[0].snapshot.attempts[0].id);
        assert_eq!(owner.node_id, "scoped-node/文字");
        assert_ne!(owner.run_id, run.id);
        assert_ne!(owner.attempt_id, attempt);
        let item = &list.phases[0].items[0];
        assert_eq!(
            item.execution.as_ref().unwrap().definition_item_id,
            phases[0].items[0].id
        );
        assert_ne!(item.id, phases[0].items[0].id);
        assert_ne!(phases[0].items[0].id, authored.id);
        assert_eq!(archive.todos.lists, data.todos.lists);
        assert_eq!(
            archive.workflows[0].definition,
            data.workflows[0].definition
        );
        assert_eq!(list.source_instance_id, original_list.source_instance_id);
        assert_eq!(list.session_id, original_list.session_id);
        assert_eq!(list.generation_id, original_list.generation_id);
        assert!(!list.current);
        assert_eq!(list.synchronization, TodoSynchronization::Offline);
        assert!(!data.todos.bindings[0].active);
    }
}
