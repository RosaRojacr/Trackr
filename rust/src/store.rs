use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::types::{
    AfkTaskDeletion, AssignContextSpace, ContextSpace, ContextSpaceList, ContextSpaceReference,
    ControlManagedAgent, CreateContextSpace, CreateManagedAgent, CreateTask, DEFAULT_PROJECT_ID,
    ExecutionState, LoopProgress, MAX_CONTEXT_TEXT_BYTES, ManagedAgent, ManagedAgentList,
    NativeTaskActivity, Patch, Project, ProjectParallelism, ReorderTasks, Status, Task, TaskConfig,
    TaskContextSpaceList, TaskKind, TaskList, TaskStatusResult, TaskTriggerMode,
    UpdateContextSpace, UpdateManagedAgent, UpdateTask, ValidationError, validate_prerequisite_ids,
    validate_task_configuration, validate_task_images,
};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("task not found")]
    NotFound,
    #[error("project not found")]
    ProjectNotFound,
    #[error("{0}")]
    ProjectConflict(String),
    #[error("managed agent not found in this project")]
    ManagedAgentNotFound,
    #[error("{0}")]
    ManagedAgentConflict(String),
    #[error("context space not found")]
    ContextNotFound,
    #[error("context assignment not found")]
    ContextAssignmentNotFound,
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    ContextFile(String),
    #[error("task admission conflicts with project capacity or execution ownership")]
    DoingConflict,
    #[error(
        "Finish or explicitly stop the current run before editing this task or deleting a task whose agent is shared."
    )]
    RunningConflict,
    #[error("Task description or attachments changed. Reopen the saved task before editing.")]
    TaskContentConflict,
    #[error("task ordering changed; reload the task list before reordering")]
    OrderingConflict,
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Routing(#[from] crate::workflow::WorkflowError),
}

fn table_exists(transaction: &rusqlite::Transaction<'_>, table: &str) -> Result<bool, StoreError> {
    Ok(transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )?)
}

fn column_exists(
    transaction: &rusqlite::Transaction<'_>,
    table: &str,
    column: &str,
) -> Result<bool, StoreError> {
    let mut statement = transaction.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(columns.iter().any(|existing| existing == column))
}

fn migrate_project_terminology(transaction: &rusqlite::Transaction<'_>) -> Result<(), StoreError> {
    let legacy = ["list", "space"].concat();
    let legacy_table = format!("{legacy}s");
    if table_exists(transaction, &legacy_table)? {
        if table_exists(transaction, "projects")? {
            return Err(StoreError::Conflict(
                "both legacy and current project tables exist".into(),
            ));
        }
        transaction.execute(
            &format!("ALTER TABLE {legacy_table} RENAME TO projects"),
            [],
        )?;
    }

    let legacy_column = format!("{legacy}_id");
    for table in [
        "tasks",
        "workflow_definitions",
        "workflow_runs",
        "connections",
        "connection_generations",
    ] {
        if table_exists(transaction, table)?
            && column_exists(transaction, table, &legacy_column)?
            && !column_exists(transaction, table, "project_id")?
        {
            transaction.execute(
                &format!("ALTER TABLE {table} RENAME COLUMN {legacy_column} TO project_id"),
                [],
            )?;
        }
    }

    for index in [
        format!("{legacy_table}_single_selected"),
        format!("tasks_{legacy}_order"),
        format!("workflow_definitions_{legacy}"),
        format!("workflow_runs_{legacy}"),
        format!("connections_{legacy}"),
        format!("connection_generations_{legacy}"),
    ] {
        transaction.execute(&format!("DROP INDEX IF EXISTS {index}"), [])?;
    }

    if !table_exists(transaction, "projects")? {
        return Ok(());
    }
    let legacy_title = ["List", "space"].concat();
    let legacy_upper = legacy.to_uppercase();
    let rows = {
        let mut statement = transaction.prepare("SELECT id, name FROM projects ORDER BY rowid")?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut occupied = rows
        .iter()
        .map(|(_, name)| name.clone())
        .collect::<HashSet<_>>();
    for (id, original) in rows {
        let renamed = original
            .replace(&legacy_upper, "PROJECT")
            .replace(&legacy_title, "Project")
            .replace(&legacy, "project");
        if renamed == original {
            continue;
        }
        occupied.remove(&original);
        let mut candidate = renamed.clone();
        let mut suffix = 2;
        while occupied.contains(&candidate) {
            candidate = format!("{renamed} ({suffix})");
            suffix += 1;
        }
        transaction.execute(
            "UPDATE projects SET name=?1 WHERE id=?2",
            params![candidate, id],
        )?;
        occupied.insert(candidate);
    }
    Ok(())
}

const COLUMNS: &str = "id, title, description, model, space_id, space_name, task_kind, task_config_json, subtasks_json, status, execution_state, execution_error, execution_output, project_id, native_source_json, images_json, loop_progress_json, agent_id, prerequisite_ids_json, trigger_mode, subagents_json";

/// Observations carry no authority to mutate or execute their native sessions.
pub(crate) fn require_managed_task(task: &Task) -> Result<(), StoreError> {
    if task.native_source.is_some() {
        return Err(StoreError::Conflict(
            "Native prompt observations are read-only.".into(),
        ));
    }
    Ok(())
}

pub(crate) fn require_fifo_manual(task: &Task) -> Result<(), StoreError> {
    if !task.trigger_mode.fifo_entry() {
        return Err(StoreError::Conflict(
            "Connection-only entry tasks can start only through a selected Connection.".into(),
        ));
    }
    Ok(())
}

pub(crate) fn has_connection_admission_db(
    db: &Connection,
    task: &Task,
) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM connection_task_admissions a
         JOIN connection_decisions d ON d.id=a.decision_id
         JOIN connections c ON c.id=d.connection_id
         WHERE a.task_id=?1 AND c.project_id=?2 AND d.status='resolved'
           AND json_extract(d.snapshot,'$.choice')=a.choice_id
           AND json_extract(d.snapshot,'$.run_id') IS NULL)",
        params![task.id.to_string(), task.project_id.to_string()],
        |row| row.get(0),
    )?)
}

fn queue_admission_permitted_db(db: &Connection, task: &Task) -> Result<bool, StoreError> {
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_runtime_task_deletions WHERE task_id=?1)
         OR EXISTS(SELECT 1 FROM managed_agents WHERE project_id=?2 AND id=?3 AND deleted=1)
         OR EXISTS(SELECT 1 FROM pending_native_exits WHERE project_id=?2
                   AND slot_key IN (?4,'agent:' || ?3))",
        params![
            task.id.to_string(),
            task.project_id.to_string(),
            task.agent_id.map(|id| id.to_string()),
            task.agent_slot()
        ],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(false);
    }
    if has_connection_admission_db(db, task)? {
        return Ok(true);
    }
    if !task.trigger_mode.fifo_entry() {
        return Ok(false);
    }
    // An explicit manual Doing admission starts a new FIFO segment. Ordinary
    // promotion cannot cross a completed same-owner Connection-only exit.
    if task.status == Status::Doing {
        return Ok(true);
    }
    let predecessor: Option<String> = db
        .query_row(
            "SELECT trigger_mode FROM tasks
         WHERE project_id=?1 AND native_source_json IS NULL
           AND agent_id IS ?2 AND (agent_id IS NOT NULL OR model IS ?3)
           AND ordering_position < (SELECT ordering_position FROM tasks WHERE id=?4)
           AND status='done'
         ORDER BY ordering_position DESC LIMIT 1",
            params![
                task.project_id.to_string(),
                task.agent_id.map(|id| id.to_string()),
                task.model,
                task.id.to_string()
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(predecessor
        .is_none_or(|mode| TaskTriggerMode::parse(&mode).is_some_and(TaskTriggerMode::fifo_exit)))
}

fn reject_native_id(db: &Connection, project_id: Uuid, id: Uuid) -> Result<(), StoreError> {
    let native: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1 AND project_id=?2 AND native_source_json IS NOT NULL)",
        params![id.to_string(), project_id.to_string()], |row| row.get(0),
    )?;
    if native {
        return Err(StoreError::Conflict(
            "Native prompt observations are read-only.".into(),
        ));
    }
    Ok(())
}

/// Check the proposed edges against durable project state inside the write transaction.
/// Each reachable node is visited once; graph depth never consumes the Rust call stack.
fn validate_task_prerequisites_db(db: &Connection, task: &Task) -> Result<(), StoreError> {
    validate_prerequisite_ids(&task.prerequisite_ids)?;
    if task.prerequisite_ids.is_empty() {
        return Ok(());
    }
    if task.native_source.is_some() {
        return Err(ValidationError::new("Native observations cannot have prerequisites").into());
    }
    let mut visited = HashSet::new();
    let mut pending = task.prerequisite_ids.clone();
    let mut statement = db.prepare(
        "SELECT prerequisite_ids_json FROM tasks
         WHERE id=?1 AND project_id=?2 AND native_source_json IS NULL",
    )?;
    let project = task.project_id.to_string();
    while let Some(id) = pending.pop() {
        if id == task.id {
            return Err(ValidationError::new(
                "prerequisite_ids cannot reference the task itself or form a cycle",
            )
            .into());
        }
        if !visited.insert(id) {
            continue;
        }
        let raw: String = statement
            .query_row(params![id.to_string(), project], |row| row.get(0))
            .optional()?
            .ok_or_else(|| {
                ValidationError::new(format!(
                    "Prerequisite {id} must be an existing ordinary task in this project"
                ))
            })?;
        let ids: Vec<Uuid> =
            serde_json::from_str(&raw).map_err(crate::workflow::WorkflowError::from)?;
        validate_prerequisite_ids(&ids)?;
        pending.extend(
            ids.into_iter()
                .filter(|id| !visited.contains(id) || *id == task.id),
        );
    }
    Ok(())
}

/// Admission always checks current Done status, even when restarting a Done task.
fn unresolved_prerequisites_db(db: &Connection, task: &Task) -> Result<Vec<Uuid>, StoreError> {
    if task.prerequisite_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM tasks
         WHERE id=?1 AND project_id=?2 AND native_source_json IS NULL AND status='done')",
    )?;
    let project = task.project_id.to_string();
    let mut blocked = Vec::new();
    for id in &task.prerequisite_ids {
        if !statement.query_row(params![id.to_string(), project], |row| {
            row.get::<_, bool>(0)
        })? {
            blocked.push(*id);
        }
    }
    Ok(blocked)
}

fn hydrate_blockers_db(db: &Connection, task: &mut Task) -> Result<(), StoreError> {
    task.blocked_by = if task.status == Status::Done
        || task.execution_state == ExecutionState::Running
        || task.native_source.is_some()
    {
        Vec::new()
    } else {
        unresolved_prerequisites_db(db, task)?
    };
    Ok(())
}

fn require_prerequisites_db(db: &Connection, task: &Task) -> Result<(), StoreError> {
    let blocked = unresolved_prerequisites_db(db, task)?;
    if !blocked.is_empty() {
        return Err(StoreError::Conflict(format!(
            "Task {} is blocked by prerequisites that are not Done: {}",
            task.id,
            blocked
                .iter()
                .map(Uuid::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok(())
}

pub(crate) fn require_prerequisites_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
) -> Result<(), StoreError> {
    let db = connect(path)?;
    let task = get_connection_in(&db, project_id, id)?;
    require_managed_task(&task)?;
    require_prerequisites_db(&db, &task)
}

fn is_prerequisite_db(db: &Connection, project_id: Uuid, id: Uuid) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks t, json_each(t.prerequisite_ids_json) p
         WHERE t.project_id=?1 AND p.value=?2)",
        params![project_id.to_string(), id.to_string()],
        |row| row.get(0),
    )?)
}

fn require_not_prerequisite_db(
    db: &Connection,
    project_id: Uuid,
    id: Uuid,
) -> Result<(), StoreError> {
    if is_prerequisite_db(db, project_id, id)? {
        return Err(StoreError::Conflict(format!(
            "Task {id} is a prerequisite of another task; remove that prerequisite before deleting it."
        )));
    }
    Ok(())
}

pub(crate) fn require_not_prerequisite_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
) -> Result<(), StoreError> {
    let db = connect(path)?;
    get_connection_in(&db, project_id, id)?;
    require_not_prerequisite_db(&db, project_id, id)
}

/// Reconcile a complete journal snapshot, including a header with no prompts.
pub(crate) fn upsert_native_session(
    path: &Path,
    session: &crate::native_tasks::NativeSessionKey,
    incarnation: &str,
    revision: u64,
    observations: &[crate::native_tasks::NativeTaskObservation],
) -> Result<(), StoreError> {
    let project_id = session.project_id;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let project = crate::project_binding::require_ready_db(&tx, project_id)?;
    let binding = &project.workspace_binding;
    if binding.endpoint.as_deref() != Some(session.endpoint.as_str())
        || binding.durable_id != Some(session.workspace_durable_id)
        || binding.server_incarnation.as_deref() != Some(incarnation)
        || binding.revision != revision
    {
        return Err(StoreError::ProjectConflict(
            "Native observation no longer matches the ready project workspace binding.".into(),
        ));
    }
    let discovered = tx.execute(
        "INSERT OR IGNORE INTO native_task_sessions(project_id,endpoint,workspace_durable_id,session_id) VALUES(?1,?2,?3,?4)",
        params![project_id.to_string(), session.endpoint, session.workspace_durable_id.to_string(), session.session_id],
    )? != 0;
    let mut prompts = HashSet::with_capacity(observations.len());
    for observation in observations {
        let source = &observation.source;
        if source.endpoint != session.endpoint
            || source.workspace_durable_id != session.workspace_durable_id
            || source.session_id != session.session_id
            || source.activity == NativeTaskActivity::Archived
        {
            return Err(StoreError::ProjectConflict(
                "Native prompt does not belong to the observed session.".into(),
            ));
        }
        validate_task_images(&observation.images)?;
        prompts.insert(source.prompt_id.as_str());
    }
    for observation in observations {
        let source = &observation.source;
        let recorded: Option<Option<String>> = tx.query_row(
            "SELECT task_id FROM native_task_prompts WHERE project_id=?1 AND endpoint=?2 AND workspace_durable_id=?3 AND session_id=?4 AND prompt_id=?5",
            params![project_id.to_string(), source.endpoint, source.workspace_durable_id.to_string(), source.session_id, source.prompt_id],
            |row| row.get(0),
        ).optional()?;
        let task_id = match recorded {
            Some(None) => continue, // Deliberately ignored history never backfills.
            Some(Some(id)) => Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery)?,
            None => {
                let ignored = !observation.publish
                    || observation.managed
                    || (!observation.current && discovered);
                let id = (!ignored).then(Uuid::new_v4);
                tx.execute(
                    "INSERT INTO native_task_prompts(project_id,endpoint,workspace_durable_id,session_id,prompt_id,task_id) VALUES(?1,?2,?3,?4,?5,?6)",
                    params![project_id.to_string(), source.endpoint, source.workspace_durable_id.to_string(), source.session_id, source.prompt_id, id.map(|id| id.to_string())],
                )?;
                let Some(id) = id else {
                    continue;
                };
                let task = Task {
                    execution_attempt: None,
                    execution_activity: None,
                    trigger_mode: TaskTriggerMode::Fifo,
                    agent_id: None,
                    assigned_agent: None,
                    isolated_agent: false,
                    id,
                    project_id,
                    title: observation.title.clone(),
                    description: observation.description.clone(),
                    images: observation.images.clone(),
                    prerequisite_ids: Vec::new(),
                    blocked_by: Vec::new(),
                    model: observation.model.clone(),
                    space_id: binding.workspace_id.clone(),
                    space_name: binding.observed_name.clone(),
                    task_kind: TaskKind::Standard,
                    task_config: None,
                    subtasks: Vec::new(),
                    subagents: observation.subagents.clone(),
                    loop_progress: None,
                    status: observation.status,
                    execution_state: observation.execution_state,
                    execution_error: observation.execution_error.clone(),
                    execution_output: observation.execution_output.clone(),
                    context_spaces: Vec::new(),
                    agent_binding: None,
                    native_source: Some(source.clone()),
                };
                insert_task(&tx, &task)?;
                let parent = source
                    .parent_prompt_id
                    .as_ref()
                    .filter(|_| source.steering)
                    .and_then(|parent| {
                        observations.iter().find(|candidate| {
                            candidate.managed
                                && candidate.source.endpoint == source.endpoint
                                && candidate.source.workspace_durable_id
                                    == source.workspace_durable_id
                                && candidate.source.session_id == source.session_id
                                && &candidate.source.prompt_id == parent
                        })
                    })
                    .and_then(|parent| parent.description.as_deref())
                    .and_then(crate::native_tasks::managed_marker)
                    .map(|(_, task)| task);
                place_native_input(&tx, project_id, id, parent)?;
                continue;
            }
        };
        // Archived imports are never ledger owners. Even a damaged ledger cannot
        // revive an archived row or convert a managed task into an observation.
        // Compare persisted projection fields, not a hydrated Task (which also
        // loads contexts, runtime bindings and the derived owner-deletion flag).
        let raw: Option<String> = tx.query_row(
            "SELECT native_source_json FROM tasks WHERE id=?1 AND project_id=?2",
            params![task_id.to_string(), project_id.to_string()],
            |row| row.get(0),
        ).optional()?.ok_or(StoreError::NotFound)?;
        let Some(raw) = raw else {
            return Err(StoreError::Conflict(
                "Native prompt ledger references a managed task.".into(),
            ));
        };
        let previous: crate::types::NativeTaskSource =
            serde_json::from_str(&raw).map_err(crate::workflow::WorkflowError::from)?;
        if previous.activity == NativeTaskActivity::Archived {
            continue;
        }
        if previous.endpoint != source.endpoint
            || previous.workspace_durable_id != source.workspace_durable_id
            || previous.session_id != source.session_id
            || previous.prompt_id != source.prompt_id
        {
            return Err(StoreError::Conflict(
                "Native prompt ledger identity mismatch.".into(),
            ));
        }
        if observation.managed {
            // Later corroboration can identify a managed bridge prompt that was
            // previously observed without ownership evidence. Retract only our
            // duplicate projection; never touch a native session or managed task.
            tx.execute(
                "DELETE FROM tasks WHERE id=?1 AND project_id=?2 AND native_source_json IS NOT NULL",
                params![task_id.to_string(), project_id.to_string()],
            )?;
            tx.execute(
                "UPDATE native_task_prompts SET task_id=NULL WHERE task_id=?1",
                [task_id.to_string()],
            )?;
            bump_ordering_version(&tx, project_id)?;
            continue;
        }
        tx.execute(
            "UPDATE tasks SET title=?3,description=?4,model=?5,space_id=?6,space_name=?7,
             status=?8,execution_state=?9,execution_error=?10,execution_output=?11,native_source_json=?12,images_json=?13,subagents_json=?14
             WHERE id=?1 AND project_id=?2 AND
             (title,description,model,space_id,space_name,status,execution_state,
              execution_error,execution_output,native_source_json,images_json,subagents_json)
             IS NOT (?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![task_id.to_string(), project_id.to_string(), observation.title, observation.description,
                observation.model, binding.workspace_id, binding.observed_name, observation.status.as_str(),
                observation.execution_state.as_str(), observation.execution_error, observation.execution_output,
                serde_json::to_string(source).map_err(crate::workflow::WorkflowError::from)?,
                serde_json::to_string(&observation.images).map_err(crate::workflow::WorkflowError::from)?,
                serde_json::to_string(&observation.subagents).expect("child evidence serializes")],
        )?;
    }
    for task in native_records(&tx, Some(project_id))? {
        let source = &task.source;
        if source.endpoint == session.endpoint
            && source.workspace_durable_id == session.workspace_durable_id
            && source.session_id == session.session_id
            && !prompts.contains(source.prompt_id.as_str())
        {
            mark_native_task_offline(
                &tx,
                task,
                "The native journal no longer contains this prompt.",
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn mark_native_observations_offline(
    path: &Path,
    active: &[crate::native_tasks::NativeSessionKey],
    diagnostic: &str,
    failures: &[crate::native_tasks::SourceFailure],
) -> Result<(), StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let tasks = native_records(&tx, None)?;
    let active: HashSet<_> = active
        .iter()
        .map(|key| {
            (
                key.project_id,
                key.endpoint.as_str(),
                key.workspace_durable_id,
                key.session_id.as_str(),
            )
        })
        .collect();
    for task in tasks {
        let source = &task.source;
        if !active.contains(&(
            task.project_id,
            source.endpoint.as_str(),
            source.workspace_durable_id,
            source.session_id.as_str(),
        )) {
            let diagnostic = failures
                .iter()
                .find_map(|failure| failure.for_source(task.project_id, source))
                .unwrap_or(diagnostic);
            mark_native_task_offline(&tx, task, diagnostic)?;
        }
    }
    tx.commit()?;
    Ok(())
}

struct NativeRecord {
    id: Uuid,
    project_id: Uuid,
    source: crate::types::NativeTaskSource,
    running: bool,
}

fn native_records(db: &Connection, project: Option<Uuid>) -> Result<Vec<NativeRecord>, StoreError> {
    // Reconciliation needs identities, not potentially large prompt/output bodies.
    let mut statement = db.prepare(
        "SELECT id,project_id,native_source_json,execution_state='running' FROM tasks
         WHERE native_source_json IS NOT NULL AND (?1 IS NULL OR project_id=?1)",
    )?;
    Ok(statement
        .query_map([project.map(|id| id.to_string())], |row| {
            Ok(NativeRecord {
                id: row
                    .get::<_, String>(0)?
                    .parse()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                project_id: row
                    .get::<_, String>(1)?
                    .parse()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                source: serde_json::from_str(&row.get::<_, String>(2)?).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?,
                running: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?)
}

fn mark_native_task_offline(
    db: &Connection,
    task: NativeRecord,
    diagnostic: &str,
) -> Result<(), StoreError> {
    let mut source = task.source;
    if source.activity == NativeTaskActivity::Archived
        || (source.activity == NativeTaskActivity::Offline
            && source.diagnostic.as_deref() == Some(diagnostic)
            && !task.running)
    {
        return Ok(());
    }
    source.activity = NativeTaskActivity::Offline;
    source.diagnostic = Some(diagnostic.into());
    db.execute(
        "UPDATE tasks SET native_source_json=?2,
         execution_state=CASE WHEN execution_state='running' THEN 'idle' ELSE execution_state END WHERE id=?1",
        params![task.id.to_string(), serde_json::to_string(&source).map_err(crate::workflow::WorkflowError::from)?],
    )?;
    Ok(())
}

fn supported_schema_version(db: &Connection) -> Result<i32, StoreError> {
    let version = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if !matches!(version, 0 | 1) {
        return Err(StoreError::ProjectConflict(format!(
            "Unsupported Trackr database schema version {version}; no migration committed."
        )));
    }
    Ok(version)
}

pub fn initialize(path: &Path) -> Result<(), StoreError> {
    initialize_inner(path, false)
}

/// Offline migration also checks retained data before committing the write.
pub fn initialize_checked(path: &Path) -> Result<(), StoreError> {
    initialize_inner(path, true)
}

fn initialize_inner(path: &Path, check_integrity: bool) -> Result<(), StoreError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut connection = connect(path)?;
    supported_schema_version(&connection)?;
    // Read snapshots must not block short session-lease and task-state commits.
    // Select the persistent mode before opening the migration transaction.
    let journal_mode: String =
        connection.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if journal_mode != "wal" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("Trackr requires SQLite journal_mode=wal; database returned {journal_mode}"),
        )
        .into());
    }
    // Rebuilding the projects table must not cascade through its owned rows.
    // This connection is private to migration; verify references before commit.
    connection.pragma_update(None, "foreign_keys", false)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version = supported_schema_version(&transaction)?;
    migrate_project_terminology(&transaction)?;
    let had_projects = table_exists(&transaction, "projects")?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS projects (
             id TEXT PRIMARY KEY NOT NULL,
             name TEXT NOT NULL,
             selected INTEGER NOT NULL DEFAULT 0 CHECK (selected IN (0, 1))
         );
         CREATE UNIQUE INDEX IF NOT EXISTS projects_single_selected ON projects(selected) WHERE selected = 1;
         CREATE TABLE IF NOT EXISTS managed_agents (
             id TEXT PRIMARY KEY NOT NULL,
             project_id TEXT NOT NULL REFERENCES projects(id),
             name TEXT NOT NULL,
             model TEXT NOT NULL,
             color TEXT NOT NULL,
             paused INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1))
         );
         CREATE INDEX IF NOT EXISTS managed_agents_project ON managed_agents(project_id);
         CREATE TABLE IF NOT EXISTS native_agent_deletions (
             project_id TEXT NOT NULL REFERENCES projects(id),
             endpoint TEXT NOT NULL,
             workspace_durable_id TEXT NOT NULL,
             agent_id TEXT NOT NULL,
             tab_id TEXT NOT NULL,
             session_file TEXT NOT NULL,
             PRIMARY KEY(project_id,endpoint,workspace_durable_id,agent_id,tab_id,session_file)
         );
         CREATE TABLE IF NOT EXISTS native_runtime_task_deletions (
             task_id TEXT PRIMARY KEY NOT NULL REFERENCES tasks(id) ON DELETE CASCADE
         );
         CREATE TABLE IF NOT EXISTS pending_native_exits (
             project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
             slot_key TEXT NOT NULL,
             runtime_id TEXT NOT NULL UNIQUE,
             PRIMARY KEY(project_id,slot_key)
         );
         CREATE TABLE IF NOT EXISTS tasks (
             id TEXT PRIMARY KEY NOT NULL,
             title TEXT NOT NULL,
             description TEXT,
             images_json TEXT NOT NULL DEFAULT '[]',
             prerequisite_ids_json TEXT NOT NULL DEFAULT '[]',
             model TEXT,
             agent_id TEXT REFERENCES managed_agents(id),
             space_id TEXT,
             space_name TEXT,
             task_kind TEXT NOT NULL DEFAULT 'standard' CHECK (task_kind IN ('standard', 'agentic_loop', 'prompt_user_to_complete_task', 'ask_user')),
             task_config_json TEXT,
             subtasks_json TEXT NOT NULL DEFAULT '[]',
             status TEXT NOT NULL CHECK (status IN ('todo', 'doing', 'done')),
             execution_state TEXT NOT NULL DEFAULT 'idle' CHECK (execution_state IN ('idle', 'running', 'failed', 'succeeded')),
             execution_error TEXT,
             execution_output TEXT,
             project_id TEXT NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000' REFERENCES projects(id)
         );
         CREATE TABLE IF NOT EXISTS context_spaces (
             id TEXT PRIMARY KEY NOT NULL,
             ordinal INTEGER NOT NULL UNIQUE CHECK (ordinal > 0),
             name TEXT NOT NULL UNIQUE,
             file_path TEXT NOT NULL,
             text TEXT NOT NULL,
             file_sha256 TEXT NOT NULL,
             revision INTEGER NOT NULL CHECK (revision > 0)
         );
         CREATE TABLE IF NOT EXISTS context_space_sequence (
             id INTEGER PRIMARY KEY CHECK (id = 1),
             next_ordinal INTEGER NOT NULL CHECK (next_ordinal > 0)
         );
         INSERT OR IGNORE INTO context_space_sequence(id, next_ordinal) VALUES (1, 1);
         CREATE TABLE IF NOT EXISTS task_context_spaces (
             task_id TEXT NOT NULL,
             context_space_id TEXT NOT NULL,
             PRIMARY KEY (task_id, context_space_id)
         );
         CREATE INDEX IF NOT EXISTS task_context_spaces_context_id
             ON task_context_spaces(context_space_id);",
    )?;
    if !column_exists(&transaction, "managed_agents", "paused")? {
        transaction.execute(
            "ALTER TABLE managed_agents ADD COLUMN paused INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1))",
            [],
        )?;
    }
    if !column_exists(&transaction, "managed_agents", "deleted")? {
        transaction.execute(
            "ALTER TABLE managed_agents ADD COLUMN deleted INTEGER NOT NULL DEFAULT 0 CHECK (deleted IN (0, 1))",
            [],
        )?;
    }
    // Only an explicit save import grants new provisioning intent. In particular,
    // upgrading an old roster must not recreate owners already gone from Herdr.
    if !column_exists(&transaction, "managed_agents", "provision_pending")? {
        transaction.execute(
            "ALTER TABLE managed_agents ADD COLUMN provision_pending INTEGER NOT NULL DEFAULT 0 CHECK (provision_pending IN (0, 1))",
            [],
        )?;
    }
    if !had_projects {
        transaction.execute(
            "INSERT INTO projects(id,name,selected) VALUES(?1,'Project 1',1)",
            [DEFAULT_PROJECT_ID.to_string()],
        )?;
    }
    let columns = {
        let mut statement = transaction.prepare("PRAGMA table_info(tasks)")?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        columns
    };
    for (column, statement) in [
        (
            "images_json",
            "ALTER TABLE tasks ADD COLUMN images_json TEXT NOT NULL DEFAULT '[]'",
        ),
        (
            "prerequisite_ids_json",
            "ALTER TABLE tasks ADD COLUMN prerequisite_ids_json TEXT NOT NULL DEFAULT '[]'",
        ),
        ("model", "ALTER TABLE tasks ADD COLUMN model TEXT"),
        (
            "agent_id",
            "ALTER TABLE tasks ADD COLUMN agent_id TEXT REFERENCES managed_agents(id)",
        ),
        ("space_id", "ALTER TABLE tasks ADD COLUMN space_id TEXT"),
        ("space_name", "ALTER TABLE tasks ADD COLUMN space_name TEXT"),
        (
            "task_kind",
            "ALTER TABLE tasks ADD COLUMN task_kind TEXT NOT NULL DEFAULT 'standard'",
        ),
        (
            "task_config_json",
            "ALTER TABLE tasks ADD COLUMN task_config_json TEXT",
        ),
        (
            "subtasks_json",
            "ALTER TABLE tasks ADD COLUMN subtasks_json TEXT NOT NULL DEFAULT '[]'",
        ),
        (
            "subagents_json",
            "ALTER TABLE tasks ADD COLUMN subagents_json TEXT NOT NULL DEFAULT '[]'",
        ),
        (
            "loop_progress_json",
            "ALTER TABLE tasks ADD COLUMN loop_progress_json TEXT",
        ),
        (
            "execution_state",
            "ALTER TABLE tasks ADD COLUMN execution_state TEXT NOT NULL DEFAULT 'idle' CHECK (execution_state IN ('idle', 'running', 'failed', 'succeeded'))",
        ),
        (
            "execution_error",
            "ALTER TABLE tasks ADD COLUMN execution_error TEXT",
        ),
        (
            "execution_output",
            "ALTER TABLE tasks ADD COLUMN execution_output TEXT",
        ),
        (
            "project_id",
            "ALTER TABLE tasks ADD COLUMN project_id TEXT NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000'",
        ),
    ] {
        if !columns
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(column))
        {
            transaction.execute(statement, [])?;
        }
    }
    let table_sql: String = transaction.query_row(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='tasks'",
        [],
        |row| row.get(0),
    )?;
    if table_sql.contains("'todo_list'")
        || !table_sql.contains("'ask_user'")
        || table_sql.contains("'meta_task'")
        || table_sql.contains("usage_policy")
        || table_sql.contains("'human_task'")
        || table_sql.contains("'human_dialog'")
    {
        let legacy_configs = crate::todo_migration::legacy_task_configs(&transaction)?;
        let ordering = if columns
            .iter()
            .any(|column| column.eq_ignore_ascii_case("ordering_position"))
        {
            "ordering_position"
        } else {
            "ROW_NUMBER() OVER (PARTITION BY project_id ORDER BY rowid) - 1"
        };
        let native_source = if columns.iter().any(|column| column == "native_source_json") {
            "native_source_json"
        } else {
            "NULL"
        };
        let trigger_mode = if column_exists(&transaction, "tasks", "trigger_mode")? {
            "trigger_mode"
        } else {
            "'fifo'"
        };
        transaction.execute_batch(&format!(
            "DROP INDEX IF EXISTS tasks_single_doing;
             CREATE TABLE tasks_migrated (
                 id TEXT PRIMARY KEY NOT NULL,
                 title TEXT NOT NULL,
                 description TEXT,
                 images_json TEXT NOT NULL DEFAULT '[]',
                 prerequisite_ids_json TEXT NOT NULL DEFAULT '[]',
                 model TEXT,
                 agent_id TEXT REFERENCES managed_agents(id),
                 space_id TEXT,
                 space_name TEXT,
                 task_kind TEXT NOT NULL DEFAULT 'standard' CHECK (task_kind IN ('standard', 'agentic_loop', 'prompt_user_to_complete_task', 'ask_user')),
                 task_config_json TEXT,
                 subtasks_json TEXT NOT NULL DEFAULT '[]',
                 subagents_json TEXT NOT NULL DEFAULT '[]',
                 loop_progress_json TEXT,
                 status TEXT NOT NULL CHECK (status IN ('todo', 'doing', 'done')),
                 execution_state TEXT NOT NULL DEFAULT 'idle' CHECK (execution_state IN ('idle', 'running', 'failed', 'succeeded')),
                 execution_error TEXT,
                 execution_output TEXT,
                 project_id TEXT NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000' REFERENCES projects(id),
                 ordering_position INTEGER NOT NULL DEFAULT 0,
                 trigger_mode TEXT NOT NULL DEFAULT 'fifo'
                     CHECK (trigger_mode IN ('fifo','fifo_entry_connection_only_exit','connection_only_entry_fifo_exit','connection_only')),
                 native_source_json TEXT
             );
             INSERT INTO tasks_migrated
                 (rowid, id, title, description, model, space_id, space_name, task_kind,
                  task_config_json, subtasks_json, status, execution_state, execution_error,
                  execution_output, project_id, ordering_position, native_source_json, images_json, loop_progress_json, agent_id, prerequisite_ids_json, subagents_json, trigger_mode)
             SELECT rowid, id, title, description, model, space_id, space_name,
                    CASE task_kind WHEN 'orchestration' THEN 'standard'
                         WHEN 'human_task' THEN 'prompt_user_to_complete_task'
                         WHEN 'human_dialog' THEN 'ask_user'
                         WHEN 'meta_task' THEN 'standard'
                         WHEN 'todo_list' THEN 'standard' ELSE task_kind END,
                    CASE WHEN task_kind = 'orchestration' THEN NULL ELSE task_config_json END,
                    CASE WHEN task_kind = 'orchestration' THEN '[]' ELSE subtasks_json END,
                    status, execution_state, execution_error, execution_output,
                    COALESCE(project_id, '00000000-0000-0000-0000-000000000000'), {ordering}, {native_source}, images_json, loop_progress_json, agent_id, prerequisite_ids_json, subagents_json, {trigger_mode}
             FROM tasks;
             DROP TABLE tasks;
             ALTER TABLE tasks_migrated RENAME TO tasks;",
        ))?;
        for (rowid, config) in legacy_configs {
            transaction.execute(
                "UPDATE tasks SET task_config_json=?1 WHERE rowid=?2",
                params![config, rowid],
            )?;
        }
    }
    if !column_exists(&transaction, "tasks", "trigger_mode")? {
        transaction.execute(
            "ALTER TABLE tasks ADD COLUMN trigger_mode TEXT NOT NULL DEFAULT 'fifo'
             CHECK (trigger_mode IN ('fifo','fifo_entry_connection_only_exit','connection_only_entry_fifo_exit','connection_only'))",
            [],
        )?;
    }
    let task_schema: String = transaction.query_row(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='tasks'",
        [],
        |row| row.get(0),
    )?;
    if !task_schema.contains("'fifo_entry_connection_only_exit'") {
        // Replace only the constrained column, retaining every row, foreign key,
        // task identity and ordering position in this migration transaction.
        transaction.execute_batch(
            "ALTER TABLE tasks ADD COLUMN routing_mode_migration TEXT NOT NULL DEFAULT 'fifo'
             CHECK (routing_mode_migration IN ('fifo','fifo_entry_connection_only_exit','connection_only_entry_fifo_exit','connection_only'));
             UPDATE tasks SET routing_mode_migration=trigger_mode;
             ALTER TABLE tasks DROP COLUMN trigger_mode;
             ALTER TABLE tasks RENAME COLUMN routing_mode_migration TO trigger_mode;"
        )?;
    }
    let has_position: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name='ordering_position')",
        [],
        |row| row.get(0),
    )?;
    if !has_position {
        transaction.execute_batch(
            "ALTER TABLE tasks ADD COLUMN ordering_position INTEGER NOT NULL DEFAULT 0;
             WITH ordered AS (
                 SELECT id, ROW_NUMBER() OVER (PARTITION BY project_id ORDER BY rowid) - 1 AS position FROM tasks
             )
             UPDATE tasks SET ordering_position=(SELECT position FROM ordered WHERE ordered.id=tasks.id);",
        )?;
    }
    let has_version: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('projects') WHERE name='ordering_version')",
        [],
        |row| row.get(0),
    )?;
    if !has_version {
        transaction.execute_batch(
            "ALTER TABLE projects ADD COLUMN ordering_version INTEGER NOT NULL DEFAULT 0 CHECK (ordering_version >= 0);",
        )?;
    }
    if !column_exists(&transaction, "projects", "max_parallel_tasks")? {
        transaction.execute_batch(
            "ALTER TABLE projects ADD COLUMN max_parallel_tasks INTEGER NOT NULL DEFAULT 1 CHECK (max_parallel_tasks BETWEEN 1 AND 16);",
        )?;
    }
    if !column_exists(&transaction, "projects", "max_agents")? {
        transaction.execute_batch(
            "ALTER TABLE projects ADD COLUMN max_agents INTEGER NOT NULL DEFAULT 16 CHECK (max_agents BETWEEN 1 AND 65535);",
        )?;
    }
    let unique_names: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_index_list('projects') i
         JOIN pragma_index_info(i.name) c WHERE i.\"unique\"=1 AND c.name='name')",
        [],
        |row| row.get(0),
    )?;
    if unique_names {
        // Native labels are not identities and may legitimately be identical.
        // Preserve row order and all owned project fields while removing only
        // the obsolete name uniqueness constraint.
        transaction.execute_batch(
            "CREATE TABLE projects_identity_migration (
                id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL,
                selected INTEGER NOT NULL DEFAULT 0 CHECK(selected IN (0,1)),
                ordering_version INTEGER NOT NULL DEFAULT 0 CHECK(ordering_version>=0),
                max_parallel_tasks INTEGER NOT NULL DEFAULT 1 CHECK(max_parallel_tasks BETWEEN 1 AND 16),
                max_agents INTEGER NOT NULL DEFAULT 16 CHECK(max_agents BETWEEN 1 AND 65535));
             INSERT INTO projects_identity_migration(rowid,id,name,selected,ordering_version,max_parallel_tasks,max_agents)
                SELECT rowid,id,name,selected,ordering_version,max_parallel_tasks,max_agents FROM projects;
             DROP TABLE projects;
             ALTER TABLE projects_identity_migration RENAME TO projects;
             CREATE UNIQUE INDEX projects_single_selected ON projects(selected) WHERE selected=1;",
        )?;
    }
    if !column_exists(&transaction, "tasks", "native_source_json")? {
        transaction.execute("ALTER TABLE tasks ADD COLUMN native_source_json TEXT", [])?;
    }
    transaction.execute(
        "UPDATE tasks SET title=CASE
             WHEN json_extract(native_source_json,'$.steering')=1 THEN 'OMP Steering - time unavailable'
             ELSE 'OMP Prompt - time unavailable' END
         WHERE native_source_json IS NOT NULL AND title NOT GLOB CASE
             WHEN json_extract(native_source_json,'$.steering')=1 THEN 'OMP Steering - *'
             ELSE 'OMP Prompt - *' END",
        [],
    )?;
    // Native Failed already records a confirmed terminal outcome, even after the
    // session goes offline. Managed Doing/Failed rows instead remain retryable.
    transaction.execute(
        "UPDATE tasks SET status='done'
         WHERE native_source_json IS NOT NULL AND status='doing' AND execution_state='failed'",
        [],
    )?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS native_task_sessions (
             project_id TEXT NOT NULL REFERENCES projects(id),
             endpoint TEXT NOT NULL,
             workspace_durable_id TEXT NOT NULL,
             session_id TEXT NOT NULL,
             PRIMARY KEY(project_id,endpoint,workspace_durable_id,session_id)
         );
         CREATE TABLE IF NOT EXISTS native_task_prompts (
             project_id TEXT NOT NULL REFERENCES projects(id),
             endpoint TEXT NOT NULL,
             workspace_durable_id TEXT NOT NULL,
             session_id TEXT NOT NULL,
             prompt_id TEXT NOT NULL,
             task_id TEXT UNIQUE,
             PRIMARY KEY(project_id,endpoint,workspace_durable_id,session_id,prompt_id)
         );",
    )?;
    transaction.execute_batch(
        "CREATE INDEX IF NOT EXISTS tasks_project_order ON tasks(project_id, ordering_position);",
    )?;
    transaction.execute_batch(
        "UPDATE tasks SET project_id = '00000000-0000-0000-0000-000000000000' WHERE project_id IS NULL;
         DROP INDEX IF EXISTS tasks_single_doing;",
    )?;
    crate::workflow::initialize(&transaction)?;
    crate::routing::initialize(&transaction)?;
    crate::usage::initialize(&transaction)?;
    crate::project_saves::initialize(&transaction)?;
    // Legacy Trackr databases have user_version 0. Inspect potentially large
    // archive blobs only once; a failed migration rolls back the stamp too.
    if version == 0 {
        crate::project_saves::repair_native_board_history(&transaction)?;
        transaction.pragma_update(None, "user_version", 1)?;
    }
    crate::interaction_migration::stored_json(&transaction)?;
    crate::questions::initialize(&transaction)?;
    crate::todos::initialize(&transaction)?;
    crate::presence::initialize(&transaction)?;
    crate::maintenance::initialize(&transaction)?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS afk_task_deletions (
             task_id TEXT PRIMARY KEY NOT NULL,
             project_id TEXT NOT NULL,
             task_json TEXT NOT NULL,
             position INTEGER NOT NULL CHECK(position >= 0),
             deleted_at_ms INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS afk_task_deletions_expiry
             ON afk_task_deletions(deleted_at_ms);
         CREATE INDEX IF NOT EXISTS afk_task_deletions_project
             ON afk_task_deletions(project_id, deleted_at_ms);",
    )?;
    crate::project_binding::initialize(&transaction)?;
    crate::todo_migration::stored_json(&transaction)?;
    if transaction
        .prepare("PRAGMA foreign_key_check")?
        .exists([])?
    {
        return Err(StoreError::ProjectConflict(
            "Project migration would leave invalid ownership references; no changes committed."
                .into(),
        ));
    }
    if check_integrity {
        let result: String = transaction.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
        if result != "ok" {
            return Err(StoreError::ProjectConflict(format!(
                "SQLite integrity check failed: {result}; no migration committed."
            )));
        }
    }
    transaction.commit()?;
    Ok(())
}

pub fn projects(path: &Path) -> Result<(Vec<Project>, Option<Uuid>), StoreError> {
    let mut connection = connect(path)?;
    // Discovery can retire an unbound project while the launcher is reading
    // the inventory. Read the rows, their bindings and selection at one revision.
    let snapshot = connection.transaction()?;
    let spaces = {
        let mut statement = snapshot.prepare("SELECT id FROM projects ORDER BY rowid")?;
        statement.query_and_then([], |row| {
            let id: String = row.get(0)?;
            let id = Uuid::parse_str(&id)
                .map_err(|_| StoreError::Sql(rusqlite::Error::InvalidQuery))?;
            crate::project_binding::project_db(&snapshot, id)
        })?.collect::<Result<Vec<_>, StoreError>>()?
    };
    let selected = selected_project_optional_db(&snapshot)?;
    snapshot.commit()?;
    Ok((spaces, selected))
}

fn selected_project_optional_db(connection: &Connection) -> Result<Option<Uuid>, StoreError> {
    let selected = connection
        .query_row("SELECT id FROM projects WHERE selected=1", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()?;
    selected
        .map(|id| Uuid::parse_str(&id).map_err(|_| StoreError::Sql(rusqlite::Error::InvalidQuery)))
        .transpose()
}

fn selected_project_db(connection: &Connection) -> Result<Uuid, StoreError> {
    selected_project_optional_db(connection)?
        .ok_or_else(|| StoreError::Validation(ValidationError::new("no workspace is selected")))
}

pub fn selected_project(path: &Path) -> Result<Uuid, StoreError> {
    selected_project_db(&connect(path)?)
}

pub fn delete_project(path: &Path, id: Uuid) -> Result<Option<Uuid>, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let project = crate::project_binding::project_db(&transaction, id)?;
    crate::todos::require_no_pending_db(&transaction, id)
        .map_err(|error| StoreError::ProjectConflict(error.to_string()))?;
    if project
        .workspace_binding
        .operation
        .as_ref()
        .is_some_and(|operation| matches!(operation.state.as_str(), "pending" | "uncertain"))
    {
        return Err(StoreError::ProjectConflict(
            "Resolve the outstanding workspace operation before deleting its evidence.".into(),
        ));
    }
    let retained: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM project_session_provenance WHERE project_id=?1 AND active=1) OR EXISTS(SELECT 1 FROM project_managed_runtimes WHERE project_id=?1)",
    [id.to_string()],|row|row.get(0))?;
    if retained {
        return Err(StoreError::ProjectConflict(
            "Retained session cleanup is unresolved; refusing to erase ownership evidence.".into(),
        ));
    }
    let target = transaction
        .query_row(
            "SELECT selected, rowid FROM projects WHERE id=?1",
            [id.to_string()],
            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?
        .ok_or(StoreError::ProjectNotFound)?;
    if target.0 {
        let fallback: Option<String> = transaction
            .query_row(
                "SELECT id FROM projects WHERE id<>?1
         ORDER BY CASE WHEN rowid>?2 THEN 0 ELSE 1 END, rowid LIMIT 1",
                params![id.to_string(), target.1],
                |row| row.get(0),
            )
            .optional()?;
        transaction.execute(
            "UPDATE projects SET selected=0 WHERE id=?1",
            [id.to_string()],
        )?;
        if let Some(fallback) = fallback {
            transaction.execute("UPDATE projects SET selected=1 WHERE id=?1", [&fallback])?;
        }
    }

    crate::project_saves::archive_deleted_db(&transaction, id)
        .map_err(|error| StoreError::ProjectConflict(error.to_string()))?;
    crate::todos::delete_project_db(&transaction, id)
        .map_err(|error| StoreError::ProjectConflict(error.to_string()))?;
    let owned_connections = "SELECT id FROM connections WHERE project_id=?1";
    let owned_decisions = "SELECT d.id FROM connection_decisions d
    JOIN connections c ON c.id=d.connection_id WHERE c.project_id=?1";
    for statement in [
    "DELETE FROM project_workspace_operations WHERE project_id=?1".into(),
    "DELETE FROM project_workspace_bindings WHERE project_id=?1".into(),
    "DELETE FROM project_session_provenance WHERE project_id=?1".into(),
    "DELETE FROM project_managed_runtimes WHERE project_id=?1".into(),
    "DELETE FROM project_managed_prompt_sources WHERE project_id=?1".into(),
    "DELETE FROM shared_questions WHERE project_id=?1".into(),
    "DELETE FROM question_bindings WHERE project_id=?1".into(),
    format!("DELETE FROM connection_decision_events WHERE decision_id IN ({owned_decisions})"),
    format!("DELETE FROM connection_task_history WHERE decision_id IN ({owned_decisions})"),
    format!("DELETE FROM connection_queue_skips WHERE decision_id IN ({owned_decisions})"),
    format!("DELETE FROM connection_task_admissions WHERE decision_id IN ({owned_decisions})"),
    format!("DELETE FROM connection_decisions WHERE id IN ({owned_decisions})"),
    format!("DELETE FROM connection_revisions WHERE id IN ({owned_connections})"),
    "DELETE FROM connection_task_attempts WHERE task_id IN
        (SELECT id FROM tasks WHERE project_id=?1)"
        .into(),
    "DELETE FROM task_context_spaces WHERE task_id IN
        (SELECT id FROM tasks WHERE project_id=?1)"
        .into(),
    "DELETE FROM connections WHERE project_id=?1".into(),
    "DELETE FROM connection_generations WHERE project_id=?1".into(),
    "DELETE FROM workflow_runs WHERE project_id=?1".into(),
    "DELETE FROM workflow_definitions WHERE project_id=?1".into(),
    "DELETE FROM project_import_archives WHERE project_id=?1".into(),
    "DELETE FROM imported_dialog_bindings WHERE project_id=?1".into(),
    "DELETE FROM presence_deferred_tasks WHERE task_id IN (SELECT id FROM tasks WHERE project_id=?1)".into(),
    "DELETE FROM afk_task_deletions WHERE project_id=?1".into(),
    "DELETE FROM native_task_prompts WHERE project_id=?1".into(),
    "DELETE FROM native_task_sessions WHERE project_id=?1".into(),
    "DELETE FROM native_agent_deletions WHERE project_id=?1".into(),
    "DELETE FROM tasks WHERE project_id=?1".into(),
    "DELETE FROM managed_agents WHERE project_id=?1".into(),
] {
    transaction.execute(&statement, [id.to_string()])?;
}
    if table_exists(&transaction, "project_managed_sessions")? {
        transaction.execute(
            "DELETE FROM project_managed_sessions WHERE project_id=?1",
            [id.to_string()],
        )?;
    }
    if transaction.execute("DELETE FROM projects WHERE id=?1", [id.to_string()])? != 1 {
        return Err(StoreError::ProjectNotFound);
    }
    let selected = selected_project_optional_db(&transaction)?;
    transaction.commit()?;
    Ok(selected)
}

pub fn select_project(path: &Path, id: Uuid) -> Result<(), StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute("UPDATE projects SET selected=0 WHERE selected=1", [])?;
    if transaction.execute(
        "UPDATE projects SET selected=1 WHERE id=?1",
        [id.to_string()],
    )? != 1
    {
        return Err(StoreError::ProjectNotFound);
    }
    transaction.commit()?;
    Ok(())
}

pub fn require_project(path: &Path, id: Uuid) -> Result<(), StoreError> {
    let found: Option<i64> = connect(path)?
        .query_row(
            "SELECT 1 FROM projects WHERE id=?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    found.map(|_| ()).ok_or(StoreError::ProjectNotFound)
}

fn project_parallelism_db(db: &Connection, project_id: Uuid) -> Result<u16, StoreError> {
    db.query_row(
        "SELECT max_parallel_tasks FROM projects WHERE id=?1",
        [project_id.to_string()],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(StoreError::ProjectNotFound)
}

/// Persisted exclusive work owns admission even when the in-memory worker is recovering.
fn exclusive_work_db(db: &Connection, project_id: Uuid) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM workflow_runs WHERE project_id=?1
             AND (status IN ('running','waiting','interrupted')
                  OR EXISTS(SELECT 1 FROM json_each(snapshot,'$.nodes')
                            WHERE json_extract(value,'$.status') IN ('running','waiting','interrupted'))))
         OR EXISTS(SELECT 1 FROM connection_generations WHERE project_id=?1
                   AND json_extract(snapshot,'$.status')='running')
         OR EXISTS(SELECT 1 FROM todo_transitions WHERE project_id=?1 AND outcome='pending')",
        [project_id.to_string()],
        |row| row.get(0),
    )?)
}

pub fn control_parallelism_in(
    path: &Path,
    project_id: Uuid,
    input: ProjectParallelism,
) -> Result<Project, StoreError> {
    input.validate()?;
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    project_parallelism_db(&transaction, project_id)?;
    transaction.execute(
        "UPDATE projects SET max_parallel_tasks=?2 WHERE id=?1",
        params![project_id.to_string(), input.max_parallel_tasks],
    )?;
    let project = crate::project_binding::project_db(&transaction, project_id)?;
    transaction.commit()?;
    Ok(project)
}

/// Serialize capacity changes with roster creation so neither can overtake the other.
pub fn control_agent_limit_in(
    path: &Path,
    project_id: Uuid,
    input: crate::types::ProjectAgentLimit,
) -> Result<Project, StoreError> {
    input.validate()?;
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut project = crate::project_binding::project_db(&transaction, project_id)?;
    let count: u64 = transaction.query_row(
        "SELECT COUNT(*) FROM managed_agents WHERE project_id=?1 AND deleted=0",
        [project_id.to_string()],
        |row| row.get(0),
    )?;
    if count > u64::from(input.max_agents) {
        return Err(StoreError::Conflict(format!(
            "Agent limit cannot be below the current managed roster count ({count})."
        )));
    }
    transaction.execute(
        "UPDATE projects SET max_agents=?2 WHERE id=?1",
        params![project_id.to_string(), input.max_agents],
    )?;
    project.max_agents = input.max_agents;
    transaction.commit()?;
    Ok(project)
}

pub(crate) fn managed_agent_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ManagedAgent> {
    Ok(ManagedAgent {
        id: Uuid::parse_str(&row.get::<_, String>(0)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        project_id: Uuid::parse_str(&row.get::<_, String>(1)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        name: row.get(2)?,
        model: row.get(3)?,
        color: row.get(4)?,
        paused: row.get(5)?,
    })
}

pub(crate) fn list_managed_agents_db(
    db: &Connection,
    project_id: Uuid,
) -> Result<ManagedAgentList, StoreError> {
    ordering_version(db, project_id)?;
    let mut statement = db.prepare(
        "SELECT id,project_id,name,model,color,paused FROM managed_agents WHERE project_id=?1 AND deleted=0 ORDER BY rowid",
    )?;
    Ok(ManagedAgentList {
        agents: statement
            .query_map([project_id.to_string()], managed_agent_from_row)?
            .collect::<Result<Vec<_>, _>>()?,
    })
}

pub(crate) fn annotate_managed_hierarchy(
    path: &Path,
    hierarchy: &mut crate::types::HerdrHierarchy,
) -> Result<(), StoreError> {
    let db = connect(path)?;
    let mut statement = db.prepare(
        "SELECT a.id,r.evidence FROM managed_agents a JOIN project_managed_runtimes r
         ON r.project_id=a.project_id AND
            (r.slot_key='agent:'||a.id OR r.slot_key GLOB 'agent:'||a.id||':task:*')
         WHERE a.deleted=0 AND json_extract(r.evidence,'$.phase')='running'",
    )?;
    let records = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for record in records {
        let (owner, raw) = record?;
        let owner = Uuid::parse_str(&owner)
            .map_err(|error| StoreError::ManagedAgentConflict(error.to_string()))?;
        let evidence: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|error| StoreError::ManagedAgentConflict(error.to_string()))?;
        for agent in &mut hierarchy.agents {
            let exact_source = hierarchy.workspaces.iter().any(|workspace| {
                workspace.id == agent.workspace_id
                    && evidence["identity"]["endpoint"].as_str()
                        == Some(workspace.endpoint.as_str())
                    && evidence["identity"]["incarnation"].as_str()
                        == Some(workspace.server_incarnation.as_str())
            });
            if exact_source
                && evidence["workspace"].as_str() == Some(agent.workspace_id.as_str())
                && evidence["pane"].as_str() == Some(agent.pane_id.as_str())
                && evidence["tab"].as_str() == Some(agent.tab_id.as_str())
            {
                agent.managed_agent_id = Some(owner);
            }
        }
    }
    for agent in &mut hierarchy.agents {
        agent.native_mutable = match hierarchy
            .workspaces
            .iter()
            .find(|workspace| workspace.id == agent.workspace_id)
        {
            Some(source) if agent.native_mutable => !native_agent_is_owned_db(
                &db,
                &source.endpoint,
                &source.server_incarnation,
                &agent.workspace_id,
                &agent.pane_id,
                &agent.tab_id,
                agent.native_session_file.as_deref(),
            )?,
            _ => false,
        };
    }
    Ok(())
}

/// Ownership is physical-source evidence, not a named-roster annotation or label.
/// Retain protection across external renames, partial launches and shared slots.
pub(crate) fn native_agent_is_owned(
    path: &Path,
    endpoint: &str,
    incarnation: &str,
    workspace: &str,
    pane: &str,
    tab: &str,
    session_file: Option<&str>,
) -> Result<bool, StoreError> {
    native_agent_is_owned_db(
        &connect(path)?,
        endpoint,
        incarnation,
        workspace,
        pane,
        tab,
        session_file,
    )
}

pub(crate) fn require_focusable_owner(
    path: &Path,
    project: Uuid,
    endpoint: &str,
    incarnation: &str,
    witness: &crate::herdr::NativeAgentWitness,
) -> Result<(), StoreError> {
    let db = connect(path)?;
    if !native_agent_is_owned_db(&db, endpoint, incarnation, &witness.workspace_id,
        &witness.pane_id, &witness.tab_id, witness.session_file())? {
        return Ok(()); // An external, freshly witnessed live native agent.
    }
    // Ownership protection also matches incomplete/provenance-only records.
    // Those do not authorize focus: require one exact running, nondeleted owner.
    let exact: bool = db.query_row(
        "SELECT count(*)=1 AND coalesce(min(
            project_id=?1 AND json_extract(evidence,'$.workspace')=?4
            AND json_extract(evidence,'$.tab')=?6 AND json_extract(evidence,'$.phase')='running'
            AND json_extract(evidence,'$.name')=?7
            AND json_extract(evidence,'$.session_file')=?8
            AND (r.slot_key NOT GLOB 'agent:*' OR EXISTS (
                SELECT 1 FROM managed_agents a WHERE a.project_id=r.project_id AND a.deleted=0
                AND (r.slot_key='agent:'||a.id OR r.slot_key GLOB 'agent:'||a.id||':task:*')
            ))),0)
         FROM project_managed_runtimes r WHERE json_extract(evidence,'$.identity.endpoint')=?2
         AND json_extract(evidence,'$.identity.incarnation')=?3 AND json_extract(evidence,'$.pane')=?5",
        params![project.to_string(),endpoint,incarnation,witness.workspace_id,witness.pane_id,
            witness.tab_id,witness.name,witness.session_file()], |row| row.get(0),
    )?;
    if !exact {
        return Err(StoreError::ProjectConflict("Native focus target has stale, ambiguous or quarantined runtime ownership.".into()));
    }
    Ok(())
}

pub(crate) fn native_owned_runtime(
    path: &Path,
    project: Uuid,
    endpoint: &str,
    incarnation: &str,
    workspace: &str,
    pane: &str,
    tab: &str,
    expected_name: &str,
) -> Result<Option<(String, Uuid)>, StoreError> {
    let db = connect(path)?;
    let mut statement = db.prepare(
        "SELECT slot_key,runtime_id,json_extract(evidence,'$.name') FROM project_managed_runtimes WHERE project_id=?1
         AND json_extract(evidence,'$.identity.endpoint')=?2
         AND json_extract(evidence,'$.identity.incarnation')=?3
         AND json_extract(evidence,'$.workspace')=?4
         AND json_extract(evidence,'$.pane')=?5 AND json_extract(evidence,'$.tab')=?6",
    )?;
    let rows = statement
        .query_map(
            params![
                project.to_string(),
                endpoint,
                incarnation,
                workspace,
                pane,
                tab
            ],
            |row| {
                let runtime: String = row.get(1)?;
                Ok((
                    row.get::<_, String>(0)?,
                    Uuid::parse_str(&runtime).map_err(|_| rusqlite::Error::InvalidQuery)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    if rows.len() > 1 {
        return Err(StoreError::ProjectConflict(
            "Native pane has ambiguous runtime ownership.".into(),
        ));
    }
    match rows.into_iter().next() {
        Some((slot, runtime, name)) if name == expected_name => Ok(Some((slot, runtime))),
        Some(_) => Err(StoreError::ProjectConflict(
            "The selected native runtime name changed before deletion.".into(),
        )),
        None => Ok(None),
    }
}

pub(crate) fn require_runtime_identity(
    path: &Path,
    project: Uuid,
    slot: &str,
    runtime: Uuid,
) -> Result<(), StoreError> {
    let current: Option<Uuid> = connect(path)?
        .query_row(
            "SELECT runtime_id FROM project_managed_runtimes WHERE project_id=?1 AND slot_key=?2",
            params![project.to_string(), slot],
            |row| {
                let runtime: String = row.get(0)?;
                Uuid::parse_str(&runtime).map_err(|_| rusqlite::Error::InvalidQuery)
            },
        )
        .optional()?;
    if current.is_some_and(|current| current != runtime) {
        return Err(StoreError::ProjectConflict(
            "The selected native runtime changed before deletion.".into(),
        ));
    }
    Ok(())
}

pub(crate) fn pending_native_exits(
    path: &Path,
    project: Uuid,
) -> Result<Vec<(String, Uuid)>, StoreError> {
    let db = connect(path)?;
    let mut statement = db.prepare(
        "SELECT e.slot_key,e.runtime_id FROM pending_native_exits e WHERE e.project_id=?1
         AND NOT EXISTS(SELECT 1 FROM pending_native_exits parent WHERE parent.project_id=e.project_id
             AND parent.slot_key GLOB 'agent:*' AND e.slot_key GLOB parent.slot_key||':task:*')",
    )?;
    Ok(statement
        .query_map([project.to_string()], |row| {
            let runtime: String = row.get(1)?;
            Ok((
                row.get(0)?,
                runtime.parse().map_err(|_| rusqlite::Error::InvalidQuery)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?)
}

pub(crate) fn native_runtime_task_deleted_in(
    path: &Path,
    project: Uuid,
    task: Uuid,
) -> Result<bool, StoreError> {
    Ok(connect(path)?.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_runtime_task_deletions d
         JOIN tasks t ON t.id=d.task_id WHERE t.project_id=?1 AND t.id=?2)",
        params![project.to_string(), task.to_string()],
        |row| row.get(0),
    )?)
}

pub(crate) fn retire_native_runtime_tasks(
    path: &Path,
    project: Uuid,
    slot: &str,
    runtime: Uuid,
    tasks: &[Task],
) -> Result<(), StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for task in tasks {
        tx.execute(
            "INSERT OR IGNORE INTO native_runtime_task_deletions(task_id)
             SELECT id FROM tasks WHERE id=?1 AND project_id=?2 AND native_source_json IS NULL",
            params![task.id.to_string(), project.to_string()],
        )?;
        tx.execute(
            "UPDATE tasks SET execution_state='failed',execution_error='Native agent deleted; explicit retry or reassignment required.'
             WHERE id=?1 AND project_id=?2 AND native_source_json IS NULL AND status!='done'",
            params![task.id.to_string(), project.to_string()],
        )?;
    }
    tx.execute(
        "DELETE FROM pending_native_exits WHERE project_id=?1 AND slot_key=?2 AND runtime_id=?3",
        params![project.to_string(), slot, runtime.to_string()],
    )?;
    tx.commit()?;
    Ok(())
}

fn native_agent_is_owned_db(
    db: &Connection,
    endpoint: &str,
    incarnation: &str,
    workspace: &str,
    pane: &str,
    tab: &str,
    session_file: Option<&str>,
) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM (
             SELECT evidence FROM project_managed_runtimes
             UNION ALL SELECT evidence FROM project_managed_prompt_sources
           ) r
           WHERE json_extract(r.evidence,'$.identity.endpoint')=?1
             AND json_extract(r.evidence,'$.identity.incarnation')=?2
             AND (
               json_extract(r.evidence,'$.pane')=?4
               OR (json_extract(r.evidence,'$.workspace')=?3
                   AND json_extract(r.evidence,'$.pane') IS NULL
                   AND (json_extract(r.evidence,'$.tab')=?5
                        OR json_extract(r.evidence,'$.tab') IS NULL))
             )
         ) OR EXISTS(
           SELECT 1 FROM project_session_provenance p
           LEFT JOIN project_managed_runtimes r
             ON r.project_id=p.project_id AND r.slot_key=p.slot_key
           LEFT JOIN question_sessions s ON s.instance_id=p.instance_id
           WHERE p.endpoint=?1 AND p.incarnation=?2
             AND (
               (?6 IS NOT NULL AND json_extract(s.snapshot,'$.session_file')=?6)
               OR (p.workspace_id=?3 AND p.active=1 AND (
                    r.runtime_id IS NULL
                    OR json_extract(r.evidence,'$.identity.endpoint') IS NOT ?1
                    OR json_extract(r.evidence,'$.identity.incarnation') IS NOT ?2
                    OR json_extract(r.evidence,'$.workspace') IS NOT ?3
                    OR json_extract(r.evidence,'$.pane') IS NULL
               ))
             )
         ) OR EXISTS(
           SELECT 1 FROM project_managed_runtimes r
           JOIN project_workspace_bindings b ON b.project_id=r.project_id
           WHERE b.endpoint=?1 AND b.incarnation=?2 AND b.workspace_id=?3
             AND (json_extract(r.evidence,'$.identity.endpoint') IS NULL
                  OR json_extract(r.evidence,'$.identity.incarnation') IS NULL
                  OR json_extract(r.evidence,'$.workspace') IS NULL)
         )",
        params![endpoint, incarnation, workspace, pane, tab, session_file],
        |row| row.get(0),
    )?)
}

pub fn list_managed_agents_in(
    path: &Path,
    project_id: Uuid,
) -> Result<ManagedAgentList, StoreError> {
    list_managed_agents_db(&connect(path)?, project_id)
}

fn get_managed_agent_db(
    db: &Connection,
    project_id: Uuid,
    id: Uuid,
) -> Result<ManagedAgent, StoreError> {
    db.query_row(
        "SELECT id,project_id,name,model,color,paused FROM managed_agents WHERE project_id=?1 AND id=?2 AND deleted=0",
        params![project_id.to_string(), id.to_string()],
        managed_agent_from_row,
    )
    .optional()?
    .ok_or(StoreError::ManagedAgentNotFound)
}

pub fn get_managed_agent_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
) -> Result<ManagedAgent, StoreError> {
    get_managed_agent_db(&connect(path)?, project_id, id)
}

fn require_agent_capacity_db(db: &Connection, project_id: Uuid) -> Result<(), StoreError> {
    let (limit, count): (u16, u64) = db.query_row(
        "SELECT max_agents, (SELECT COUNT(*) FROM managed_agents WHERE project_id=?1 AND deleted=0)
         FROM projects WHERE id=?1",
        [project_id.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?.ok_or(StoreError::ProjectNotFound)?;
    if count >= u64::from(limit) {
        return Err(StoreError::ManagedAgentConflict(format!(
            "Managed agent capacity reached ({count}/{limit}). Raise the project agent limit before creating another agent."
        )));
    }
    Ok(())
}

pub(crate) fn require_agent_capacity_in(path: &Path, project_id: Uuid) -> Result<(), StoreError> {
    require_agent_capacity_db(&connect(path)?, project_id)
}

pub fn create_managed_agent_in(
    path: &Path,
    project_id: Uuid,
    input: CreateManagedAgent,
) -> Result<ManagedAgent, StoreError> {
    let input = input.normalize()?;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_agent_capacity_db(&tx, project_id)?;
    let agent = ManagedAgent {
        id: Uuid::new_v4(),
        project_id,
        name: input.name,
        model: input.model,
        color: input.color,
        paused: false,
    };
    tx.execute(
        "INSERT INTO managed_agents(id,project_id,name,model,color,paused,provision_pending) VALUES(?1,?2,?3,?4,?5,?6,1)",
        params![
            agent.id.to_string(),
            project_id.to_string(),
            agent.name,
            agent.model,
            agent.color,
            agent.paused
        ],
    )?;
    tx.commit()?;
    Ok(agent)
}

pub fn update_managed_agent_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    input: UpdateManagedAgent,
) -> Result<ManagedAgent, StoreError> {
    let input = input.normalize()?;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut agent = get_managed_agent_db(&tx, project_id, id)?;
    let prefix = format!("agent:{id}");
    let unconfirmed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_managed_runtimes WHERE project_id=?1
         AND (slot_key=?2 OR slot_key GLOB ?3) AND json_extract(evidence,'$.model') IS NOT ?4)",
        params![
            project_id.to_string(),
            prefix,
            format!("agent:{id}:task:*"),
            input.model
        ],
        |row| row.get(0),
    )?;
    if unconfirmed || (table_exists(&tx, "managed_model_changes")? && tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM managed_model_changes m JOIN project_managed_runtimes r
         ON r.runtime_id=m.runtime_id WHERE r.project_id=?1 AND (r.slot_key=?2 OR r.slot_key GLOB ?3)
         AND m.receipt IS NULL)",
        params![project_id.to_string(), prefix, format!("agent:{id}:task:*")], |row| row.get::<_, bool>(0),
    )?) {
        return Err(StoreError::ManagedAgentConflict(
            "Native model selection is not confirmed for every retained owner runtime.".into(),
        ));
    }
    tx.execute(
        "UPDATE managed_agents SET name=?3,color=?4,model=?5 WHERE project_id=?1 AND id=?2",
        params![
            project_id.to_string(),
            id.to_string(),
            input.name,
            input.color,
            input.model
        ],
    )?;
    agent.name = input.name;
    agent.color = input.color;
    agent.model = input.model;
    // Current ordinary work follows its owner's selected policy. Completed rows,
    // native messages, workflow revisions and attempt/history snapshots stay intact.
    tx.execute(
        "UPDATE tasks SET model=?3 WHERE project_id=?1 AND agent_id=?2
         AND native_source_json IS NULL AND status!='done'",
        params![project_id.to_string(), id.to_string(), agent.model],
    )?;
    tx.commit()?;
    Ok(agent)
}

/// Fence an absence observation against a rebind or a concurrent root acquisition.
/// A task-local child slot is not the independent owner's root; the actor drains
/// those exact children through the normal managed-owner deletion path.
pub(crate) fn pause_unenrolled_owner(
    path: &Path, project: Uuid, owner: Uuid, revision: u64,
) -> Result<bool, StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if crate::project_binding::require_ready_db(&tx, project)?.workspace_binding.revision != revision {
        return Err(StoreError::ProjectConflict("Workspace changed during roster reconciliation.".into()));
    }
    let changed = tx.execute(
        "UPDATE managed_agents SET paused=1 WHERE project_id=?1 AND id=?2 AND deleted=0 AND provision_pending=0
         AND NOT EXISTS(SELECT 1 FROM project_managed_runtimes WHERE project_id=?1 AND slot_key=?3)
         AND NOT EXISTS(SELECT 1 FROM project_session_provenance WHERE project_id=?1 AND slot_key=?3 AND active=1)",
        params![project.to_string(), owner.to_string(), format!("agent:{owner}")],
    )?;
    tx.commit()?;
    Ok(changed == 1)
}

pub fn control_managed_agent_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    input: ControlManagedAgent,
) -> Result<ManagedAgent, StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut agent = get_managed_agent_db(&tx, project_id, id)?;
    agent.paused = !input.playing;
    tx.execute(
        "UPDATE managed_agents SET paused=?3 WHERE project_id=?1 AND id=?2",
        params![project_id.to_string(), id.to_string(), agent.paused],
    )?;
    tx.commit()?;
    Ok(agent)
}
pub(crate) fn retire_managed_native_projections(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
) -> Result<(), StoreError> {
    let db = connect(path)?;
    get_managed_agent_db(&db, project_id, id)?;
    db.execute(
        "INSERT OR IGNORE INTO native_agent_deletions(project_id,endpoint,workspace_durable_id,agent_id,tab_id,session_file)
         SELECT ?1,json_extract(r.evidence,'$.identity.endpoint'),json_extract(b.binding,'$.durable_id'),
             json_extract(r.evidence,'$.pane'),json_extract(r.evidence,'$.tab'),json_extract(r.evidence,'$.session_file')
         FROM project_managed_runtimes r JOIN project_workspace_bindings b ON b.project_id=r.project_id
         WHERE r.project_id=?1 AND (r.slot_key=?2 OR r.slot_key GLOB ?3)
           AND json_extract(r.evidence,'$.identity.endpoint')=b.endpoint
           AND json_extract(r.evidence,'$.workspace')=b.workspace_id
           AND json_extract(b.binding,'$.durable_id') IS NOT NULL
           AND json_extract(r.evidence,'$.pane') IS NOT NULL
           AND json_extract(r.evidence,'$.tab') IS NOT NULL
           AND json_extract(r.evidence,'$.session_file') IS NOT NULL",
        params![project_id.to_string(), format!("agent:{id}"), format!("agent:{id}:task:*")],
    )?;
    Ok(())
}

pub fn delete_managed_agent_in(path: &Path, project_id: Uuid, id: Uuid) -> Result<(), StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    get_managed_agent_db(&tx, project_id, id)?;
    let retained: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_managed_runtimes WHERE project_id=?1
             AND (slot_key=?2 OR slot_key GLOB ?3))
         OR EXISTS(SELECT 1 FROM project_session_provenance WHERE project_id=?1 AND active=1
             AND (slot_key=?2 OR slot_key GLOB ?3))",
        params![
            project_id.to_string(),
            format!("agent:{id}"),
            format!("agent:{id}:task:*")
        ],
        |row| row.get(0),
    )?;
    if retained {
        return Err(StoreError::ManagedAgentConflict(
            "Owned native runtime cleanup must finish before deleting this managed agent.".into(),
        ));
    }
    tx.execute(
        "UPDATE managed_agents SET deleted=1,paused=1 WHERE project_id=?1 AND id=?2",
        params![project_id.to_string(), id.to_string()],
    )?;
    tx.execute(
        "DELETE FROM pending_native_exits WHERE project_id=?1 AND (slot_key=?2 OR slot_key GLOB ?3)",
        params![project_id.to_string(), format!("agent:{id}"), format!("agent:{id}:task:*")],
    )?;
    tx.commit()?;
    Ok(())
}

fn validated_managed_agent_db(
    db: &Connection,
    task: &Task,
) -> Result<Option<ManagedAgent>, StoreError> {
    let Some(id) = task.agent_id else {
        return Ok(None);
    };
    if !task.owns_agent() {
        return Err(ValidationError::new(
            "Native observations and human-only tasks cannot be assigned a managed agent.",
        )
        .into());
    }
    let agent = get_managed_agent_db(db, task.project_id, id)?;
    if task.status != Status::Done
        && task
            .model
            .as_ref()
            .is_some_and(|model| model != &agent.model)
    {
        return Err(ValidationError::new(
            "The task model must exactly match its assigned managed agent.",
        )
        .into());
    }
    Ok(Some(agent))
}

/// Call only on a task hydrated from the roster inside the admission transaction.
fn require_managed_agent_permitted(task: &Task) -> Result<(), StoreError> {
    if task
        .assigned_agent
        .as_ref()
        .is_some_and(|agent| agent.paused)
    {
        return Err(StoreError::ManagedAgentConflict(
            "The assigned managed agent is paused. Play that agent before starting this task."
                .into(),
        ));
    }
    Ok(())
}

pub(crate) fn resolve_managed_agent_db(db: &Connection, task: &mut Task) -> Result<(), StoreError> {
    // Projection metadata from saves or callers never supplies execution authority.
    task.assigned_agent = None;
    if let Some(agent) = validated_managed_agent_db(db, task)? {
        if task.model.is_none() {
            task.model = Some(agent.model.clone());
        }
        task.assigned_agent = Some(agent);
    }
    Ok(())
}

pub fn resolve_managed_agent_in(path: &Path, task: &mut Task) -> Result<(), StoreError> {
    resolve_managed_agent_db(&connect(path)?, task)
}

pub(crate) fn delete_native_agent_projection(
    path: &Path,
    project_id: Uuid,
    endpoint: &str,
    workspace: Uuid,
    agent: &str,
    tab: &str,
    session_file: Option<&str>,
) -> Result<(), StoreError> {
    let db = connect(path)?;
    db.execute(
        "INSERT OR IGNORE INTO native_agent_deletions(project_id,endpoint,workspace_durable_id,agent_id,tab_id,session_file)
         SELECT ?1,?2,?3,?4,?5,?6 WHERE ?6 IS NOT NULL
         UNION SELECT ?1,?2,?3,?4,?5,json_extract(native_source_json,'$.session_file')
         FROM tasks WHERE project_id=?1
           AND json_extract(native_source_json,'$.endpoint')=?2
           AND json_extract(native_source_json,'$.workspace_durable_id')=?3
           AND json_extract(native_source_json,'$.agent_id')=?4
           AND json_extract(native_source_json,'$.tab_id')=?5
           AND (?6 IS NULL OR json_extract(native_source_json,'$.session_file')=?6)",
        params![project_id.to_string(), endpoint, workspace.to_string(), agent, tab, session_file],
    )?;
    Ok(())
}

pub(crate) fn hydrate_managed_agent_db(db: &Connection, task: &mut Task) -> Result<(), StoreError> {
    if let Some(source) = task.native_source.as_mut() {
        source.agent_deleted |= db.query_row(
            "SELECT EXISTS(SELECT 1 FROM native_agent_deletions WHERE project_id=?1 AND endpoint=?2
             AND workspace_durable_id=?3 AND agent_id=?4 AND tab_id=?5 AND session_file=?6)",
            params![
                task.project_id.to_string(),
                source.endpoint,
                source.workspace_durable_id.to_string(),
                source.agent_id,
                source.tab_id,
                source.session_file
            ],
            |row| row.get::<_, bool>(0),
        )?;
    }
    task.assigned_agent = None;
    if let Some(id) = task.agent_id {
        if !task.owns_agent() {
            return Err(ValidationError::new(
                "Native observations and human-only tasks cannot be assigned a managed agent.",
            )
            .into());
        }
        // Deleted owners remain immutable historical identities, never roster or
        // admission authority. Their paused tombstones keep retained work inert.
        let agent = db.query_row(
            "SELECT id,project_id,name,model,color,paused FROM managed_agents WHERE project_id=?1 AND id=?2",
            params![task.project_id.to_string(), id.to_string()],
            managed_agent_from_row,
        ).optional()?.ok_or(StoreError::ManagedAgentNotFound)?;
        if task.status != Status::Done {
            task.model = Some(agent.model.clone());
        }
        task.assigned_agent = Some(agent);
    }
    Ok(())
}

pub fn list_context_spaces(path: &Path) -> Result<ContextSpaceList, StoreError> {
    let connection = connect(path)?;
    let mut statement = connection.prepare(
        "SELECT id, ordinal, name, file_path, text, file_sha256, revision
         FROM context_spaces ORDER BY ordinal",
    )?;
    Ok(ContextSpaceList {
        context_spaces: statement
            .query_map([], context_space_from_row)?
            .collect::<Result<Vec<_>, _>>()?,
    })
}

pub fn get_context_space(path: &Path, id: Uuid) -> Result<ContextSpace, StoreError> {
    context_space_connection(&connect(path)?, id)
}

pub fn create_context_space(
    path: &Path,
    input: CreateContextSpace,
) -> Result<ContextSpace, StoreError> {
    let input = input.normalize()?;
    let file_path = canonical_context_file_path(&input.file_path)?;
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if context_name_exists(&transaction, &input.name, None)? {
        return Err(ValidationError::new("a context space with this name already exists").into());
    }
    let (text, file_sha256, created_file) = match context_file_exists(&file_path)? {
        true => {
            let (text, file_sha256) = read_context_file(&file_path)?;
            if let Some(supplied) = input.text {
                if supplied != text {
                    return Err(StoreError::Conflict(
                        "Context file already exists with different contents; reload it before creating this context space."
                            .into(),
                    ));
                }
            }
            (text, file_sha256, None)
        }
        false => {
            let text = input.text.ok_or_else(|| {
                ValidationError::new(
                    "context file is missing; provide text to create a new context file",
                )
            })?;
            let created = create_context_file(&file_path, &text)?;
            (text, created.sha256.clone(), Some(created))
        }
    };
    let ordinal: i64 = transaction.query_row(
        "SELECT next_ordinal FROM context_space_sequence WHERE id=1",
        [],
        |row| row.get(0),
    )?;
    if ordinal == i64::MAX {
        return Err(StoreError::Conflict(
            "context space ordinal limit exhausted".into(),
        ));
    }
    transaction.execute(
        "UPDATE context_space_sequence SET next_ordinal=?1 WHERE id=1",
        [ordinal + 1],
    )?;
    let context_space = ContextSpace {
        id: Uuid::new_v4(),
        ordinal: ordinal
            .try_into()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        numeral: roman_numeral(
            ordinal
                .try_into()
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        ),
        name: input.name,
        file_path: context_file_path_string(&file_path)?,
        text,
        file_sha256,
        revision: 1,
    };
    transaction.execute(
        "INSERT INTO context_spaces(id, ordinal, name, file_path, text, file_sha256, revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            context_space.id.to_string(),
            ordinal,
            context_space.name,
            context_space.file_path,
            context_space.text,
            context_space.file_sha256,
            context_space.revision,
        ],
    )?;
    transaction.commit()?;
    if let Some(created_file) = created_file {
        created_file.commit();
    }
    Ok(context_space)
}

pub fn update_context_space(
    path: &Path,
    id: Uuid,
    input: UpdateContextSpace,
) -> Result<ContextSpace, StoreError> {
    let input = input.normalize()?;
    let file_path = canonical_context_file_path(&input.file_path)?;
    let file_path_string = context_file_path_string(&file_path)?;
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = context_space_connection(&transaction, id)?;
    if current.revision != input.expected_revision {
        return Err(StoreError::Conflict(
            "Context space changed since it was loaded; reload before saving.".into(),
        ));
    }
    if context_name_exists(&transaction, &input.name, Some(id))? {
        return Err(ValidationError::new("a context space with this name already exists").into());
    }
    let same_file = file_path_string == current.file_path;
    // An omitted/null text explicitly imports the selected file without writing it.
    let import_file = input.text.is_none();
    let text = match input.text {
        Some(text) => text,
        None => read_context_file(&file_path)?.0,
    };
    if same_file && !import_file {
        let (_, digest) = read_context_file(&file_path)?;
        if digest != current.file_sha256 {
            return Err(StoreError::Conflict(
                "Context file changed outside Trackr; reload it explicitly with text:null or choose a new file location to preserve the external changes.".into(),
            ));
        }
    }
    let revision = current
        .revision
        .checked_add(1)
        .filter(|revision| *revision <= i64::MAX as u64)
        .ok_or_else(|| StoreError::Conflict("context space revision limit exhausted".into()))?;
    let file_sha256 = context_digest(&text);
    // Validate the database mutation before changing any file. The transaction
    // rolls back if the non-overwriting file operation cannot complete.
    transaction.execute(
        "UPDATE context_spaces
         SET name=?2, file_path=?3, text=?4, file_sha256=?5, revision=?6
         WHERE id=?1 AND revision=?7",
        params![
            id.to_string(),
            input.name,
            file_path_string,
            text,
            file_sha256,
            revision,
            input.expected_revision,
        ],
    )?;
    let replaced = same_file && !import_file && text != current.text;
    let created_file = if same_file && !import_file {
        if replaced {
            replace_context_file(&file_path, &current.file_sha256, &text)?;
        }
        None
    } else if context_file_exists(&file_path)? {
        let (existing, _) = read_context_file(&file_path)?;
        if existing != text {
            return Err(StoreError::Conflict(
                "The new context file already exists with different contents; it will not be overwritten.".into(),
            ));
        }
        None
    } else if import_file {
        return Err(StoreError::ContextFile(
            "Context file disappeared while reloading.".into(),
        ));
    } else {
        Some(create_context_file(&file_path, &text)?)
    };
    if let Err(error) = transaction.commit() {
        if replaced {
            replace_context_file(&file_path, &file_sha256, &current.text).map_err(|restore| {
                StoreError::ContextFile(format!(
                    "Context database save failed ({error}); the file could not be restored safely ({restore})."
                ))
            })?;
        }
        return Err(error.into());
    }
    if let Some(created_file) = created_file {
        created_file.commit();
    }
    Ok(ContextSpace {
        name: input.name,
        file_path: file_path_string,
        text,
        file_sha256,
        revision,
        ..current
    })
}

pub fn delete_context_space(path: &Path, id: Uuid) -> Result<(), StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    context_space_connection(&transaction, id)?;
    let assignment_count: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM task_context_spaces WHERE context_space_id=?1",
        [id.to_string()],
        |row| row.get(0),
    )?;
    if assignment_count != 0 {
        return Err(StoreError::Conflict(
            "Remove this context space from every assigned task before deleting it.".into(),
        ));
    }
    transaction.execute("DELETE FROM context_spaces WHERE id=?1", [id.to_string()])?;
    transaction.commit()?;
    Ok(())
}

pub fn task_context_spaces_in(
    path: &Path,
    project_id: Uuid,
    task_id: Uuid,
) -> Result<TaskContextSpaceList, StoreError> {
    let connection = connect(path)?;
    get_connection_in(&connection, project_id, task_id)?;
    Ok(TaskContextSpaceList {
        context_spaces: task_context_space_references(&connection, task_id)?,
    })
}

pub(crate) fn require_assignable_context_target(task: &Task) -> Result<(), StoreError> {
    if task.task_kind == TaskKind::AskUser {
        return Err(ValidationError::new(
            "Ask User tasks use an external session and cannot receive shared execution context.",
        ).into());
    }
    Ok(())
}

pub fn assign_context_space_in(
    path: &Path,
    project_id: Uuid,
    task_id: Uuid,
    input: AssignContextSpace,
) -> Result<Task, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_connection_in(&transaction, project_id, task_id)?;
    require_managed_task(&task)?;
    if task.execution_state == ExecutionState::Running {
        return Err(StoreError::Conflict(
            "Context assignments cannot change while this task is executing.".into(),
        ));
    }
    require_assignable_context_target(&task)?;
    context_space_connection(&transaction, input.context_space_id)?;
    transaction.execute(
        "INSERT OR IGNORE INTO task_context_spaces(task_id, context_space_id) VALUES (?1, ?2)",
        params![task_id.to_string(), input.context_space_id.to_string()],
    )?;
    let task = get_connection_in(&transaction, project_id, task_id)?;
    transaction.commit()?;
    Ok(task)
}

pub fn unassign_context_space_in(
    path: &Path,
    project_id: Uuid,
    task_id: Uuid,
    context_space_id: Uuid,
) -> Result<Task, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_connection_in(&transaction, project_id, task_id)?;
    require_managed_task(&task)?;
    if task.execution_state == ExecutionState::Running {
        return Err(StoreError::Conflict(
            "Context assignments cannot change while this task is executing.".into(),
        ));
    }
    context_space_connection(&transaction, context_space_id)?;
    if transaction.execute(
        "DELETE FROM task_context_spaces WHERE task_id=?1 AND context_space_id=?2",
        params![task_id.to_string(), context_space_id.to_string()],
    )? == 0
    {
        return Err(StoreError::ContextAssignmentNotFound);
    }
    let task = get_connection_in(&transaction, project_id, task_id)?;
    transaction.commit()?;
    Ok(task)
}

pub fn execution_context_spaces_in(
    path: &Path,
    project_id: Uuid,
    task_id: Uuid,
) -> Result<Vec<ContextSpace>, StoreError> {
    let connection = connect(path)?;
    require_managed_task(&get_connection_in(&connection, project_id, task_id)?)?;
    let mut statement = connection.prepare(
        "SELECT c.id, c.ordinal, c.name, c.file_path, c.text, c.file_sha256, c.revision
         FROM task_context_spaces a
         JOIN context_spaces c ON c.id=a.context_space_id
         WHERE a.task_id=?1
         ORDER BY c.ordinal",
    )?;
    let mut contexts = statement
        .query_map([task_id.to_string()], context_space_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    let mut total_bytes = 0_usize;
    for context in &mut contexts {
        let (text, digest) = read_context_file(Path::new(&context.file_path))?;
        if digest != context.file_sha256 {
            return Err(StoreError::ContextFile(format!(
                "Assigned context {} ({}) changed outside Trackr; reload or save it before dispatch.",
                context.numeral, context.name
            )));
        }
        total_bytes = total_bytes.checked_add(text.len()).ok_or_else(|| {
            StoreError::ContextFile("assigned context text size overflowed".into())
        })?;
        if total_bytes > MAX_CONTEXT_TEXT_BYTES {
            return Err(StoreError::ContextFile(format!(
                "Assigned context spaces exceed the {MAX_CONTEXT_TEXT_BYTES}-byte dispatch limit."
            )));
        }
        context.text = text;
    }
    Ok(contexts)
}

fn context_space_connection(connection: &Connection, id: Uuid) -> Result<ContextSpace, StoreError> {
    connection
        .query_row(
            "SELECT id, ordinal, name, file_path, text, file_sha256, revision
             FROM context_spaces WHERE id=?1",
            [id.to_string()],
            context_space_from_row,
        )
        .optional()?
        .ok_or(StoreError::ContextNotFound)
}

fn context_name_exists(
    connection: &Connection,
    name: &str,
    except: Option<Uuid>,
) -> Result<bool, StoreError> {
    let found: Option<i64> = match except {
        Some(id) => connection
            .query_row(
                "SELECT 1 FROM context_spaces WHERE name=?1 AND id<>?2",
                params![name, id.to_string()],
                |row| row.get(0),
            )
            .optional()?,
        None => connection
            .query_row(
                "SELECT 1 FROM context_spaces WHERE name=?1",
                [name],
                |row| row.get(0),
            )
            .optional()?,
    };
    Ok(found.is_some())
}

fn task_context_space_references(
    connection: &Connection,
    task_id: Uuid,
) -> Result<Vec<ContextSpaceReference>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT c.id, c.ordinal, c.name
         FROM task_context_spaces a
         JOIN context_spaces c ON c.id=a.context_space_id
         WHERE a.task_id=?1
         ORDER BY c.ordinal",
    )?;
    Ok(statement
        .query_map([task_id.to_string()], |row| {
            let id: String = row.get(0)?;
            let ordinal: i64 = row.get(1)?;
            let ordinal = u64::try_from(ordinal).map_err(|_| rusqlite::Error::InvalidQuery)?;
            Ok(ContextSpaceReference {
                id: Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery)?,
                ordinal,
                numeral: roman_numeral(ordinal),
                name: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?)
}

fn context_space_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ContextSpace> {
    let id: String = row.get(0)?;
    let ordinal: i64 = row.get(1)?;
    let revision: i64 = row.get(6)?;
    let ordinal = u64::try_from(ordinal).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(ContextSpace {
        id: Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery)?,
        ordinal,
        numeral: roman_numeral(ordinal),
        name: row.get(2)?,
        file_path: row.get(3)?,
        text: row.get(4)?,
        file_sha256: row.get(5)?,
        revision: u64::try_from(revision).map_err(|_| rusqlite::Error::InvalidQuery)?,
    })
}

fn roman_numeral(mut value: u64) -> String {
    const DIGITS: &[(u64, &str)] = &[
        (1_000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut numeral = String::new();
    for &(number, symbol) in DIGITS {
        while value >= number {
            numeral.push_str(symbol);
            value -= number;
        }
    }
    numeral
}

fn canonical_context_file_path(value: &str) -> Result<PathBuf, StoreError> {
    let path = Path::new(value);
    let parent = path
        .parent()
        .ok_or_else(|| StoreError::ContextFile("Context file has no parent directory.".into()))?;
    let parent = fs::canonicalize(parent).map_err(|error| {
        StoreError::ContextFile(format!(
            "Could not access the context file directory: {error}"
        ))
    })?;
    if !parent.is_dir() {
        return Err(StoreError::ContextFile(
            "Context file parent is not a directory.".into(),
        ));
    }
    let name = path
        .file_name()
        .ok_or_else(|| StoreError::ContextFile("Context file path has no file name.".into()))?;
    let path = parent.join(name);
    if fs::symlink_metadata(&path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(StoreError::ContextFile(
            "Context file must not be a symbolic link; select its resolved regular-file path."
                .into(),
        ));
    }
    Ok(path)
}

fn context_file_path_string(path: &Path) -> Result<String, StoreError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| StoreError::ContextFile("Context file path is not valid UTF-8.".into()))
}

fn context_file_exists(path: &Path) -> Result<bool, StoreError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                Err(StoreError::ContextFile(
                    "Context file must not be a symbolic link.".into(),
                ))
            } else {
                Ok(true)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(StoreError::ContextFile(format!(
            "Could not inspect context file: {error}"
        ))),
    }
}

fn context_digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn read_context_file(path: &Path) -> Result<(String, String), StoreError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| {
            StoreError::ContextFile(format!(
                "Could not open context file {}: {error}",
                path.display()
            ))
        })?;
    let metadata = file.metadata().map_err(|error| {
        StoreError::ContextFile(format!(
            "Could not inspect context file {}: {error}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(StoreError::ContextFile(format!(
            "Context file {} is not a regular file.",
            path.display()
        )));
    }
    if metadata.len() > MAX_CONTEXT_TEXT_BYTES as u64 {
        return Err(StoreError::ContextFile(format!(
            "Context file {} exceeds the {MAX_CONTEXT_TEXT_BYTES}-byte limit.",
            path.display()
        )));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    (&mut file)
        .take(MAX_CONTEXT_TEXT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            StoreError::ContextFile(format!(
                "Could not read context file {}: {error}",
                path.display()
            ))
        })?;
    if bytes.len() > MAX_CONTEXT_TEXT_BYTES {
        return Err(StoreError::ContextFile(format!(
            "Context file {} exceeds the {MAX_CONTEXT_TEXT_BYTES}-byte limit.",
            path.display()
        )));
    }
    if file
        .metadata()
        .map_err(|error| {
            StoreError::ContextFile(format!(
                "Could not recheck context file {}: {error}",
                path.display()
            ))
        })?
        .len()
        != metadata.len()
    {
        return Err(StoreError::ContextFile(format!(
            "Context file {} changed while it was being read; reload and retry.",
            path.display()
        )));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        StoreError::ContextFile(format!("Context file {} must be UTF-8.", path.display()))
    })?;
    if text.contains('\0') {
        return Err(StoreError::ContextFile(format!(
            "Context file {} contains a NUL byte.",
            path.display()
        )));
    }
    let digest = context_digest(&text);
    Ok((text, digest))
}

struct NewContextFile {
    path: PathBuf,
    sha256: String,
    committed: bool,
}

impl NewContextFile {
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for NewContextFile {
    fn drop(&mut self) {
        if !self.committed
            && read_context_file(&self.path).is_ok_and(|(_, digest)| digest == self.sha256)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn context_temp_path(path: &Path) -> Result<PathBuf, StoreError> {
    let parent = path
        .parent()
        .ok_or_else(|| StoreError::ContextFile("Context file has no parent directory.".into()))?;
    Ok(parent.join(format!(".trackr-context-{}.tmp", Uuid::new_v4().simple())))
}

fn write_context_temp(path: &Path, text: &str) -> Result<PathBuf, StoreError> {
    let temporary = context_temp_path(path)?;
    let write = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&temporary)
            .map_err(|error| {
                StoreError::ContextFile(format!(
                    "Could not create a private temporary context file: {error}"
                ))
            })?;
        file.write_all(text.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|error| {
                StoreError::ContextFile(format!("Could not save context text: {error}"))
            })
    })();
    if write.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write.map(|()| temporary)
}

fn sync_context_parent(path: &Path) -> Result<(), StoreError> {
    let parent = path
        .parent()
        .ok_or_else(|| StoreError::ContextFile("Context file has no parent directory.".into()))?;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| {
            StoreError::ContextFile(format!("Could not sync context file directory: {error}"))
        })
}

fn create_context_file(path: &Path, text: &str) -> Result<NewContextFile, StoreError> {
    let temporary = write_context_temp(path, text)?;
    if let Err(error) = fs::hard_link(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(if error.kind() == std::io::ErrorKind::AlreadyExists {
            StoreError::Conflict(
                "Context file appeared while saving; reload it before retrying.".into(),
            )
        } else {
            StoreError::ContextFile(format!(
                "Could not create context file without overwriting an existing target: {error}"
            ))
        });
    }
    let _ = fs::remove_file(&temporary);
    let created = NewContextFile {
        path: path.to_path_buf(),
        sha256: context_digest(text),
        committed: false,
    };
    sync_context_parent(path)?;
    Ok(created)
}

fn replace_context_file(path: &Path, expected_sha256: &str, text: &str) -> Result<(), StoreError> {
    let (_, current_sha256) = read_context_file(path)?;
    if current_sha256 != expected_sha256 {
        return Err(StoreError::Conflict(
            "Context file changed outside Trackr; reload it before saving so no external changes are overwritten."
                .into(),
        ));
    }
    let temporary = write_context_temp(path, text)?;
    let result = (|| {
        let (_, current_sha256) = read_context_file(path)?;
        if current_sha256 != expected_sha256 {
            return Err(StoreError::Conflict(
                "Context file changed while saving; reload it before retrying.".into(),
            ));
        }
        fs::rename(&temporary, path).map_err(|error| {
            StoreError::ContextFile(format!(
                "Could not atomically replace context file: {error}"
            ))
        })?;
        sync_context_parent(path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub fn list(path: &Path) -> Result<Vec<Task>, StoreError> {
    list_in(path, DEFAULT_PROJECT_ID)
}

pub fn list_in(path: &Path, project_id: Uuid) -> Result<Vec<Task>, StoreError> {
    Ok(snapshot_in(path, project_id)?.tasks)
}

pub fn snapshot_in(path: &Path, project_id: Uuid) -> Result<TaskList, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let snapshot = snapshot_db_in(&transaction, project_id)?;
    transaction.commit()?;
    Ok(snapshot)
}

fn ordering_version(connection: &Connection, project_id: Uuid) -> Result<u64, StoreError> {
    connection
        .query_row(
            "SELECT ordering_version FROM projects WHERE id=?1",
            [project_id.to_string()],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(StoreError::NotFound)
}

fn bump_ordering_version(connection: &Connection, project_id: Uuid) -> Result<(), StoreError> {
    connection.execute(
        "UPDATE projects SET ordering_version=ordering_version+1 WHERE id=?1",
        [project_id.to_string()],
    )?;
    Ok(())
}

fn write_ordering_in(
    connection: &Connection,
    project_id: Uuid,
    task_ids: impl IntoIterator<Item = Uuid>,
) -> Result<(), StoreError> {
    let mut changed = false;
    let mut update = connection.prepare(
        "UPDATE tasks SET ordering_position=?1 WHERE id=?2 AND project_id=?3 AND ordering_position<>?1",
    )?;
    for (position, id) in task_ids.into_iter().enumerate() {
        changed |= update.execute(params![
            position as i64,
            id.to_string(),
            project_id.to_string()
        ])? != 0;
    }
    if changed {
        bump_ordering_version(connection, project_id)?;
    }
    Ok(())
}

const AFK_DELETION_RETENTION_MS: i64 = 30_000;

fn afk_deletion_time_ms() -> i64 {
    crate::workflow::now_ms().min(i64::MAX as u64) as i64
}

fn prune_afk_deletions_db(connection: &Connection, now_ms: i64) -> Result<(), StoreError> {
    connection.execute(
        "DELETE FROM afk_task_deletions WHERE task_id IN
         (SELECT task_id FROM afk_task_deletions WHERE deleted_at_ms < ?1
          ORDER BY deleted_at_ms LIMIT 256)",
        [now_ms.saturating_sub(AFK_DELETION_RETENTION_MS)],
    )?;
    Ok(())
}

fn afk_deletions_db_in(
    connection: &Connection,
    project_id: Uuid,
) -> Result<Vec<AfkTaskDeletion>, StoreError> {
    let now_ms = afk_deletion_time_ms();
    prune_afk_deletions_db(connection, now_ms)?;
    let mut statement = connection.prepare(
        "SELECT task_json,position,deleted_at_ms FROM afk_task_deletions
         WHERE project_id=?1 AND deleted_at_ms >= ?2 ORDER BY deleted_at_ms,rowid",
    )?;
    let rows = statement.query_map(
        params![
            project_id.to_string(),
            now_ms.saturating_sub(AFK_DELETION_RETENTION_MS)
        ],
        |row| Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?)),
    )?;
    rows.map(|row| {
        let (raw, position, deleted_at_ms) = row?;
        let task = serde_json::from_str(&raw).map_err(crate::workflow::WorkflowError::from)?;
        Ok(AfkTaskDeletion {
            task,
            position,
            deleted_at_ms,
        })
    })
    .collect()
}

/// Persist admission order rather than status-sorting each view: a prompt must
/// remain before managed work that completes later. Existing observations are
/// authored history even when their outcome is unknown, and retain their order.
fn place_native_input(
    db: &Connection,
    project_id: Uuid,
    id: Uuid,
    managed_parent: Option<Uuid>,
) -> Result<(), StoreError> {
    let mut statement = db.prepare(
        "SELECT id, status='done' OR native_source_json IS NOT NULL OR id=?3
         FROM tasks WHERE project_id=?1 AND id<>?2 ORDER BY ordering_position,rowid",
    )?;
    let mut history = Vec::new();
    let mut pending = Vec::new();
    for row in statement.query_map(
        params![
            project_id.to_string(),
            id.to_string(),
            managed_parent.map(|id| id.to_string())
        ],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<bool>>(1)?.unwrap_or(false),
            ))
        },
    )? {
        let (task, historical) = row?;
        let task = Uuid::parse_str(&task).map_err(|_| rusqlite::Error::InvalidQuery)?;
        if historical {
            history.push(task);
        } else {
            pending.push(task);
        }
    }
    write_ordering_in(
        db,
        project_id,
        history.into_iter().chain([id]).chain(pending),
    )
}

fn snapshot_db_in(connection: &Connection, project_id: Uuid) -> Result<TaskList, StoreError> {
    let ordering_version = ordering_version(connection, project_id)?;
    let mut tasks = {
        let mut statement = connection.prepare(&format!(
            "SELECT {COLUMNS} FROM tasks WHERE project_id=?1 ORDER BY ordering_position, rowid"
        ))?;
        statement
            .query_map([project_id.to_string()], task_from_row)?
            .collect::<Result<Vec<_>, _>>()?
    };
    if tasks.iter().any(|task| !task.prerequisite_ids.is_empty()) {
        let done: HashSet<_> = tasks
            .iter()
            .filter(|task| task.status == Status::Done && task.native_source.is_none())
            .map(|task| task.id)
            .collect();
        for task in &mut tasks {
            if task.status != Status::Done
                && task.execution_state != ExecutionState::Running
                && task.native_source.is_none()
            {
                task.blocked_by.extend(
                    task.prerequisite_ids
                        .iter()
                        .filter(|id| !done.contains(*id))
                        .copied(),
                );
            }
        }
    }
    for task in &mut tasks {
        task.context_spaces = task_context_space_references(connection, task.id)?;
        hydrate_managed_agent_db(connection, task)?;
        task.agent_binding = agent_binding_db(connection, task)?;
    }
    Ok(TaskList {
        tasks,
        managed_agents: list_managed_agents_db(connection, project_id)?.agents,
        ordering_version,
        afk_deletions: afk_deletions_db_in(connection, project_id)?,
        default_model: default_model_db(connection, project_id)?,
    })
}

pub fn reorder_in(
    path: &Path,
    project_id: Uuid,
    input: ReorderTasks,
) -> Result<TaskList, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut snapshot = snapshot_db_in(&transaction, project_id)?;
    if snapshot.ordering_version != input.expected_version {
        return Err(StoreError::OrderingConflict);
    }
    let requested: HashSet<_> = input.task_ids.iter().copied().collect();
    if requested.len() != input.task_ids.len()
        || requested.len() != snapshot.tasks.len()
        || snapshot
            .tasks
            .iter()
            .any(|task| !requested.contains(&task.id))
    {
        return Err(ValidationError::new(
            "task_ids must contain every task in this project exactly once",
        )
        .into());
    }
    if snapshot
        .tasks
        .iter()
        .zip(&input.task_ids)
        .any(|(task, id)| task.native_source.is_some() && task.id != *id)
    {
        return Err(StoreError::Conflict(
            "Native observations must remain at their existing positions.".into(),
        ));
    }
    if snapshot
        .tasks
        .iter()
        .map(|task| task.id)
        .ne(input.task_ids.iter().copied())
    {
        write_ordering_in(&transaction, project_id, input.task_ids.iter().copied())?;
        snapshot = snapshot_db_in(&transaction, project_id)?;
    }
    transaction.commit()?;
    Ok(snapshot)
}

pub fn duplicate_in(path: &Path, project_id: Uuid, id: Uuid) -> Result<Task, StoreError> {
    let task = prepare_duplicate_in(path, project_id, id)?;
    insert_duplicate_in(path, project_id, id, &task)?;
    get_in(path, project_id, task.id)
}

pub(crate) fn prepare_duplicate_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
) -> Result<Task, StoreError> {
    let db = connect(path)?;
    prepare_duplicate_task_db(&db, get_connection_in(&db, project_id, id)?)
}

pub(crate) fn prepare_duplicate_task_db(
    db: &Connection,
    mut task: Task,
) -> Result<Task, StoreError> {
    if task.native_source.is_some() {
        if task
            .description
            .as_deref()
            .is_none_or(|prompt| prompt.trim().is_empty())
            && task.images.is_empty()
        {
            return Err(StoreError::Conflict(
                "This native observation has no persisted user-prompt text or images to replay. Create a managed task with an explicit prompt instead; the observation title is not a substitute.".into(),
            ));
        }
        if task
            .model
            .as_deref()
            .is_none_or(|model| model.trim().is_empty())
        {
            return Err(StoreError::Conflict(
                "This native observation has no persisted model selector to replay. Create a managed task with an explicit model instead; replay never selects a default model.".into(),
            ));
        }
        task.native_source = None;
        task.agent_id = None;
        task.assigned_agent = None;
        // Replay only the saved user prompt, never the observed session's
        // execution/configuration/ownership. Do not normalize prompt or model.
        let project = crate::project_binding::project_db(db, task.project_id)?;
        task.space_id = project.workspace_binding.workspace_id;
        task.space_name = project.workspace_binding.observed_name;
        task.task_kind = TaskKind::Standard;
        task.task_config = None;
        task.context_spaces.clear();
        task.prerequisite_ids.clear();
    }
    task.id = Uuid::new_v4();
    if let Some(TaskConfig::TodoList { phases }) = &mut task.task_config {
        for phase in phases {
            phase.id = Uuid::new_v4();
            for item in &mut phase.items {
                item.id = Uuid::new_v4();
            }
        }
    }
    task.status = Status::Todo;
    task.execution_state = ExecutionState::Idle;
    task.execution_error = None;
    task.execution_output = None;
    task.agent_binding = None;
    task.subtasks.clear();
    task.subagents.clear();
    task.loop_progress = None;
    task.blocked_by.clear();
    hydrate_blockers_db(db, &mut task)?;
    hydrate_managed_agent_db(db, &mut task)?;
    Ok(task)
}

pub(crate) fn insert_duplicate_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    task: &Task,
) -> Result<(), StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let source = get_connection_in(&transaction, project_id, id)?;
    require_managed_task(task)?;
    let position: i64 = if source.native_source.is_none() && source.status == Status::Todo {
        transaction.query_row(
            "SELECT ordering_position+1 FROM tasks WHERE id=?1 AND project_id=?2",
            params![id.to_string(), project_id.to_string()],
            |row| row.get(0),
        )?
    } else {
        transaction.query_row(
            "SELECT COALESCE(
                (SELECT MAX(ordering_position)+1 FROM tasks WHERE project_id=?1 AND status='doing' AND native_source_json IS NULL),
                (SELECT MIN(ordering_position) FROM tasks WHERE project_id=?1 AND status='todo' AND native_source_json IS NULL),
                (SELECT COALESCE(MAX(ordering_position)+1,0) FROM tasks WHERE project_id=?1))",
            [project_id.to_string()],
            |row| row.get(0),
        )?
    };
    transaction.execute(
        "UPDATE tasks SET ordering_position=ordering_position+1 WHERE project_id=?1 AND ordering_position>=?2",
        params![project_id.to_string(), position],
    )?;
    insert_task(&transaction, task)?;
    transaction.execute(
        "UPDATE tasks SET ordering_position=?1 WHERE id=?2 AND project_id=?3",
        params![position, task.id.to_string(), project_id.to_string()],
    )?;
    if source.native_source.is_none() {
        transaction.execute(
            "INSERT INTO task_context_spaces(task_id,context_space_id)
             SELECT ?1,context_space_id FROM task_context_spaces WHERE task_id=?2",
            params![task.id.to_string(), id.to_string()],
        )?;
        transaction.execute(
            "INSERT INTO imported_dialog_bindings(project_id,task_id)
             SELECT ?2,?1 WHERE ?4='ask_user' OR EXISTS(SELECT 1 FROM imported_dialog_bindings WHERE project_id=?2 AND task_id=?3)",
            params![task.id.to_string(), project_id.to_string(), id.to_string(),task.task_kind.as_str()],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

pub fn get(path: &Path, id: Uuid) -> Result<Task, StoreError> {
    get_in(path, DEFAULT_PROJECT_ID, id)
}

pub fn get_in(path: &Path, project_id: Uuid, id: Uuid) -> Result<Task, StoreError> {
    let connection = connect(path)?;
    get_connection_in(&connection, project_id, id)
}

fn pending_task(project_id: Uuid, input: CreateTask) -> Task {
    Task {
        execution_attempt: None,
        execution_activity: None,
        agent_id: input.agent_id,
        assigned_agent: None,
        isolated_agent: false,
        id: Uuid::new_v4(),
        project_id,
        title: input.title,
        description: input.description,
        images: input.images,
        prerequisite_ids: input.prerequisite_ids,
        trigger_mode: input.trigger_mode,
        blocked_by: Vec::new(),
        model: input.model,
        space_id: input.space_id,
        space_name: input.space_name,
        task_kind: input.task_kind,
        task_config: input.task_config,
        subtasks: Vec::new(),
        subagents: Vec::new(),
        loop_progress: None,
        status: Status::Todo,
        execution_state: ExecutionState::Idle,
        execution_error: None,
        execution_output: None,
        context_spaces: Vec::new(),
        agent_binding: None,
        native_source: None,
    }
}

pub(crate) fn insert_task(connection: &Connection, task: &Task) -> Result<(), StoreError> {
    validate_task_images(&task.images)?;
    if task.native_source.is_some() && task.trigger_mode != TaskTriggerMode::Fifo {
        return Err(ValidationError::new("native observations require trigger_mode fifo").into());
    }
    validate_task_prerequisites_db(connection, task)?;
    let assigned = validated_managed_agent_db(connection, task)?;
    let model = task
        .model
        .as_deref()
        .or_else(|| assigned.as_ref().map(|agent| agent.model.as_str()));
    let task_config = task
        .task_config
        .as_ref()
        .map(|config| serde_json::to_string(config).expect("task config serializes"));
    connection.execute(
        "INSERT INTO tasks (id, title, description, model, space_id, space_name, task_kind, task_config_json, subtasks_json, status, execution_state, execution_error, execution_output, project_id, native_source_json, images_json, loop_progress_json, agent_id, prerequisite_ids_json, trigger_mode, subagents_json, ordering_position)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21,
                 (SELECT COALESCE(MAX(ordering_position)+1,0) FROM tasks WHERE project_id=?14))",
        params![
            task.id.to_string(), task.title, task.description, model, task.space_id,
            task.space_name, task.task_kind.as_str(), task_config, "[]", task.status.as_str(),
            task.execution_state.as_str(), task.execution_error, task.execution_output,
            task.project_id.to_string(),
            task.native_source.as_ref().map(|source| serde_json::to_string(source).expect("native source serializes")),
            serde_json::to_string(&task.images).expect("task images serialize"),
            task.loop_progress.as_ref().filter(|_| task.task_kind == TaskKind::AgenticLoop && task.native_source.is_none())
                .map(|progress| serde_json::to_string(progress).expect("loop progress serializes")),
            task.agent_id.map(|id| id.to_string()),
            serde_json::to_string(&task.prerequisite_ids).expect("prerequisites serialize"),
            task.trigger_mode.as_str(), serde_json::to_string(&task.subagents).expect("child evidence serializes")
        ],
    )?;
    bump_ordering_version(connection, task.project_id)?;
    Ok(())
}

pub(crate) fn prepare_task_in(
    path: &Path,
    project_id: Uuid,
    input: CreateTask,
) -> Result<Task, StoreError> {
    let mut task = pending_task(project_id, input.normalize()?);
    let db = connect(path)?;
    let project = crate::project_binding::project_db(&db, project_id)?;
    task.space_id = project.workspace_binding.workspace_id;
    task.space_name = project.workspace_binding.observed_name;
    resolve_managed_agent_db(&db, &mut task)?;
    if task.owns_agent() && task.model.is_none() {
        task.model = default_model_db(&db, project_id)?;
        if task.model.is_none() {
            return Err(ValidationError::new(
                "Select a model for the first agent task in this workspace.",
            )
            .into());
        }
    }
    validate_task_prerequisites_db(&db, &task)?;
    hydrate_blockers_db(&db, &mut task)?;
    Ok(task)
}

fn default_model_db(db: &Connection, project_id: Uuid) -> Result<Option<String>, StoreError> {
    Ok(db.query_row(
        "SELECT model FROM tasks WHERE project_id=?1 AND native_source_json IS NULL AND model IS NOT NULL
         AND task_kind NOT IN ('ask_user','prompt_user_to_complete_task')
         ORDER BY rowid DESC LIMIT 1",
        [project_id.to_string()], |row| row.get::<_, String>(0),
    ).optional()?.map(|model| {
        let preferred = crate::model_catalog::preferred_default(&model);
        if preferred == model { model } else { preferred.to_owned() }
    }))
}

pub(crate) fn insert_prepared_in(path: &Path, tasks: &[Task]) -> Result<(), StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for task in tasks {
        require_managed_task(task)?;
        insert_task(&tx, task)?;
    }
    tx.commit()?;
    Ok(())
}

/// References are persisted tasks, not transient turns or process names.
pub(crate) fn other_agent_references(path: &Path, task: &Task) -> Result<bool, StoreError> {
    Ok(snapshot_in(path, task.project_id)?
        .tasks
        .iter()
        .any(|other| {
            other.id != task.id
                && other.owns_agent()
                && other.space_id == task.space_id
                && other.agent_slot() == task.agent_slot()
        }))
}

fn agent_binding_db(
    db: &Connection,
    task: &Task,
) -> Result<Option<crate::types::TaskAgentBinding>, StoreError> {
    if !task.owns_agent() {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT json_extract(evidence,'$.pane'),json_extract(evidence,'$.tab'),
         json_extract(evidence,'$.name'),json_extract(evidence,'$.model')
         FROM project_managed_runtimes WHERE project_id=?1 AND slot_key=?2
         AND json_extract(evidence,'$.phase')='running'
         AND json_type(evidence,'$.pane')='text' AND length(json_extract(evidence,'$.pane'))>0
         AND json_type(evidence,'$.tab')='text' AND length(json_extract(evidence,'$.tab'))>0
         AND json_extract(evidence,'$.workspace')=?3",
            params![
                task.project_id.to_string(),
                task.agent_slot(),
                task.space_id
            ],
            |row| {
                Ok(crate::types::TaskAgentBinding {
                    agent_id: row.get(0)?,
                    tab_id: row.get(1)?,
                    name: row.get(2)?,
                    model: row.get(3)?,
                })
            },
        )
        .optional()?)
}

fn require_task_content(task: &Task, input: &UpdateTask) -> Result<(), StoreError> {
    if let Patch::Value(Some(expected)) = &input.expected_content_sha256
        && crate::types::task_content_sha256(
            task.description.as_deref(),
            &crate::types::task_images_sha256(&task.images),
        ) != *expected
    {
        return Err(StoreError::TaskContentConflict);
    }
    Ok(())
}

pub(crate) fn preview_update_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    input: UpdateTask,
) -> Result<Task, StoreError> {
    let input = input.normalize()?;
    let mut task = get_in(path, project_id, id)?;
    require_managed_task(&task)?;
    require_task_content(&task, &input)?;
    if task.execution_state == ExecutionState::Running {
        return Err(StoreError::RunningConflict);
    }
    task.title = input.title;
    task.description = input.description;
    if let Patch::Value(Some(images)) = input.images {
        task.images = images;
    }
    if let Patch::Value(Some(ids)) = input.prerequisite_ids {
        task.prerequisite_ids = ids;
    }
    if let Patch::Value(Some(mode)) = input.trigger_mode {
        if mode != task.trigger_mode && task.status == Status::Doing {
            return Err(StoreError::RunningConflict);
        }
        task.trigger_mode = mode;
    }
    task.model = patched(input.model, task.model);
    task.agent_id = patched(input.agent_id, task.agent_id);
    if matches!(&input.task_kind, Patch::Value(Some(kind)) if *kind != task.task_kind) {
        task.loop_progress = None;
    }
    task.task_kind = match input.task_kind {
        Patch::Missing => task.task_kind,
        Patch::Value(Some(kind)) => kind,
        Patch::Value(None) => unreachable!("normalized task kind"),
    };
    task.task_config = patched(input.task_config, task.task_config);
    validate_task_configuration(task.task_kind, task.task_config.as_ref())?;
    resolve_managed_agent_in(path, &mut task)?;
    if task.owns_agent() && task.model.is_none() {
        return Err(ValidationError::new(
            "Agent tasks require a model; omit model to preserve the current selection.",
        )
        .into());
    }
    let db = connect(path)?;
    validate_task_prerequisites_db(&db, &task)?;
    hydrate_blockers_db(&db, &mut task)?;
    Ok(task)
}

pub fn create(path: &Path, input: CreateTask) -> Result<Task, StoreError> {
    create_in(path, DEFAULT_PROJECT_ID, input)
}

pub fn create_in(path: &Path, project_id: Uuid, input: CreateTask) -> Result<Task, StoreError> {
    require_project(path, project_id)?;
    let mut task = pending_task(project_id, input.normalize()?);
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let project = crate::project_binding::project_db(&transaction, project_id)?;
    task.space_id = project.workspace_binding.workspace_id;
    task.space_name = project.workspace_binding.observed_name;
    resolve_managed_agent_db(&transaction, &mut task)?;
    insert_task(&transaction, &task)?;
    hydrate_blockers_db(&transaction, &mut task)?;
    transaction.commit()?;
    Ok(task)
}

pub fn create_many(path: &Path, inputs: Vec<CreateTask>) -> Result<Vec<Task>, StoreError> {
    create_many_in(path, DEFAULT_PROJECT_ID, inputs)
}

pub fn create_many_in(
    path: &Path,
    project_id: Uuid,
    inputs: Vec<CreateTask>,
) -> Result<Vec<Task>, StoreError> {
    Ok(create_many_snapshot_in(path, project_id, inputs)?.tasks)
}

pub fn create_many_snapshot_in(
    path: &Path,
    project_id: Uuid,
    inputs: Vec<CreateTask>,
) -> Result<TaskList, StoreError> {
    require_project(path, project_id)?;
    let mut tasks = inputs
        .into_iter()
        .map(CreateTask::normalize)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|input| pending_task(project_id, input))
        .collect::<Vec<_>>();
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let project = crate::project_binding::project_db(&transaction, project_id)?;
    for task in &mut tasks {
        task.space_id = project.workspace_binding.workspace_id.clone();
        task.space_name = project.workspace_binding.observed_name.clone();
        resolve_managed_agent_db(&transaction, task)?;
    }
    for task in &tasks {
        insert_task(&transaction, task)?;
    }
    for task in &mut tasks {
        hydrate_blockers_db(&transaction, task)?;
    }
    let ordering_version = ordering_version(&transaction, project_id)?;
    let afk_deletions = afk_deletions_db_in(&transaction, project_id)?;
    let default_model = default_model_db(&transaction, project_id)?;
    let managed_agents = list_managed_agents_db(&transaction, project_id)?.agents;
    transaction.commit()?;
    Ok(TaskList {
        tasks,
        managed_agents,
        ordering_version,
        afk_deletions,
        default_model,
    })
}

pub fn update(path: &Path, id: Uuid, input: UpdateTask) -> Result<Task, StoreError> {
    update_in(path, DEFAULT_PROJECT_ID, id, input)
}

pub fn update_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    input: UpdateTask,
) -> Result<Task, StoreError> {
    let input = input.normalize()?;
    let acknowledges_binding = !input.task_config.is_missing();
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut current = get_connection_in(&transaction, project_id, id)?;
    require_managed_task(&current)?;
    require_task_content(&current, &input)?;
    let acknowledges_owner = !input.agent_id.is_missing()
        || matches!(&input.model, Patch::Value(model) if model != &current.model);
    if current.execution_state == ExecutionState::Running {
        return Err(StoreError::RunningConflict);
    }
    current.model = patched(input.model, current.model);
    current.agent_id = patched(input.agent_id, current.agent_id);
    if let Patch::Value(Some(images)) = input.images {
        current.images = images;
    }
    if let Patch::Value(Some(ids)) = input.prerequisite_ids {
        current.prerequisite_ids = ids;
    }
    if let Patch::Value(Some(mode)) = input.trigger_mode {
        if mode != current.trigger_mode {
            if current.status == Status::Doing {
                return Err(StoreError::RunningConflict);
            }
            transaction.execute(
                "DELETE FROM connection_task_admissions WHERE task_id=?1",
                [id.to_string()],
            )?;
            current.trigger_mode = mode;
        }
    }
    validate_task_prerequisites_db(&transaction, &current)?;
    let project = crate::project_binding::project_db(&transaction, project_id)?;
    let space_id = project.workspace_binding.workspace_id;
    let space_name = project.workspace_binding.observed_name;
    current.task_kind = match input.task_kind {
        Patch::Missing => current.task_kind,
        Patch::Value(Some(value)) => value,
        Patch::Value(None) => unreachable!("normalized task kind cannot be null"),
    };
    current.task_config = patched(input.task_config, current.task_config);
    validate_task_configuration(current.task_kind, current.task_config.as_ref())?;
    resolve_managed_agent_db(&transaction, &mut current)?;
    let task_config_json = current
        .task_config
        .as_ref()
        .map(|config| serde_json::to_string(config).expect("task config serializes"));
    transaction.execute(
        "UPDATE tasks SET title=?2, description=?3, model=?4, space_id=?5, space_name=?6, task_kind=?7, task_config_json=?8, images_json=?10, agent_id=?11, prerequisite_ids_json=?12, trigger_mode=?13,
             loop_progress_json=CASE WHEN ?7='agentic_loop' AND task_kind='agentic_loop' THEN loop_progress_json ELSE NULL END WHERE id=?1 AND project_id=?9",
        params![
            id.to_string(), input.title, input.description, current.model, space_id, space_name,
            current.task_kind.as_str(), task_config_json, project_id.to_string(),
            serde_json::to_string(&current.images).expect("task images serialize"),
            current.agent_id.map(|id| id.to_string()),
            serde_json::to_string(&current.prerequisite_ids).expect("prerequisites serialize"),
            current.trigger_mode.as_str()
        ],
    )?;
    if acknowledges_owner {
        transaction.execute(
            "DELETE FROM native_runtime_task_deletions WHERE task_id=?1",
            [id.to_string()],
        )?;
    }
    if acknowledges_binding {
        transaction.execute(
            "DELETE FROM imported_dialog_bindings WHERE project_id=?1 AND task_id=?2",
            params![project_id.to_string(), id.to_string()],
        )?;
    }
    let task = get_connection_in(&transaction, project_id, id)?;
    transaction.commit()?;
    Ok(task)
}

pub fn set_status(path: &Path, id: Uuid, status: Status) -> Result<Task, StoreError> {
    set_status_in(path, DEFAULT_PROJECT_ID, id, status)
}

pub fn set_status_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    status: Status,
) -> Result<Task, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = get_connection_in(&transaction, project_id, id)?;
    require_managed_task(&current)?;
    if status == Status::Doing {
        require_fifo_manual(&current)?;
        crate::maintenance::require_available_db(&transaction)?;
        require_managed_agent_permitted(&current)?;
        if current.status != Status::Doing || current.execution_state != ExecutionState::Running {
            require_prerequisites_db(&transaction, &current)?;
            if preflight_start_task_db(&transaction, project_id, id)?
                .is_some_and(|previous| previous.id != id)
            {
                return Err(StoreError::DoingConflict);
            }
        }
    }
    if matches!(status, Status::Todo | Status::Doing) {
        transaction.execute(
            "DELETE FROM native_runtime_task_deletions WHERE task_id=?1",
            [id.to_string()],
        )?;
        transaction.execute(
            "DELETE FROM connection_queue_skips WHERE task_id=?1",
            [id.to_string()],
        )?;
    }
    if status == Status::Done {
        transaction.execute(
            "DELETE FROM connection_task_admissions WHERE task_id=?1",
            [id.to_string()],
        )?;
    }
    if current.status == status {
        transaction.commit()?;
        return Ok(current);
    }
    transaction.execute(
        "DELETE FROM presence_deferred_tasks WHERE task_id=?1",
        [id.to_string()],
    )?;
    transaction.execute(
        "UPDATE tasks SET status=?2,
           execution_state=CASE WHEN ?2 IN ('todo', 'doing') THEN 'idle' ELSE execution_state END,
           execution_error=CASE WHEN ?2 IN ('todo', 'doing') THEN NULL ELSE execution_error END,
           execution_output=CASE WHEN ?2 IN ('todo', 'doing') THEN NULL ELSE execution_output END
         WHERE id=?1 AND project_id=?3",
        params![id.to_string(), status.as_str(), project_id.to_string()],
    )?;
    let task = get_connection_in(&transaction, project_id, id)?;
    transaction.commit()?;
    Ok(task)
}

fn doing_task_db_in(connection: &Connection, project_id: Uuid) -> Result<Option<Task>, StoreError> {
    let id = connection.query_row(
        "SELECT id FROM tasks WHERE status='doing' AND native_source_json IS NULL AND project_id=?1 ORDER BY ordering_position,id",
        [project_id.to_string()], |row| row.get::<_, String>(0),
    ).optional()?;
    id.map(|id| {
        let id = Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery)?;
        get_connection_in(connection, project_id, id)
    })
    .transpose()
}

fn running_tasks_db(db: &Connection, project_id: Uuid) -> Result<Vec<Task>, StoreError> {
    let mut statement = db.prepare(
        "SELECT id FROM tasks WHERE project_id=?1 AND native_source_json IS NULL
         AND execution_state='running' ORDER BY ordering_position,id",
    )?;
    statement
        .query_map([project_id.to_string()], |row| row.get::<_, String>(0))?
        .map(|id| {
            let id = Uuid::parse_str(&id?).map_err(|_| rusqlite::Error::InvalidQuery)?;
            get_connection_in(db, project_id, id)
        })
        .collect()
}

/// Logical roster identity remains serial even if context creates separate slots.
/// Physical identity also fences accidentally aliased slots across roster/model names.
pub(crate) fn tasks_share_owner(left: &Task, right: &Task) -> bool {
    if !left.owns_agent() || !right.owns_agent() {
        return false;
    }
    if left.agent_id.is_some() && left.agent_id == right.agent_id {
        return true;
    }
    if left.agent_id.is_none()
        && right.agent_id.is_none()
        && left.model == right.model
        && ((!left.isolated_agent
            && !right.isolated_agent
            && left.context_spaces.is_empty()
            && right.context_spaces.is_empty())
            || left.id == right.id)
    {
        return true;
    }
    left.space_id == right.space_id
        && left
            .agent_binding
            .as_ref()
            .zip(right.agent_binding.as_ref())
            .is_some_and(|(left, right)| left.agent_id == right.agent_id)
}

fn admissions_conflict(left: &Task, right: &Task) -> bool {
    crate::presence::human_dependent(left)
        || crate::presence::human_dependent(right)
        || tasks_share_owner(left, right)
}

fn preflight_start_task_db(
    db: &Connection,
    project_id: Uuid,
    id: Uuid,
) -> Result<Option<Task>, StoreError> {
    crate::maintenance::require_available_db(db)?;
    let project = crate::project_binding::require_ready_db(db, project_id)?;
    let mut selected = get_connection_in(db, project_id, id)?;
    require_managed_task(&selected)?;
    require_fifo_manual(&selected)?;
    require_managed_agent_permitted(&selected)?;
    require_prerequisites_db(db, &selected)?;
    require_dialog_rebound_db_in(db, project_id, id)?;
    selected.space_id = project.workspace_binding.workspace_id;
    selected.agent_binding = agent_binding_db(db, &selected)?;
    if exclusive_work_db(db, project_id)? || crate::routing::has_pending_db_in(db, project_id)? {
        return Err(StoreError::Conflict(
            "Exclusive project work or an unresolved connection owns the execution queue.".into(),
        ));
    }
    if crate::presence::get_db(db)?.mode == crate::types::UserMode::Afk {
        if !crate::routing::eligible_while_afk_db(db, project_id, id)?
            || (crate::presence::human_dependent(&selected)
                && !crate::presence::ordinary_human(&selected))
        {
            return Err(StoreError::Conflict(
                "AFK defers human-dependent work; return to Active to start this task.".into(),
            ));
        }
        if crate::presence::ordinary_human(&selected) {
            require_not_prerequisite_db(db, project_id, id)?;
        }
    }
    let parallelism = project.max_parallel_tasks;
    let running = running_tasks_db(db, project_id)?;
    if parallelism > 1 && !crate::routing::eligible_before_barrier_db(db, project_id, id)? {
        return Err(StoreError::Conflict(
            "An earlier unfinished connection source gates this task.".into(),
        ));
    }
    let mut statement = db.prepare(
        "SELECT id FROM tasks WHERE project_id=?1 AND native_source_json IS NULL
         AND status='doing' ORDER BY ordering_position,id",
    )?;
    let mut predecessor = None;
    for row in statement.query_map([project_id.to_string()], |row| row.get::<_, String>(0))? {
        let other_id = Uuid::parse_str(&row?).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let other = get_connection_in(db, project_id, other_id)?;
        if parallelism == 1 || other.id == id || tasks_share_owner(&selected, &other) {
            if predecessor.is_some() {
                return Err(StoreError::DoingConflict);
            }
            predecessor = Some(other);
        }
    }
    let retained = running.iter().filter(|task| {
        predecessor
            .as_ref()
            .is_none_or(|previous| task.id != previous.id)
    });
    if retained.clone().count() >= usize::from(parallelism)
        || retained
            .clone()
            .any(|task| admissions_conflict(&selected, task))
    {
        return Err(StoreError::DoingConflict);
    }
    Ok(predecessor)
}

/// Side-effect-free admission and sole-predecessor selection before external cleanup.
/// The mutation transaction repeats every guard and checks the captured attempt fence.
pub(crate) fn preflight_start_task_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
) -> Result<Option<Task>, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction()?;
    preflight_start_task_db(&transaction, project_id, id)
}

/// The serialized worker must validate ownership and finish cleanup before this claim.
/// A running predecessor requires the authority captured when it was admitted.
pub(crate) fn start_task_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    expected_doing: Option<Uuid>,
    expected_attempt: Option<Uuid>,
    interrupted_subtasks: Option<&[String]>,
) -> Result<TaskStatusResult, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let doing = preflight_start_task_db(&transaction, project_id, id)?;
    let selected = get_connection_in(&transaction, project_id, id)?;
    if doing.as_ref().map(|task| task.id) != expected_doing {
        return Err(StoreError::DoingConflict);
    }
    // The immediate transaction keeps this predecessor fence valid through replacement.
    if let Some(previous) = &doing
        && (previous.execution_state == ExecutionState::Running || expected_attempt.is_some())
        && !transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks
             WHERE id=?1 AND project_id=?2 AND native_source_json IS NULL
               AND status='doing' AND execution_state='running'
               AND EXISTS(SELECT 1 FROM connection_task_attempts WHERE task_id=tasks.id AND attempt_id=?3))",
            params![previous.id.to_string(), project_id.to_string(), expected_attempt.map(|attempt| attempt.to_string())],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err(StoreError::RunningConflict);
    }
    let interrupted = doing.map(|task| task.id).filter(|previous| *previous != id);
    if let Some(previous) = interrupted {
        transaction.execute(
            "UPDATE tasks SET status='todo', execution_state='idle', execution_error=NULL, execution_output=NULL,
                 subtasks_json=COALESCE(?3, subtasks_json)
             WHERE id=?1 AND project_id=?2",
            params![
                previous.to_string(),
                project_id.to_string(),
                interrupted_subtasks.map(|subtasks| serde_json::json!(subtasks).to_string())
            ],
        )?;
    }
    transaction.execute(
        "DELETE FROM native_runtime_task_deletions WHERE task_id=?1",
        [id.to_string()],
    )?;
    transaction.execute(
        "DELETE FROM connection_queue_skips WHERE task_id=?1 OR task_id=?2",
        params![
            id.to_string(),
            interrupted.map(|previous| previous.to_string())
        ],
    )?;
    // Keep the interrupted task next even when its old position followed other Todo tasks.
    // Done tasks also retain their relative order; restart uses this same persisted order.
    let order = {
        let mut statement = transaction.prepare(
            "SELECT id FROM tasks WHERE project_id=?1
             ORDER BY CASE WHEN id=?2 THEN 0 WHEN id=?3 THEN 1 ELSE 2 END, ordering_position",
        )?;
        statement
            .query_map(
                params![
                    project_id.to_string(),
                    id.to_string(),
                    interrupted.map(|previous| previous.to_string())
                ],
                |row| {
                    let id: String = row.get(0)?;
                    Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery)
                },
            )?
            .collect::<Result<Vec<_>, _>>()?
    };
    write_ordering_in(&transaction, project_id, order)?;
    if crate::presence::get_db(&transaction)?.mode == crate::types::UserMode::Afk
        && crate::presence::ordinary_human(&selected)
    {
        if !crate::routing::eligible_while_afk_db(&transaction, project_id, id)? {
            return Err(StoreError::Conflict(
                "An unresolved human connection still gates this task.".into(),
            ));
        }
        let deleted = delete_afk_task_db_in(&transaction, selected)?;
        transaction.commit()?;
        return Ok(TaskStatusResult::Deleted { deleted });
    }
    transaction.execute(
        "UPDATE tasks SET status='doing', execution_state='idle', execution_error=NULL, execution_output=NULL
         WHERE id=?1 AND project_id=?2",
        params![id.to_string(), project_id.to_string()],
    )?;
    let task = claim_task_db_in(&transaction, project_id, id)?;
    transaction.commit()?;
    Ok(TaskStatusResult::Task(task))
}

fn claim_task_db_in(
    connection: &Connection,
    project_id: Uuid,
    id: Uuid,
) -> Result<Task, StoreError> {
    crate::maintenance::require_available_db(connection)?;
    let project = crate::project_binding::require_ready_db(connection, project_id)?;
    let selected = get_connection_in(connection, project_id, id)?;
    require_managed_task(&selected)?;
    if !queue_admission_permitted_db(connection, &selected)? {
        return Err(StoreError::Conflict(
            "connection_only requires an unconsumed selected Connection traversal.".into(),
        ));
    }
    require_managed_agent_permitted(&selected)?;
    require_prerequisites_db(connection, &selected)?;
    let running = running_tasks_db(connection, project_id)?;
    if running.len() >= usize::from(project.max_parallel_tasks)
        || running
            .iter()
            .any(|task| admissions_conflict(&selected, task))
        || exclusive_work_db(connection, project_id)?
        || crate::routing::has_pending_db_in(connection, project_id)?
    {
        return Err(StoreError::DoingConflict);
    }
    connection.execute(
        "UPDATE tasks SET space_id=?3,space_name=?4 WHERE id=?1 AND project_id=?2",
        params![
            id.to_string(),
            project_id.to_string(),
            project.workspace_binding.workspace_id,
            project.workspace_binding.observed_name
        ],
    )?;
    require_dialog_rebound_db_in(connection, project_id, id)?;
    let task = get_connection_in(connection, project_id, id)?;
    if crate::presence::get_db(connection)?.mode == crate::types::UserMode::Afk
        && (crate::presence::human_dependent(&task)
            || !crate::routing::eligible_while_afk_db(connection, project_id, id)?)
    {
        return Err(StoreError::Conflict(
            "AFK defers human-dependent work; return to Active to start this task.".into(),
        ));
    }
    if connection.execute(
        "UPDATE tasks SET execution_state='running', execution_error=NULL, execution_output=NULL, loop_progress_json=NULL, subagents_json='[]'
         WHERE id=?1 AND project_id=?2 AND status='doing' AND execution_state IN ('idle', 'failed')",
        params![id.to_string(), project_id.to_string()],
    )? == 0
    {
        return Err(StoreError::RunningConflict);
    }
    // A selected traversal authorizes exactly one attempt, even if it fails or is interrupted.
    connection.execute(
        "DELETE FROM connection_task_admissions WHERE task_id=?1",
        [id.to_string()],
    )?;
    let attempt = Uuid::new_v4();
    connection.execute(
        "INSERT INTO connection_task_attempts(task_id,attempt_id) VALUES (?1,?2)
         ON CONFLICT(task_id) DO UPDATE SET attempt_id=excluded.attempt_id",
        params![id.to_string(), attempt.to_string()],
    )?;
    connection.execute(
        "DELETE FROM presence_deferred_tasks WHERE task_id=?1",
        [id.to_string()],
    )?;
    let mut task = get_connection_in(connection, project_id, id)?;
    // Only this admitted return value carries authority; ordinary reads never recover it.
    task.execution_attempt = Some(attempt);
    crate::questions::claim_human_db(connection, &task)?;
    Ok(task)
}

pub fn delete(path: &Path, id: Uuid) -> Result<(), StoreError> {
    delete_in(path, DEFAULT_PROJECT_ID, id)
}

pub fn delete_in(path: &Path, project_id: Uuid, id: Uuid) -> Result<(), StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    delete_task_db_in(&transaction, project_id, id)?;
    transaction.commit()?;
    Ok(())
}

/// Run before removing either one verified Done task or all Done tasks in the
/// project's write transaction. A survivor's other prerequisites stay in authored order.
fn detach_done_prerequisites_db(
    db: &Connection,
    project_id: Uuid,
    single: Option<Uuid>,
) -> Result<(), StoreError> {
    db.execute(
        "WITH removed(id) AS MATERIALIZED (
             SELECT ?2 WHERE ?2 IS NOT NULL
             UNION ALL
             SELECT id FROM tasks WHERE ?2 IS NULL AND project_id=?1 AND status='done'
         )
         UPDATE tasks AS t SET prerequisite_ids_json=(
             SELECT json_group_array(p.value ORDER BY p.key)
             FROM json_each(t.prerequisite_ids_json) p WHERE p.value NOT IN removed
         ) WHERE t.project_id=?1 AND t.prerequisite_ids_json<>'[]' AND t.id NOT IN removed
           AND EXISTS (SELECT 1 FROM json_each(t.prerequisite_ids_json) p WHERE p.value IN removed)",
        params![project_id.to_string(), single.map(|id| id.to_string())],
    )?;
    Ok(())
}

fn delete_task_db_in(
    connection: &Connection,
    project_id: Uuid,
    id: Uuid,
) -> Result<(), StoreError> {
    let task = get_connection_in(connection, project_id, id)?;
    if task.status == Status::Done {
        detach_done_prerequisites_db(connection, project_id, Some(id))?;
    } else {
        require_not_prerequisite_db(connection, project_id, id)?;
    }
    if task.native_source.is_none() {
        crate::routing::delete_task_connections_db_in(connection, project_id, id)?;
    }
    remove_task_row_db(connection, project_id, id, task.native_source.as_ref(), false)?;
    bump_ordering_version(connection, project_id)
}

fn remove_task_row_db(
    connection: &Connection, project_id: Uuid, id: Uuid,
    source: Option<&crate::types::NativeTaskSource>, only_done: bool,
) -> Result<(), StoreError> {
    let task_id = id.to_string();
    let project = project_id.to_string();
    if let Some(source) = source {
        // Keep the exact source identity ignored after deletion. Commit the
        // suppression and row removal together so polling cannot resurrect it.
        connection.execute(
            "INSERT INTO native_task_prompts(project_id,endpoint,workspace_durable_id,session_id,prompt_id,task_id)
             VALUES(?1,?2,?3,?4,?5,NULL)
             ON CONFLICT(project_id,endpoint,workspace_durable_id,session_id,prompt_id)
             DO UPDATE SET task_id=NULL",
            params![project, source.endpoint, source.workspace_durable_id.to_string(),
                source.session_id, source.prompt_id],
        )?;
    } else if only_done {
        connection.execute(
            "UPDATE project_session_provenance SET active=0 WHERE project_id=?1 AND task_id=?2",
            params![project, task_id],
        )?;
    }
    for statement in [
        "DELETE FROM native_runtime_task_deletions WHERE task_id=?1",
        "DELETE FROM presence_deferred_tasks WHERE task_id=?1",
        "DELETE FROM connection_queue_skips WHERE task_id=?1",
        "DELETE FROM connection_task_attempts WHERE task_id=?1",
        "DELETE FROM connection_task_admissions WHERE task_id=?1",
        "DELETE FROM task_context_spaces WHERE task_id=?1",
        "DELETE FROM imported_dialog_bindings WHERE task_id=?1",
    ] {
        connection.prepare_cached(statement)?.execute([&task_id])?;
    }
    if connection.prepare_cached(
        "DELETE FROM tasks WHERE id=?1 AND project_id=?2 AND (NOT ?3 OR status='done')",
    )?.execute(params![task_id, project, only_done])? != 1
    {
        return Err(StoreError::NotFound);
    }
    Ok(())
}

pub(crate) enum CompletedCleanup {
    Deleted(Vec<Uuid>),
    /// No task, ledger or Connection mutations have been committed.
    NeedsRelease(Vec<(String, Uuid)>),
}

fn stored_uuid(value: &str) -> rusqlite::Result<Uuid> {
    value.parse().map_err(|_| rusqlite::Error::InvalidQuery)
}

fn row_text<'a>(row: &'a rusqlite::Row<'_>, column: usize) -> rusqlite::Result<&'a str> {
    row.get_ref(column)?.as_str().map_err(|_| rusqlite::Error::InvalidQuery)
}

/// Close only exact persisted slots losing their last task reference. A named
/// roster base, an active receipt for another owner, or any surviving task
/// sharing the slot protects it even if that task has not provisioned it yet.
fn completed_runtime_releases(db: &Connection, project_id: Uuid) -> Result<Vec<(String, Uuid)>, StoreError> {
    struct Slot {
        runtime: Option<String>,
        workspace: Option<String>,
        workspace_mismatch: bool,
        done: bool,
        retained: bool,
    }
    let project = project_id.to_string();
    // A retained peer isn't authority to forget a quarantined receipt: the
    // only witness to a legacy root may be the Done task.
    if let Some(task) = db.query_row(
        "SELECT p.task_id FROM project_session_provenance p JOIN tasks t ON t.id=p.task_id AND t.project_id=p.project_id
         LEFT JOIN project_managed_runtimes r ON r.project_id=p.project_id AND r.slot_key=p.slot_key
         WHERE p.project_id=?1 AND p.active=1 AND p.slot_key NOT LIKE 'dialog:%'
         AND t.native_source_json IS NULL AND t.status='done' AND (
             r.runtime_id IS NULL OR json_extract(r.evidence,'$.identity.project') IS NOT p.project_id
             OR json_extract(r.evidence,'$.identity.slot') IS NOT p.slot_key
             OR json_extract(r.evidence,'$.identity.id') IS NOT r.runtime_id
             OR json_extract(r.evidence,'$.identity.endpoint') IS NOT p.endpoint
             OR json_extract(r.evidence,'$.identity.incarnation') IS NOT p.incarnation
             OR json_extract(r.evidence,'$.workspace') IS NOT p.workspace_id) LIMIT 1",
        [&project], |row| row.get::<_, String>(0),
    ).optional()? {
        return Err(StoreError::Conflict(format!("Done task {task} has unconfirmed runtime ownership; reconcile its runtime before cleanup.")));
    }
    let mut slots: HashMap<String, Slot> = db.prepare(
        "WITH slots(slot_key) AS (
            SELECT slot_key FROM project_managed_runtimes WHERE project_id=?1
            UNION SELECT slot_key FROM project_session_provenance WHERE project_id=?1 AND active=1 AND slot_key NOT LIKE 'dialog:%'
         ) SELECT s.slot_key,r.runtime_id,json_extract(r.evidence,'$.workspace') FROM slots s
         LEFT JOIN project_managed_runtimes r ON r.project_id=?1 AND r.slot_key=s.slot_key
         WHERE NOT EXISTS (SELECT 1 FROM managed_agents WHERE project_id=?1 AND deleted=0 AND s.slot_key='agent:'||id)",
    )?.query_map([&project], |row| Ok((row.get(0)?, Slot {
        runtime: row.get(1)?, workspace: row.get(2)?, workspace_mismatch: false, done: false, retained: false,
    })))?
        .collect::<Result<_, _>>()?;
    if slots.is_empty() {
        return Ok(Vec::new());
    }
    let mut references = db.prepare(
        "SELECT id,agent_id,model,status='done',EXISTS(SELECT 1 FROM task_context_spaces WHERE task_id=t.id),space_id
         FROM tasks t WHERE project_id=?1 AND native_source_json IS NULL AND task_kind NOT IN ('ask_user','prompt_user_to_complete_task')",
    )?;
    let mut rows = references.query([&project])?;
    while let Some(row) = rows.next()? {
        let id = stored_uuid(row_text(row, 0)?)?;
        let owner = row.get_ref(1)?.as_str_or_null().map_err(|_| rusqlite::Error::InvalidQuery)?
            .map(stored_uuid).transpose()?;
        let model = row.get_ref(2)?.as_str_or_null().map_err(|_| rusqlite::Error::InvalidQuery)?;
        let key = Task::slot_key(owner, model, row.get::<_, bool>(4)?.then_some(id));
        if let Some(slot) = slots.get_mut(&key) {
            let done = row.get::<_, bool>(3)?;
            let workspace = row.get_ref(5)?.as_str_or_null().map_err(|_| rusqlite::Error::InvalidQuery)?;
            slot.workspace_mismatch |= done && workspace != slot.workspace.as_deref();
            slot.done |= done;
            slot.retained |= !done;
        }
    }
    let mut provenance = db.prepare(
        "SELECT p.slot_key,t.status IS 'done' FROM project_session_provenance p
         LEFT JOIN tasks t ON t.id=p.task_id AND t.project_id=p.project_id
         WHERE p.project_id=?1 AND p.active=1",
    )?;
    let mut rows = provenance.query([&project])?;
    while let Some(row) = rows.next()? {
        if let Some(slot) = slots.get_mut(row_text(row, 0)?) {
            let done = row.get::<_, bool>(1)?;
            slot.done |= done;
            slot.retained |= !done;
        }
    }
    slots.into_iter().filter(|(_, slot)| slot.done && !slot.retained)
        .map(|(key, slot)| {
            if slot.workspace_mismatch {
                return Err(StoreError::Conflict(format!("Done cleanup blocked: workspace ownership of slot {key} is uncertain.")));
            }
            let id = slot.runtime.as_deref().and_then(|id| id.parse().ok()).ok_or_else(|| {
                StoreError::Conflict(format!("Done cleanup blocked: reconcile the missing runtime ownership evidence for slot {key}."))
            })?;
            let native_work: Option<String> = db.prepare_cached(
                "SELECT t.id FROM tasks t JOIN project_managed_runtimes r ON t.project_id=r.project_id
                 WHERE r.project_id=?1 AND r.slot_key=?2 AND t.status<>'done' AND t.native_source_json IS NOT NULL
                 AND (t.execution_state='running' OR json_extract(t.native_source_json,'$.activity') IN ('working','blocked'))
                 AND json_extract(t.native_source_json,'$.endpoint')=json_extract(r.evidence,'$.identity.endpoint')
                 AND json_extract(t.native_source_json,'$.workspace_durable_id')=json_extract(r.evidence,'$.identity.workspace_durable_id')
                 AND json_extract(t.native_source_json,'$.agent_id')=json_extract(r.evidence,'$.pane')
                 AND json_extract(t.native_source_json,'$.tab_id')=json_extract(r.evidence,'$.tab') LIMIT 1",
            )?.query_row(params![project, key], |row| row.get(0)).optional()?;
            if let Some(task) = native_work {
                return Err(StoreError::Conflict(format!("Native task {task} is still using this runtime; finish it before Done cleanup.")));
            }
            Ok((key, id))
        }).collect()
}

/// The queue serializes managed mutations, but native observations write
/// independently. Always select Done and suppress native prompts in the same
/// IMMEDIATE transaction as deletion, including after external runtime release.
pub(crate) fn cleanup_completed_in(
    path: &Path, project_id: Uuid, mut active_tasks: impl Iterator<Item = Uuid>,
    active_routing: Option<(Uuid, bool)>,
) -> Result<CompletedCleanup, StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let project = project_id.to_string();
    let rows = tx.prepare(
        "SELECT id,native_source_json,execution_state='running' FROM tasks
         WHERE project_id=?1 AND status='done' ORDER BY ordering_position,rowid",
    )?.query_map([&project], |row| Ok((stored_uuid(row_text(row, 0)?)?, row.get::<_, Option<String>>(1)?, row.get::<_, bool>(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    if rows.is_empty() {
        return Ok(CompletedCleanup::Deleted(Vec::new()));
    }
    let removed: HashSet<_> = rows.iter().map(|row| row.0).collect();
    if active_tasks.any(|id| removed.contains(&id)) || rows.iter().any(|(_, source, running)| source.is_none() && *running) {
        return Err(StoreError::RunningConflict);
    }
    if rows.iter().any(|(_, source, _)| source.is_none()) {
        if let Some((question, task)) = tx.query_row(
            "SELECT q.id,t.id FROM shared_questions q JOIN tasks t ON t.id=q.task_id
             WHERE t.project_id=?1 AND t.status='done' AND q.status='pending' LIMIT 1",
            [&project], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        ).optional()? {
            return Err(StoreError::Conflict(format!("Done cleanup blocked: resolve outstanding question {question} for task {task} first.")));
        }
        crate::routing::cleanup_completed_connections_db(&tx, project_id, &removed, active_routing)?;
        let releases = completed_runtime_releases(&tx, project_id)?;
        if !releases.is_empty() {
            // Roll back any staged Connection revisions before leaving SQLite.
            return Ok(CompletedCleanup::NeedsRelease(releases));
        }
    }
    detach_done_prerequisites_db(&tx, project_id, None)?;
    let mut deleted = Vec::with_capacity(rows.len());
    for (id, raw, _) in rows {
        let source = raw.as_deref().map(serde_json::from_str).transpose().map_err(crate::workflow::WorkflowError::from)?;
        remove_task_row_db(&tx, project_id, id, source.as_ref(), true)?;
        deleted.push(id);
    }
    bump_ordering_version(&tx, project_id)?;
    tx.commit()?;
    Ok(CompletedCleanup::Deleted(deleted))
}

fn delete_afk_task_db_in(
    connection: &Connection,
    mut task: Task,
) -> Result<AfkTaskDeletion, StoreError> {
    require_managed_task(&task)?;
    require_not_prerequisite_db(connection, task.project_id, task.id)?;
    let position = connection.query_row(
        "SELECT COUNT(*) FROM tasks WHERE project_id=?1 AND native_source_json IS NULL AND ordering_position <
         (SELECT ordering_position FROM tasks WHERE id=?2 AND project_id=?1)",
        params![task.project_id.to_string(), task.id.to_string()],
        |row| row.get(0),
    )?;
    // Cancelling is not answering: reservations must never become accepted answers.
    crate::routing::afk_delete_task_connections_db_in(connection, task.project_id, &task)?;
    crate::questions::cancel_task_db(connection, task.id, "Task deleted due to User being AFK!")?;
    delete_task_db_in(connection, task.project_id, task.id)?;
    task.title = "Task deleted due to User being AFK!".into();
    task.description = None;
    task.subtasks.clear();
    task.subagents.clear();
    task.execution_output = None;
    task.execution_error = None;
    let deleted_at_ms = afk_deletion_time_ms();
    prune_afk_deletions_db(connection, deleted_at_ms)?;
    connection.execute(
        "INSERT INTO afk_task_deletions(task_id,project_id,task_json,position,deleted_at_ms)
         VALUES(?1,?2,?3,?4,?5)",
        params![
            task.id.to_string(),
            task.project_id.to_string(),
            serde_json::to_string(&task).map_err(crate::workflow::WorkflowError::from)?,
            position,
            deleted_at_ms
        ],
    )?;
    Ok(AfkTaskDeletion {
        task,
        position,
        deleted_at_ms,
    })
}

/// The queue owner must confirm external cleanup before releasing this running claim.
pub(crate) fn delete_afk_owned_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    expected_attempt: Uuid,
) -> Result<AfkTaskDeletion, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_connection_in(&transaction, project_id, id)?;
    require_managed_task(&task)?;
    if !crate::presence::ordinary_human(&task)
        || task.status != Status::Doing
        || task.execution_state != ExecutionState::Running
        || !transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks
             WHERE id=?1 AND project_id=?2 AND native_source_json IS NULL
               AND status='doing' AND execution_state='running'
               AND EXISTS(SELECT 1 FROM connection_task_attempts WHERE task_id=tasks.id AND attempt_id=?3))",
            params![id.to_string(), project_id.to_string(), expected_attempt.to_string()],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err(StoreError::RunningConflict);
    }
    let deleted = delete_afk_task_db_in(&transaction, task)?;
    transaction.commit()?;
    Ok(deleted)
}

pub fn claim_task(path: &Path, retry_failed: bool) -> Result<Option<Task>, StoreError> {
    claim_task_in(path, DEFAULT_PROJECT_ID, retry_failed)
}

#[derive(Clone, Copy)]
enum RetryAuthority<'a> {
    All,
    Observed(&'a HashSet<Uuid>),
    None,
}

impl RetryAuthority<'_> {
    fn includes(self, id: Uuid) -> bool {
        match self {
            Self::All => true,
            Self::Observed(ids) => ids.contains(&id),
            Self::None => false,
        }
    }

    fn permits(self, task: &Task) -> bool {
        task.execution_state != ExecutionState::Failed || self.includes(task.id)
    }
}

fn promote_next_db(
    db: &Connection,
    project_id: Uuid,
    retry: RetryAuthority<'_>,
) -> Result<(), StoreError> {
    if crate::maintenance::get_db(db)?.operation_id.is_some()
        || project_parallelism_db(db, project_id)? != 1
        || doing_task_db_in(db, project_id)?.is_some()
        || exclusive_work_db(db, project_id)?
        || crate::routing::has_pending_db_in(db, project_id)?
    {
        return Ok(());
    }
    if crate::presence::get_db(db)?.mode == crate::types::UserMode::Active {
        let mut statement = db.prepare(&format!(
            "SELECT {COLUMNS} FROM tasks WHERE status='todo' AND native_source_json IS NULL AND project_id=?1
             AND (execution_state!='failed' OR ?2)
             AND id NOT IN (SELECT task_id FROM connection_queue_skips)
             ORDER BY CASE WHEN id IN (SELECT task_id FROM connection_task_admissions) THEN 0 ELSE 1 END, ordering_position,id"
        ))?;
        for task in
            statement.query_map(params![project_id.to_string(), !matches!(retry, RetryAuthority::None)], task_from_row)?
        {
            let task = task?;
            if !retry.permits(&task) {
                continue;
            }
            if !queue_admission_permitted_db(db, &task)? {
                continue;
            }
            if !crate::routing::eligible_before_barrier_db(db, project_id, task.id)? {
                break;
            }
            if !unresolved_prerequisites_db(db, &task)?.is_empty() {
                continue;
            }
            if validated_managed_agent_db(db, &task)?.is_some_and(|agent| agent.paused) {
                return Ok(());
            }
            db.execute(
                "UPDATE tasks SET status='doing',execution_state='idle',execution_error=NULL,execution_output=NULL WHERE id=?1",
                [task.id.to_string()],
            )?;
            break;
        }
        return Ok(());
    }
    let mut statement = db.prepare(&format!(
        "SELECT {COLUMNS} FROM tasks WHERE status='todo' AND native_source_json IS NULL AND project_id=?1
         AND id NOT IN (SELECT task_id FROM connection_queue_skips)
         AND id NOT IN (SELECT task_id FROM presence_deferred_tasks WHERE reason='failure')
         ORDER BY CASE WHEN id IN (SELECT task_id FROM connection_task_admissions) THEN 0 ELSE 1 END, ordering_position,id"
    ))?;
    for task in statement.query_map([project_id.to_string()], task_from_row)? {
        let task = task?;
        if !queue_admission_permitted_db(db, &task)? {
            continue;
        }
        if !crate::routing::eligible_before_barrier_db(db, project_id, task.id)? {
            break;
        }
        if !unresolved_prerequisites_db(db, &task)?.is_empty() {
            continue;
        }
        if validated_managed_agent_db(db, &task)?.is_some_and(|agent| agent.paused) {
            break;
        }
        if (crate::presence::human_dependent(&task) && !crate::presence::ordinary_human(&task))
            || !crate::routing::eligible_while_afk_db(db, project_id, task.id)?
            || !retry.permits(&task)
            || (crate::presence::ordinary_human(&task)
                && is_prerequisite_db(db, project_id, task.id)?)
        {
            continue;
        }
        db.execute("UPDATE tasks SET status='doing',execution_state='idle',execution_error=NULL,execution_output=NULL WHERE id=?1", [task.id.to_string()])?;
        break;
    }
    Ok(())
}

fn claim_parallel_task_db(
    db: &Connection,
    project_id: Uuid,
    retry: RetryAuthority<'_>,
    running: &[Task],
) -> Result<Option<Task>, StoreError> {
    let afk = crate::presence::get_db(db)?.mode == crate::types::UserMode::Afk;
    if !matches!(retry, RetryAuthority::All) {
        let mut failures = db.prepare(
            "SELECT id FROM tasks WHERE project_id=?1 AND native_source_json IS NULL
             AND status='doing' AND execution_state='failed' AND trigger_mode IN ('fifo','fifo_entry_connection_only_exit')
             AND NOT EXISTS(SELECT 1 FROM managed_agents a WHERE a.id=tasks.agent_id AND a.project_id=tasks.project_id AND a.deleted=1)
             AND id NOT IN (SELECT task_id FROM native_runtime_task_deletions)
             AND (NOT ?2 OR id NOT IN (SELECT task_id FROM presence_deferred_tasks WHERE reason='failure'))",
        )?;
        for id in failures.query_map(params![project_id.to_string(), afk], |row| {
            stored_uuid(row_text(row, 0)?)
        })? {
            if !retry.includes(id?) {
                return Ok(None);
            }
        }
    }
    loop {
        let ids = {
            let mut statement = db.prepare(
                "SELECT id FROM tasks WHERE project_id=?1 AND native_source_json IS NULL
                 AND status IN ('todo','doing') AND execution_state!='running'
                 AND id NOT IN (SELECT task_id FROM connection_queue_skips)
                 AND (NOT ?2 OR id NOT IN (SELECT task_id FROM presence_deferred_tasks WHERE reason='failure'))
                 ORDER BY CASE WHEN id IN (SELECT task_id FROM connection_task_admissions) THEN 0 ELSE 1 END, ordering_position,id",
            )?;
            statement
                .query_map(params![project_id.to_string(), afk], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut earlier = Vec::new();
        let mut deleted = false;
        for id in ids {
            let id = Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let task = get_connection_in(db, project_id, id)?;
            if !queue_admission_permitted_db(db, &task)? {
                continue;
            }
            if !crate::routing::eligible_before_barrier_db(db, project_id, id)? {
                break;
            }
            // Explicit prerequisites outrank FIFO: a prerequisite may be ordered later
            // on this same owner, so a blocked row cannot reserve that owner's turn.
            if !task.blocked_by.is_empty() {
                continue;
            }
            if earlier.iter().any(|other| tasks_share_owner(&task, other))
                || !retry.permits(&task)
                || task
                    .assigned_agent
                    .as_ref()
                    .is_some_and(|agent| agent.paused)
                || (afk
                    && ((crate::presence::human_dependent(&task)
                        && !crate::presence::ordinary_human(&task))
                        || !crate::routing::eligible_while_afk_db(db, project_id, id)?
                        || (crate::presence::ordinary_human(&task)
                            && is_prerequisite_db(db, project_id, id)?)))
            {
                earlier.push(task);
                continue;
            }
            // A ready human interaction is a FIFO exclusive barrier, not another owner
            // to bypass. Earlier ordinary attempts may finish without being cancelled.
            if crate::presence::human_dependent(&task) && !running.is_empty() {
                return Ok(None);
            }
            if running
                .iter()
                .any(|other| admissions_conflict(&task, other))
            {
                earlier.push(task);
                continue;
            }
            if afk && crate::presence::ordinary_human(&task) {
                delete_afk_task_db_in(db, task)?;
                deleted = true;
                break;
            }
            db.execute(
                "UPDATE tasks SET status='doing' WHERE id=?1 AND execution_state!='running'",
                [id.to_string()],
            )?;
            return Ok(Some(claim_task_db_in(db, project_id, id)?));
        }
        if !deleted {
            return Ok(None);
        }
    }
}

pub fn claim_task_in(
    path: &Path,
    project_id: Uuid,
    retry_failed: bool,
) -> Result<Option<Task>, StoreError> {
    let retry = if retry_failed { RetryAuthority::All } else { RetryAuthority::None };
    claim_with_authority_in(path, project_id, retry)
}

pub(crate) fn claim_queue_task_in(
    path: &Path,
    project_id: Uuid,
    retry_tasks: &HashSet<Uuid>,
) -> Result<Option<Task>, StoreError> {
    let retry = if retry_tasks.is_empty() {
        RetryAuthority::None
    } else {
        RetryAuthority::Observed(retry_tasks)
    };
    claim_with_authority_in(path, project_id, retry)
}

fn claim_with_authority_in(
    path: &Path,
    project_id: Uuid,
    retry: RetryAuthority<'_>,
) -> Result<Option<Task>, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if crate::maintenance::get_db(&transaction)?
        .operation_id
        .is_some()
    {
        return Ok(None);
    }
    let project = crate::project_binding::require_ready_db(&transaction, project_id)?;
    if crate::routing::has_pending_db_in(&transaction, project_id)?
        || exclusive_work_db(&transaction, project_id)?
    {
        return Ok(None);
    }
    let running = running_tasks_db(&transaction, project_id)?;
    if running.len() >= usize::from(project.max_parallel_tasks)
        || running.iter().any(crate::presence::human_dependent)
    {
        return Ok(None);
    }
    if project.max_parallel_tasks > 1 {
        let task = claim_parallel_task_db(&transaction, project_id, retry, &running)?;
        transaction.commit()?;
        return Ok(task);
    }
    let afk = crate::presence::get_db(&transaction)?.mode == crate::types::UserMode::Afk;
    let task = loop {
        let mut doing = doing_task_db_in(&transaction, project_id)?;
        let defer_doing = if let Some(task) = &doing {
            task.execution_state != ExecutionState::Running
                && (!queue_admission_permitted_db(&transaction, task)?
                    || !task.blocked_by.is_empty()
                    || (afk
                        && task.execution_state == ExecutionState::Idle
                        && ((crate::presence::human_dependent(task)
                            && !crate::presence::ordinary_human(task))
                            || (crate::presence::ordinary_human(task)
                                && is_prerequisite_db(&transaction, project_id, task.id)?))))
        } else {
            false
        };
        if defer_doing {
            transaction.execute(
                "UPDATE tasks SET status='todo' WHERE id=?1",
                [doing.as_ref().expect("checked doing task").id.to_string()],
            )?;
            doing = None;
        }
        if doing.is_none() {
            promote_next_db(&transaction, project_id, retry)?;
            doing = doing_task_db_in(&transaction, project_id)?;
        }
        let Some(task) = doing.filter(|task| {
            task.execution_state == ExecutionState::Idle
                || (task.execution_state == ExecutionState::Failed && retry.permits(task))
        }) else {
            break None;
        };
        if !crate::routing::eligible_before_barrier_db(&transaction, project_id, task.id)? {
            break None;
        }
        if task
            .assigned_agent
            .as_ref()
            .is_some_and(|agent| agent.paused)
        {
            break None;
        }
        if afk && crate::presence::ordinary_human(&task) {
            if !crate::routing::eligible_while_afk_db(&transaction, project_id, task.id)? {
                break None;
            }
            delete_afk_task_db_in(&transaction, task)?;
            continue;
        }
        break Some(claim_task_db_in(&transaction, project_id, task.id)?);
    };
    transaction.commit()?;
    Ok(task)
}

/// Read-only identity fence for live executor projections. It never hydrates
/// admission authority onto generic Task snapshots.
pub(crate) fn execution_attempt_current(
    path: &Path,
    task: &Task,
    expected_attempt: Uuid,
) -> Result<bool, StoreError> {
    let connection = connect(path)?;
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks t
         JOIN connection_task_attempts a ON a.task_id=t.id
         WHERE t.id=?1 AND t.project_id=?2 AND t.agent_id IS ?3
           AND t.native_source_json IS NULL AND t.status='doing'
           AND t.execution_state='running' AND a.attempt_id=?4)",
        params![
            task.id.to_string(),
            task.project_id.to_string(),
            task.agent_id.map(|id| id.to_string()),
            expected_attempt.to_string()
        ],
        |row| row.get(0),
    )?)
}

/// Only the current ordinary admission may amend its child history. Each
/// receipt contains a real native row from one run; earlier turns in the same
/// attempt (for example a Todo plan) are not discarded.
pub(crate) fn save_subagents(
    path: &Path, project_id: Uuid, id: Uuid, attempt: Uuid, rows: &[crate::types::TaskSubagent],
) -> Result<(), StoreError> {
    let mut connection = connect(path)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let previous: Option<String> = tx.query_row(
        "SELECT subagents_json FROM tasks WHERE id=?1 AND project_id=?2 AND status='doing'
         AND execution_state='running' AND native_source_json IS NULL AND EXISTS
         (SELECT 1 FROM connection_task_attempts WHERE task_id=tasks.id AND attempt_id=?3)",
        params![id.to_string(), project_id.to_string(), attempt.to_string()], |row| row.get(0)
    ).optional()?;
    let Some(previous) = previous else { return Err(StoreError::RunningConflict) };
    let mut accumulated: Vec<crate::types::TaskSubagent> = serde_json::from_str(&previous)
        .map_err(crate::workflow::WorkflowError::from)?;
    for row in rows {
        if let Some(existing) = accumulated.iter_mut().find(|existing| existing.id == row.id) {
            existing.clone_from(row);
        } else {
            accumulated.push(row.clone());
        }
    }
    tx.execute("UPDATE tasks SET subagents_json=?2 WHERE id=?1", params![id.to_string(),
        serde_json::to_string(&accumulated).expect("child evidence serializes")])?;
    tx.commit()?;
    Ok(())
}

/// Persist loop evidence only while the captured managed admission is still running.
/// Workflow attempts may be ephemeral; absence must not create execution authority.
pub(crate) fn save_loop_progress(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    expected_attempt: Uuid,
    progress: LoopProgress,
) -> Result<bool, StoreError> {
    Ok(connect(path)?.execute(
        "UPDATE tasks SET loop_progress_json=?3
         WHERE id=?1 AND project_id=?2 AND task_kind='agentic_loop' AND native_source_json IS NULL
           AND status='doing' AND execution_state='running'
           AND EXISTS(SELECT 1 FROM connection_task_attempts WHERE task_id=tasks.id AND attempt_id=?4)",
        params![
            id.to_string(),
            project_id.to_string(),
            serde_json::to_string(&progress).expect("loop progress serializes"),
            expected_attempt.to_string(),
        ],
    )? != 0)
}

pub fn finish_execution(
    path: &Path,
    id: Uuid,
    expected_attempt: Uuid,
    success: bool,
    output: &str,
    error: Option<&str>,
    subtasks: &[String],
    advance: bool,
) -> Result<Option<Task>, StoreError> {
    finish_execution_in(
        path,
        DEFAULT_PROJECT_ID,
        id,
        expected_attempt,
        success,
        output,
        error,
        subtasks,
        advance,
    )
}

pub fn finish_execution_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    expected_attempt: Uuid,
    success: bool,
    output: &str,
    error: Option<&str>,
    subtasks: &[String],
    advance: bool,
) -> Result<Option<Task>, StoreError> {
    finish_queue_execution_in(
        path, project_id, id, expected_attempt, success, output, error, subtasks, advance, false,
    )
}

pub(crate) fn finish_queue_execution_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    expected_attempt: Uuid,
    success: bool,
    output: &str,
    error: Option<&str>,
    subtasks: &[String],
    advance: bool,
    defer_failure: bool,
) -> Result<Option<Task>, StoreError> {
    let subtasks_json = serde_json::json!(subtasks).to_string();
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    reject_native_id(&transaction, project_id, id)?;
    let updated = transaction.execute(
        "UPDATE tasks SET status=CASE WHEN ?2 THEN 'done' WHEN ?8 THEN 'todo' ELSE status END,
             execution_state=CASE WHEN ?2 THEN 'succeeded' ELSE 'failed' END,
             execution_output=?3, execution_error=CASE WHEN ?2 THEN NULL ELSE COALESCE(?4, 'Task execution failed') END,
             subtasks_json=?5
         WHERE id=?1 AND project_id=?6 AND native_source_json IS NULL AND status='doing' AND execution_state='running'
           AND EXISTS(SELECT 1 FROM connection_task_attempts WHERE task_id=tasks.id AND attempt_id=?7)",
        params![id.to_string(), success, output, error, subtasks_json, project_id.to_string(), expected_attempt.to_string(), defer_failure],
    )?;
    if updated == 0 {
        transaction.commit()?;
        return Ok(None);
    }
    if !success && defer_failure {
        transaction.execute(
            "INSERT INTO presence_deferred_tasks(task_id,reason) VALUES(?1,'failure')
             ON CONFLICT(task_id) DO UPDATE SET reason='failure'",
            [id.to_string()],
        )?;
    }
    let task = get_connection_in(&transaction, project_id, id)?;
    crate::questions::finish_human_db(&transaction, id)?;
    let routing = success
        && crate::routing::task_completed_in(&transaction, project_id, &task, expected_attempt)?;
    if success && advance && !routing {
        promote_next_db(&transaction, project_id, RetryAuthority::None)?;
    }
    transaction.commit()?;
    Ok(Some(task))
}

pub fn retry_execution(
    path: &Path,
    id: Uuid,
    expected_attempt: Uuid,
    error: &str,
) -> Result<Task, StoreError> {
    retry_execution_in(path, DEFAULT_PROJECT_ID, id, expected_attempt, error)
}

pub fn retry_execution_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    expected_attempt: Uuid,
    error: &str,
) -> Result<Task, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    reject_native_id(&transaction, project_id, id)?;
    if transaction.execute(
        "UPDATE tasks SET status='todo', execution_state='failed', execution_error=?2,
             execution_output=NULL
         WHERE id=?1 AND project_id=?3 AND native_source_json IS NULL AND status='doing' AND execution_state='running'
           AND EXISTS(SELECT 1 FROM connection_task_attempts WHERE task_id=tasks.id AND attempt_id=?4)",
        params![id.to_string(), error, project_id.to_string(), expected_attempt.to_string()],
    )? == 0
    {
        return Err(StoreError::RunningConflict);
    }
    let task = get_connection_in(&transaction, project_id, id)?;
    crate::questions::finish_human_db(&transaction, id)?;
    transaction.commit()?;
    Ok(task)
}

pub fn cancel_execution(
    path: &Path,
    id: Uuid,
    expected_attempt: Uuid,
    error: &str,
) -> Result<(), StoreError> {
    cancel_execution_in(path, DEFAULT_PROJECT_ID, id, expected_attempt, error)
}

pub fn cancel_execution_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    expected_attempt: Uuid,
    error: &str,
) -> Result<(), StoreError> {
    let connection = connect(path)?;
    reject_native_id(&connection, project_id, id)?;
    connection.execute(
        "UPDATE tasks SET execution_state='failed', execution_error=?2
         WHERE id=?1 AND project_id=?3 AND native_source_json IS NULL AND status='doing' AND execution_state='running'
           AND EXISTS(SELECT 1 FROM connection_task_attempts WHERE task_id=tasks.id AND attempt_id=?4)",
        params![id.to_string(), error, project_id.to_string(), expected_attempt.to_string()],
    )?;
    Ok(())
}

pub fn interrupt_running(path: &Path, error: &str) -> Result<(), StoreError> {
    interrupt_running_in(path, DEFAULT_PROJECT_ID, error)
}

pub fn interrupt_all_running(path: &Path, error: &str) -> Result<(), StoreError> {
    let connection = connect(path)?;
    connection.execute(
        "UPDATE tasks SET execution_state='failed', execution_error=?1 WHERE execution_state='running' AND native_source_json IS NULL",
        [error],
    )?;
    Ok(())
}

pub fn interrupt_running_in(path: &Path, project_id: Uuid, error: &str) -> Result<(), StoreError> {
    let connection = connect(path)?;
    connection.execute(
        "UPDATE tasks SET execution_state='failed', execution_error=?1 WHERE project_id=?2 AND execution_state='running' AND native_source_json IS NULL",
        params![error, project_id.to_string()],
    )?;
    Ok(())
}

fn patched<T>(patch: Patch<T>, current: Option<T>) -> Option<T> {
    match patch {
        Patch::Missing => current,
        Patch::Value(value) => value,
    }
}

pub(crate) fn get_connection_in(
    connection: &Connection,
    project_id: Uuid,
    id: Uuid,
) -> Result<Task, StoreError> {
    let mut task = connection
        .query_row(
            &format!("SELECT {COLUMNS} FROM tasks WHERE id=?1 AND project_id=?2"),
            params![id.to_string(), project_id.to_string()],
            task_from_row,
        )
        .optional()?
        .ok_or(StoreError::NotFound)?;
    task.context_spaces = task_context_space_references(connection, id)?;
    hydrate_managed_agent_db(connection, &mut task)?;
    task.agent_binding = agent_binding_db(connection, &task)?;
    hydrate_blockers_db(connection, &mut task)?;
    Ok(task)
}

pub fn requires_ask_user_rebind_in(
    path: &Path,
    project_id: Uuid,
    task_id: Uuid,
) -> Result<bool, StoreError> {
    let connection = connect(path)?;
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM imported_dialog_bindings WHERE project_id=?1 AND task_id=?2)",
        params![project_id.to_string(), task_id.to_string()],
        |row| row.get(0),
    )?)
}

pub fn require_dialog_rebound_in(
    path: &Path,
    project_id: Uuid,
    task_id: Uuid,
) -> Result<(), StoreError> {
    require_dialog_rebound_db_in(&connect(path)?, project_id, task_id)
}

fn require_dialog_rebound_db_in(
    connection: &Connection,
    project_id: Uuid,
    task_id: Uuid,
) -> Result<(), StoreError> {
    let required: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM imported_dialog_bindings WHERE project_id=?1 AND task_id=?2)",
        params![project_id.to_string(), task_id.to_string()],
        |row| row.get(0),
    )?;
    if required {
        return Err(StoreError::Conflict(
            "Historical AskUser target requires explicit rebinding: select the intended external tab/agent and save its task configuration before Play.".into(),
        ));
    }
    Ok(())
}

fn connect(path: &Path) -> Result<Connection, StoreError> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}

fn task_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
    let id: String = row.get(0)?;
    let task_kind: String = row.get(6)?;
    let task_config_json: Option<String> = row.get(7)?;
    let task_config = task_config_json
        .map(|value| {
            serde_json::from_str::<TaskConfig>(&value).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    7,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()?;
    let task_kind = TaskKind::parse(&task_kind).ok_or(rusqlite::Error::InvalidQuery)?;
    validate_task_configuration(task_kind, task_config.as_ref())
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let subtasks_json: String = row.get(8)?;
    let subtasks = serde_json::from_str::<Vec<String>>(&subtasks_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let status: String = row.get(9)?;
    let execution_state: String = row.get(10)?;
    let images_json: String = row.get(15)?;
    let images = serde_json::from_str(&images_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(15, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let prerequisite_ids_json: String = row.get(18)?;
    let prerequisite_ids = serde_json::from_str(&prerequisite_ids_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(18, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(Task {
        trigger_mode: TaskTriggerMode::parse(&row.get::<_, String>(19)?)
            .ok_or(rusqlite::Error::InvalidQuery)?,
        execution_attempt: None,
        execution_activity: None,
        agent_id: row
            .get::<_, Option<String>>(17)?
            .map(|id| Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery))
            .transpose()?,
        assigned_agent: None,
        isolated_agent: false,
        id: Uuid::parse_str(&id).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        project_id: Uuid::parse_str(&row.get::<_, String>(13)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        title: row.get(1)?,
        description: row.get(2)?,
        images,
        prerequisite_ids,
        blocked_by: Vec::new(),
        model: row.get(3)?,
        space_id: row.get(4)?,
        space_name: row.get(5)?,
        task_kind,
        task_config,
        subtasks,
        subagents: serde_json::from_str(row.get_ref(20)?.as_str()?).map_err(|error|
            rusqlite::Error::FromSqlConversionFailure(20, rusqlite::types::Type::Text, Box::new(error)))?,
        loop_progress: row
            .get::<_, Option<String>>(16)?
            .map(|raw| {
                serde_json::from_str(&raw).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        16,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?,
        status: Status::parse(&status).ok_or(rusqlite::Error::InvalidQuery)?,
        execution_state: ExecutionState::parse(&execution_state)
            .ok_or(rusqlite::Error::InvalidQuery)?,
        execution_error: row.get(11)?,
        execution_output: row.get(12)?,
        context_spaces: Vec::new(),
        agent_binding: None,
        native_source: row
            .get::<_, Option<String>>(14)?
            .map(|raw| {
                serde_json::from_str(&raw).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        14,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?,
    })
}

/// Explicit local authority fixture for storage/scheduler tests using mock executors.
/// Binding lifecycle tests use production initialize and a disposable socket instead.
#[cfg(test)]
pub(crate) fn test_initialize(path: &Path) -> Result<(), StoreError> {
    initialize(path)?;
    let db = connect(path)?;
    for project in projects(path)?.0 {
        let imported: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_import_archives WHERE project_id=?1)",
            [project.id.to_string()],
            |row| row.get(0),
        )?;
        if !imported {
            crate::project_binding::test_authorize(path, project.id)?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_create_project(path: &Path, name: String) -> Result<Project, StoreError> {
    let id = Uuid::new_v4();
    let db = connect(path)?;
    db.execute(
        "INSERT INTO projects(id,name,selected) VALUES(?1,?2,0)",
        params![id.to_string(), name],
    )?;
    db.execute(
        "INSERT INTO project_workspace_bindings(project_id,binding,audit) VALUES(?1,?2,'[]')",
        params![
            id.to_string(),
            serde_json::to_string(&crate::types::WorkspaceBinding::default()).unwrap()
        ],
    )?;
    crate::project_binding::test_authorize(path, id)
}

#[cfg(test)]
pub(crate) fn upsert_native_observations(
    path: &Path,
    project_id: Uuid,
    observations: &[crate::native_tasks::NativeTaskObservation],
) -> Result<(), StoreError> {
    // Store fixtures can describe several sessions; the watcher reads one
    // complete batch (and binding witness) per reported journal.
    for batch in observations.chunk_by(|a, b| {
        a.source.session_id == b.source.session_id
            && a.source.workspace_durable_id == b.source.workspace_durable_id
            && a.source.endpoint == b.source.endpoint
    }) {
        let first = &batch[0];
        let session = crate::native_tasks::NativeSessionKey {
            project_id,
            endpoint: first.source.endpoint.clone(),
            workspace_durable_id: first.source.workspace_durable_id,
            session_id: first.source.session_id.clone(),
        };
        upsert_native_session(path, &session, &first.server_incarnation, first.binding_revision, batch)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_native_observation(
    path: &Path,
    project_id: Uuid,
    session: &str,
    prompt: &str,
    current: bool,
) -> crate::native_tasks::NativeTaskObservation {
    let project = crate::project_binding::project(path, project_id).unwrap();
    let binding = project.workspace_binding;
    crate::native_tasks::NativeTaskObservation {
        source: crate::types::NativeTaskSource {
            agent_deleted: false,
            endpoint: binding.endpoint.unwrap(),
            workspace_durable_id: binding.durable_id.unwrap(),
            session_id: session.into(),
            prompt_id: prompt.into(),
            session_file: format!("/native/sessions/{session}.jsonl"),
            agent_id: "native-agent".into(),
            tab_id: "native-tab".into(),
            agent_name: "Native OMP".into(),
            activity: NativeTaskActivity::Working,
            diagnostic: None,
            todo: None,
            steering: false,
            parent_prompt_id: None,
        },
        server_incarnation: binding.server_incarnation.unwrap(),
        binding_revision: binding.revision,
        title: "OMP Prompt - Nov 4, 14:32".into(),
        description: Some(format!("Exact user prompt: {prompt}")),
        images: Vec::new(),
        subagents: Vec::new(),
        model: Some("native/model".into()),
        status: Status::Doing,
        execution_state: ExecutionState::Running,
        execution_error: None,
        execution_output: None,
        current,
        managed: false,
        publish: true,
        created_at_ms: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, Barrier},
        thread,
    };
    use tempfile::tempdir;

    fn input(title: &str) -> CreateTask {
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
        }
    }

    fn assigned_task(path: &Path, title: &str, agent: Uuid) -> Task {
        let mut authored = input(title);
        authored.agent_id = Some(agent);
        create(path, authored).unwrap()
    }

    #[test]
    fn trigger_mode_edits_preserve_omission_and_reject_null_or_invalid_authoring() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("trigger-mode.sqlite");
        test_initialize(&path).unwrap();
        let task = create(
            &path,
            serde_json::from_value(serde_json::json!({
                "title":"Connection task", "trigger_mode":"connection_only",
            }))
            .unwrap(),
        )
        .unwrap();
        let renamed = update(
            &path,
            task.id,
            serde_json::from_value(serde_json::json!({
                "title":"Renamed without changing policy",
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(renamed.trigger_mode, TaskTriggerMode::ConnectionOnly);
        let null_update: UpdateTask = serde_json::from_value(serde_json::json!({
            "title":"Rejected null", "trigger_mode":null,
        }))
        .unwrap();
        assert!(matches!(
            update(&path, task.id, null_update),
            Err(StoreError::Validation(_))
        ));
        for value in [
            serde_json::Value::Null,
            serde_json::json!("connection"),
            serde_json::json!("FIFO"),
        ] {
            assert!(
                serde_json::from_value::<CreateTask>(serde_json::json!({
                    "title":"Invalid policy", "trigger_mode":value,
                }))
                .is_err()
            );
        }
        assert_eq!(get(&path, task.id).unwrap(), renamed);
        assert!(claim_task(&path, true).unwrap().is_none());
        let fifo = update(
            &path,
            task.id,
            serde_json::from_value(serde_json::json!({
                "title":renamed.title, "trigger_mode":"fifo",
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(fifo.trigger_mode, TaskTriggerMode::Fifo);
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, task.id);
    }

    #[test]
    fn engine_lane_rebuild_preserves_all_authored_modes_and_selection() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("legacy-kinds.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE tasks (
                id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT,
                status TEXT NOT NULL, task_kind TEXT CHECK(task_kind IN ('standard','todo_list')),
                trigger_mode TEXT NOT NULL, ordering_position INTEGER NOT NULL,
                prerequisite_ids_json TEXT NOT NULL
            );"
        ).unwrap();
        let id = |i| format!("00000001-0000-4000-8000-{i:012}");
        for (i, pos, mode, prerequisites) in [
            (1, 0, "connection_only", "[]".into()),
            (2, 2, "fifo_entry_connection_only_exit", "[]".into()),
            (3, 1, "connection_only_entry_fifo_exit", "[]".into()),
            (4, 3, "fifo", serde_json::json!([id(2)]).to_string()),
        ] {
            db.execute(
                "INSERT INTO tasks VALUES(?1,?2,NULL,'todo','standard',?3,?4,?5)",
                params![id(i), format!("Task {i}"), mode, pos, prerequisites],
            ).unwrap();
        }
        let snapshot = |db: &Connection| {
            db.prepare("SELECT id,ordering_position,prerequisite_ids_json,trigger_mode FROM tasks ORDER BY ordering_position")
                .unwrap()
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let before = snapshot(&db);
        eprintln!("legacy seed: {before:?}");
        drop(db);
        for _ in 0..2 {
            test_initialize(&path).unwrap();
            let migrated = snapshot(&Connection::open(&path).unwrap());
            eprintln!("legacy readback: {migrated:?}");
            assert_eq!(migrated, before);
        }
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id.to_string(), id(2));
        assert!(admitted.execution_attempt.is_some());
        assert_eq!(get(&path, id(1).parse().unwrap()).unwrap().status, Status::Todo);

        let without_mode = directory.path().join("legacy-without-mode.sqlite");
        Connection::open(&without_mode).unwrap().execute_batch(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY,title TEXT NOT NULL,description TEXT,
              status TEXT NOT NULL,task_kind TEXT CHECK(task_kind IN ('standard','todo_list')));
             INSERT INTO tasks VALUES('00000001-0000-4000-8000-000000000001','No authored mode',NULL,'todo','standard');"
        ).unwrap();
        test_initialize(&without_mode).unwrap();
        let default = claim_task(&without_mode, false).unwrap().unwrap();
        assert_eq!(default.id.to_string(), id(1));
        assert_eq!(default.trigger_mode, TaskTriggerMode::Fifo);
    }

    #[test]
    fn engine_lane_future_schema_refuses_before_touching_file() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("future.sqlite");
        Connection::open(&path).unwrap().execute_batch(
            "CREATE TABLE sentinel(value TEXT); INSERT INTO sentinel VALUES('future');
             PRAGMA user_version=999;"
        ).unwrap();
        let before = fs::read(&path).unwrap();
        let error = initialize(&path).unwrap_err().to_string();
        assert!(error.contains("Unsupported Trackr database schema version 999"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
        let db = Connection::open(&path).unwrap();
        assert_eq!(db.pragma_query_value::<String, _>(None, "journal_mode", |r| r.get(0)).unwrap(), "delete");
        assert_eq!(db.query_row("SELECT value FROM sentinel", [], |r| r.get::<_, String>(0)).unwrap(), "future");
    }

    #[test]
    fn engine_lane_play_authorization_does_not_extend_to_new_failures() {
        for max_parallel_tasks in [1, 2] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("observed-retries.sqlite");
            test_initialize(&path).unwrap();
            control_parallelism_in(&path, DEFAULT_PROJECT_ID, ProjectParallelism { max_parallel_tasks }).unwrap();
            let late = assigned_task(&path, "Failure after Play", roster_agent(&path, DEFAULT_PROJECT_ID, "A").id);
            let observed = assigned_task(&path, "Failure observed by Play", roster_agent(&path, DEFAULT_PROJECT_ID, "B").id);
            let db = connect(&path).unwrap();
            for task in [&late, &observed] {
                db.execute(
                    "UPDATE tasks SET execution_state='failed',execution_error='previous attempt' WHERE id=?1",
                    [task.id.to_string()],
                ).unwrap();
            }
            let retries = HashSet::from([observed.id]);
            let admitted = claim_queue_task_in(&path, DEFAULT_PROJECT_ID, &retries).unwrap().unwrap();
            assert_eq!(admitted.id, observed.id);
            assert!(claim_queue_task_in(&path, DEFAULT_PROJECT_ID, &HashSet::new()).unwrap().is_none());
            assert_eq!(get(&path, late.id).unwrap().execution_error.as_deref(), Some("previous attempt"));
        }
    }

    #[test]
    fn legacy_two_mode_constraint_migrates_without_losing_tasks_or_prerequisites() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("legacy-trigger.sqlite");
        test_initialize(&path).unwrap();
        let prerequisite = create(&path, input("Preserved prerequisite")).unwrap();
        let dependent = create(
            &path,
            serde_json::from_value(serde_json::json!({
                "title":"Preserved dependent", "trigger_mode":"connection_only",
                "prerequisite_ids":[prerequisite.id],
            }))
            .unwrap(),
        )
        .unwrap();
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "ALTER TABLE tasks ADD COLUMN legacy_trigger_mode TEXT NOT NULL DEFAULT 'fifo'
                CHECK (legacy_trigger_mode IN ('fifo','connection_only'));
                UPDATE tasks SET legacy_trigger_mode=trigger_mode;
                ALTER TABLE tasks DROP COLUMN trigger_mode;
                ALTER TABLE tasks RENAME COLUMN legacy_trigger_mode TO trigger_mode;",
            )
            .unwrap();
        }
        test_initialize(&path).unwrap();
        assert_eq!(get(&path, prerequisite.id).unwrap(), prerequisite);
        assert_eq!(get(&path, dependent.id).unwrap(), dependent);
        let new = create(
            &path,
            serde_json::from_value(serde_json::json!({
                "title":"New mixed policy", "trigger_mode":"connection_only_entry_fifo_exit",
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            new.trigger_mode,
            TaskTriggerMode::ConnectionOnlyEntryFifoExit
        );
        assert!(
            claim_task(&path, false)
                .unwrap()
                .is_some_and(|task| task.id == prerequisite.id)
        );
    }

    #[test]
    fn managed_roster_capacity_serializes_creation_and_limit_reduction() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent-limit.sqlite");
        test_initialize(&path).unwrap();
        let limit = |max_agents| crate::types::ProjectAgentLimit { max_agents };
        control_agent_limit_in(&path, DEFAULT_PROJECT_ID, limit(2)).unwrap();
        let create = |name: &str| CreateManagedAgent {
            name: name.into(),
            model: "provider/model".into(),
            color: "#123abc".into(),
        };
        let first = create_managed_agent_in(&path, DEFAULT_PROJECT_ID, create("First")).unwrap();
        let task = assigned_task(&path, "Preserved", first.id);
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let path = path.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    create_managed_agent_in(
                        &path,
                        DEFAULT_PROJECT_ID,
                        CreateManagedAgent {
                            name: format!("Contender {index}"),
                            model: "provider/model".into(),
                            color: "#123abc".into(),
                        },
                    )
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .filter(|result| result.is_err())
                .all(|result| matches!(result, Err(StoreError::ManagedAgentConflict(_))))
        );
        assert!(matches!(
            control_agent_limit_in(&path, DEFAULT_PROJECT_ID, limit(1)),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(
            crate::project_binding::project(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .max_agents,
            2
        );
        assert_eq!(
            list_managed_agents_in(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .agents
                .len(),
            2
        );
        assert_eq!(list(&path).unwrap()[0].id, task.id);
        control_agent_limit_in(&path, DEFAULT_PROJECT_ID, limit(3)).unwrap();

        // A creation racing a reduction must win exclusively: either the lower
        // cap commits first, or the new roster member makes that reduction fail.
        let barrier = Arc::new(Barrier::new(2));
        let creator_path = path.clone();
        let creator_barrier = barrier.clone();
        let creator = thread::spawn(move || {
            creator_barrier.wait();
            create_managed_agent_in(
                &creator_path,
                DEFAULT_PROJECT_ID,
                CreateManagedAgent {
                    name: "Racing reduction".into(),
                    model: "provider/model".into(),
                    color: "#123abc".into(),
                },
            )
        });
        barrier.wait();
        let reduced = control_agent_limit_in(&path, DEFAULT_PROJECT_ID, limit(2));
        let created = creator.join().unwrap();
        assert_ne!(reduced.is_ok(), created.is_ok());
        let project = crate::project_binding::project(&path, DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            usize::from(project.max_agents),
            list_managed_agents_in(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .agents
                .len()
        );
        assert_eq!(project.max_parallel_tasks, 1);
    }

    #[test]
    fn legacy_over_capacity_roster_survives_migration_until_limit_is_raised() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("legacy-agent-limit.sqlite");
        test_initialize(&path).unwrap();
        control_agent_limit_in(
            &path,
            DEFAULT_PROJECT_ID,
            crate::types::ProjectAgentLimit { max_agents: 17 },
        )
        .unwrap();
        for index in 0..17 {
            create_managed_agent_in(
                &path,
                DEFAULT_PROJECT_ID,
                CreateManagedAgent {
                    name: format!("Existing {index}"),
                    model: "provider/model".into(),
                    color: "#123abc".into(),
                },
            )
            .unwrap();
        }
        let before = list_managed_agents_in(&path, DEFAULT_PROJECT_ID).unwrap();
        connect(&path)
            .unwrap()
            .execute_batch("ALTER TABLE projects DROP COLUMN max_agents;")
            .unwrap();
        initialize(&path).unwrap();
        assert_eq!(
            list_managed_agents_in(&path, DEFAULT_PROJECT_ID).unwrap(),
            before
        );
        assert_eq!(
            crate::project_binding::project(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .max_agents,
            16
        );
        let input = CreateManagedAgent {
            name: "Next".into(),
            model: "provider/model".into(),
            color: "#123abc".into(),
        };
        assert!(matches!(
            create_managed_agent_in(&path, DEFAULT_PROJECT_ID, input.clone()),
            Err(StoreError::ManagedAgentConflict(_))
        ));
        control_agent_limit_in(
            &path,
            DEFAULT_PROJECT_ID,
            crate::types::ProjectAgentLimit { max_agents: 65535 },
        )
        .unwrap();
        assert!(create_managed_agent_in(&path, DEFAULT_PROJECT_ID, input).is_ok());
    }

    #[test]
    fn parallel_claim_races_obey_capacity_and_named_or_shared_owner_order() {
        for named in [false, true] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("parallel-race.sqlite");
            test_initialize(&path).unwrap();
            control_parallelism_in(
                &path,
                DEFAULT_PROJECT_ID,
                ProjectParallelism {
                    max_parallel_tasks: 2,
                },
            )
            .unwrap();
            let a = roster_agent(&path, DEFAULT_PROJECT_ID, "A");
            let b = roster_agent(&path, DEFAULT_PROJECT_ID, "B");
            let c = roster_agent(&path, DEFAULT_PROJECT_ID, "C");
            let first = if named {
                assigned_task(&path, "A1", a.id)
            } else {
                create(&path, input("Shared1")).unwrap()
            };
            let next = if named {
                assigned_task(&path, "A2", a.id)
            } else {
                create(&path, input("Shared2")).unwrap()
            };
            let independent = assigned_task(&path, "B1", b.id);
            let third = assigned_task(&path, "C1", c.id);
            let barrier = Barrier::new(4);
            let claimed = thread::scope(|scope| {
                let handles: Vec<_> = (0..3)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            claim_task(&path, false).unwrap()
                        })
                    })
                    .collect();
                barrier.wait();
                handles
                    .into_iter()
                    .filter_map(|handle| handle.join().unwrap())
                    .collect::<Vec<_>>()
            });
            assert_eq!(
                claimed.iter().map(|task| task.id).collect::<HashSet<_>>(),
                HashSet::from([first.id, independent.id])
            );
            assert_eq!(claimed.len(), 2);
            assert!(claim_task(&path, false).unwrap().is_none());
            assert_eq!(get(&path, third.id).unwrap().status, Status::Todo);
            let first_attempt = claimed
                .iter()
                .find(|task| task.id == first.id)
                .unwrap()
                .execution_attempt
                .unwrap();
            let peer_before = get(&path, independent.id).unwrap();
            finish_execution(
                &path,
                first.id,
                first_attempt,
                true,
                "A complete",
                None,
                &[],
                true,
            )
            .unwrap()
            .unwrap();
            assert_eq!(get(&path, independent.id).unwrap(), peer_before);
            assert_eq!(get(&path, next.id).unwrap().status, Status::Todo);
            assert_eq!(claim_task(&path, false).unwrap().unwrap().id, next.id);
            assert!(claim_task(&path, false).unwrap().is_none());
        }
    }

    #[test]
    fn paused_owner_bypass_requires_explicit_parallel_opt_in() {
        for limit in [1, 2] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("parallel-pause.sqlite");
            test_initialize(&path).unwrap();
            if limit > 1 {
                control_parallelism_in(
                    &path,
                    DEFAULT_PROJECT_ID,
                    ProjectParallelism {
                        max_parallel_tasks: limit,
                    },
                )
                .unwrap();
            }
            let paused = roster_agent(&path, DEFAULT_PROJECT_ID, "Paused");
            let ready = roster_agent(&path, DEFAULT_PROJECT_ID, "Independent");
            let head = assigned_task(&path, "Head", paused.id);
            let tail = assigned_task(&path, "Same owner tail", paused.id);
            let independent = assigned_task(&path, "Independent", ready.id);
            control_managed_agent_in(
                &path,
                DEFAULT_PROJECT_ID,
                paused.id,
                ControlManagedAgent { playing: false },
            )
            .unwrap();
            let admitted = claim_task(&path, false).unwrap();
            assert_eq!(
                admitted.map(|task| task.id),
                (limit > 1).then_some(independent.id)
            );
            assert!(claim_task(&path, false).unwrap().is_none());
            control_managed_agent_in(
                &path,
                DEFAULT_PROJECT_ID,
                paused.id,
                ControlManagedAgent { playing: true },
            )
            .unwrap();
            assert_eq!(claim_task(&path, false).unwrap().unwrap().id, head.id);
            assert!(claim_task(&path, false).unwrap().is_none());
            assert_eq!(get(&path, tail.id).unwrap().status, Status::Todo);
        }
    }

    #[test]
    fn parallel_manual_preemption_fences_one_owner_and_preserves_unrelated_attempts() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("parallel-preemption.sqlite");
        test_initialize(&path).unwrap();
        control_parallelism_in(
            &path,
            DEFAULT_PROJECT_ID,
            ProjectParallelism {
                max_parallel_tasks: 2,
            },
        )
        .unwrap();
        let a = roster_agent(&path, DEFAULT_PROJECT_ID, "A");
        let b = roster_agent(&path, DEFAULT_PROJECT_ID, "B");
        let c = roster_agent(&path, DEFAULT_PROJECT_ID, "C");
        let first = assigned_task(&path, "A1", a.id);
        let independent = assigned_task(&path, "B1", b.id);
        let replacement = assigned_task(&path, "A2", a.id);
        let full = assigned_task(&path, "C1", c.id);
        let admitted = claim_task(&path, false).unwrap().unwrap();
        let peer = claim_task(&path, false).unwrap().unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(preflight_start_task_in(&path, DEFAULT_PROJECT_ID, full.id).is_err());
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        assert_eq!(
            preflight_start_task_in(&path, DEFAULT_PROJECT_ID, replacement.id)
                .unwrap()
                .unwrap()
                .id,
            first.id
        );
        let TaskStatusResult::Task(restarted) = start_task_in(
            &path,
            DEFAULT_PROJECT_ID,
            first.id,
            Some(first.id),
            admitted.execution_attempt,
            None,
        )
        .unwrap() else {
            panic!("ordinary restart deleted task");
        };
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(matches!(
            start_task_in(
                &path,
                DEFAULT_PROJECT_ID,
                replacement.id,
                Some(first.id),
                admitted.execution_attempt,
                None
            ),
            Err(StoreError::RunningConflict)
        ));
        assert!(matches!(
            start_task_in(
                &path,
                DEFAULT_PROJECT_ID,
                replacement.id,
                Some(independent.id),
                peer.execution_attempt,
                None
            ),
            Err(StoreError::DoingConflict)
        ));
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        let peer_before = get(&path, independent.id).unwrap();
        let TaskStatusResult::Task(started) = start_task_in(
            &path,
            DEFAULT_PROJECT_ID,
            replacement.id,
            Some(first.id),
            restarted.execution_attempt,
            None,
        )
        .unwrap() else {
            panic!("ordinary replacement deleted task");
        };
        assert_eq!(started.id, replacement.id);
        assert_eq!(get(&path, independent.id).unwrap(), peer_before);
        assert!(
            finish_execution(
                &path,
                first.id,
                restarted.execution_attempt.unwrap(),
                true,
                "stale",
                None,
                &[],
                true
            )
            .unwrap()
            .is_none()
        );
        assert!(
            finish_execution(
                &path,
                independent.id,
                peer.execution_attempt.unwrap(),
                true,
                "peer completed",
                None,
                &[],
                true
            )
            .unwrap()
            .is_some()
        );
        assert_eq!(
            get(&path, replacement.id).unwrap().execution_state,
            ExecutionState::Running
        );
    }

    #[test]
    fn parallelism_control_is_live_and_rejects_invalid_limits_atomically() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("parallelism-control.sqlite");
        test_initialize(&path).unwrap();
        let before = crate::project_binding::project(&path, DEFAULT_PROJECT_ID).unwrap();
        for max_parallel_tasks in [0, 17] {
            assert!(matches!(
                control_parallelism_in(
                    &path,
                    DEFAULT_PROJECT_ID,
                    ProjectParallelism { max_parallel_tasks }
                ),
                Err(StoreError::Validation(_))
            ));
            assert_eq!(
                crate::project_binding::project(&path, DEFAULT_PROJECT_ID).unwrap(),
                before
            );
        }
        let task = create(&path, input("Owned")).unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        control_parallelism_in(
            &path,
            DEFAULT_PROJECT_ID,
            ProjectParallelism {
                max_parallel_tasks: 2,
            },
        )
        .unwrap();
        assert_eq!(
            crate::project_binding::project(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .max_parallel_tasks,
            2
        );
        let retained = get(&path, task.id).unwrap();
        assert_eq!(retained.execution_state, ExecutionState::Running);
        assert!(
            finish_execution(
                &path,
                task.id,
                admitted.execution_attempt.unwrap(),
                true,
                "complete",
                None,
                &[],
                false,
            )
            .unwrap()
            .is_some()
        );
        control_parallelism_in(
            &path,
            DEFAULT_PROJECT_ID,
            ProjectParallelism {
                max_parallel_tasks: 16,
            },
        )
        .unwrap();
        initialize(&path).unwrap();
        assert_eq!(
            crate::project_binding::project(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .max_parallel_tasks,
            16
        );
    }

    #[test]
    fn aliased_physical_agents_cannot_overlap_even_with_distinct_roster_ids() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("physical-owner.sqlite");
        test_initialize(&path).unwrap();
        control_parallelism_in(
            &path,
            DEFAULT_PROJECT_ID,
            ProjectParallelism {
                max_parallel_tasks: 2,
            },
        )
        .unwrap();
        let a = roster_agent(&path, DEFAULT_PROJECT_ID, "A");
        let b = roster_agent(&path, DEFAULT_PROJECT_ID, "B");
        let first = assigned_task(&path, "A1", a.id);
        let second = assigned_task(&path, "B1", b.id);
        let db = connect(&path).unwrap();
        for task in [&first, &second] {
            db.execute(
                "INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes)
                 VALUES(?1,?2,?3,?4,'[]')",
                params![DEFAULT_PROJECT_ID.to_string(), task.agent_slot(), Uuid::new_v4().to_string(),
                    serde_json::json!({"phase":"running","pane":"same-pane","tab":"same-tab",
                        "name":"Aliased","model":"provider/model","workspace":task.space_id}).to_string()],
            ).unwrap();
        }
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, first.id);
        assert!(claim_task(&path, false).unwrap().is_none());
        assert_eq!(
            preflight_start_task_in(&path, DEFAULT_PROJECT_ID, second.id)
                .unwrap()
                .unwrap()
                .id,
            first.id
        );
    }

    #[test]
    fn unfinished_connection_sources_gate_parallel_and_manual_successors() {
        use crate::routing::{
            self, BoardRef, Choice, Configuration, HumanMessageMode, Kind, SaveBody,
        };
        let directory = tempdir().unwrap();
        let path = directory.path().join("parallel-routing.sqlite");
        test_initialize(&path).unwrap();
        control_parallelism_in(
            &path,
            DEFAULT_PROJECT_ID,
            ProjectParallelism {
                max_parallel_tasks: 3,
            },
        )
        .unwrap();
        let a = roster_agent(&path, DEFAULT_PROJECT_ID, "A");
        let b = roster_agent(&path, DEFAULT_PROJECT_ID, "B");
        let c = roster_agent(&path, DEFAULT_PROJECT_ID, "C");
        let earlier = assigned_task(&path, "Earlier", a.id);
        let source = assigned_task(&path, "Source", b.id);
        let after = assigned_task(&path, "After", c.id);
        routing::save_in(
            &path,
            DEFAULT_PROJECT_ID,
            None,
            SaveBody {
                expected_revision: None,
                configuration: Configuration {
                    composition: None,
                    source: BoardRef::Task { task_id: source.id },
                    kind: Kind::Human,
                    description: "Choose next".into(),
                    model: None,
                    space_id: None,
                    human_message_mode: HumanMessageMode::Written,
                    normal_label: None,
                    options: vec![Choice {
                        id: Uuid::new_v4(),
                        target: BoardRef::Task { task_id: after.id },
                        label: "After".into(),
                        condition: None,
                    }],
                    max_traversals: 10,
                    timeout_seconds: 100,
                    code: None,
                },
                generation_id: None,
                approve_code: false,
                replay_native_tasks: false,
            },
        )
        .unwrap();
        let first = claim_task(&path, false).unwrap().unwrap();
        let second = claim_task(&path, false).unwrap().unwrap();
        assert_eq!((first.id, second.id), (earlier.id, source.id));
        assert!(claim_task(&path, false).unwrap().is_none());
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(preflight_start_task_in(&path, DEFAULT_PROJECT_ID, after.id).is_err());
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        finish_execution(
            &path,
            source.id,
            second.execution_attempt.unwrap(),
            true,
            "source",
            None,
            &[],
            true,
        )
        .unwrap();
        assert!(claim_task(&path, false).unwrap().is_none());
        finish_execution(
            &path,
            earlier.id,
            first.execution_attempt.unwrap(),
            true,
            "earlier",
            None,
            &[],
            true,
        )
        .unwrap();
        assert!(claim_task(&path, false).unwrap().is_none());
        let decision = routing::pending_plain_in(&path, DEFAULT_PROJECT_ID)
            .unwrap()
            .unwrap();
        routing::resolve_in(&path, DEFAULT_PROJECT_ID, decision.id, "normal", false).unwrap();
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, after.id);
    }

    #[test]
    fn parallel_forward_prerequisites_do_not_deadlock_the_same_owner() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("parallel-prerequisite.sqlite");
        test_initialize(&path).unwrap();
        control_parallelism_in(
            &path,
            DEFAULT_PROJECT_ID,
            ProjectParallelism {
                max_parallel_tasks: 2,
            },
        )
        .unwrap();
        let agent = roster_agent(&path, DEFAULT_PROJECT_ID, "Owner");
        let dependent = assigned_task(&path, "Earlier dependent", agent.id);
        let root = assigned_task(&path, "Later prerequisite", agent.id);
        update_in(
            &path,
            DEFAULT_PROJECT_ID,
            dependent.id,
            serde_json::from_value(
                serde_json::json!({"title":dependent.title,"prerequisite_ids":[root.id]}),
            )
            .unwrap(),
        )
        .unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id, root.id);
        assert!(claim_task(&path, false).unwrap().is_none());
        finish_execution(
            &path,
            root.id,
            admitted.execution_attempt.unwrap(),
            true,
            "prerequisite satisfied",
            None,
            &[],
            true,
        )
        .unwrap();
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, dependent.id);
    }

    #[test]
    fn human_checkpoint_tasks_require_exclusive_admission_even_with_spare_capacity() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("parallel-human.sqlite");
        test_initialize(&path).unwrap();
        control_parallelism_in(
            &path,
            DEFAULT_PROJECT_ID,
            ProjectParallelism {
                max_parallel_tasks: 3,
            },
        )
        .unwrap();
        let a = roster_agent(&path, DEFAULT_PROJECT_ID, "A");
        let b = roster_agent(&path, DEFAULT_PROJECT_ID, "B");
        let c = roster_agent(&path, DEFAULT_PROJECT_ID, "C");
        let first = assigned_task(&path, "Before", a.id);
        let human = create(
            &path,
            serde_json::from_value(serde_json::json!({
                "title":"Checkpoint","agent_id":b.id,"task_kind":"agentic_loop",
                "task_config":{"type":"agentic_loop","loop_pattern":"human_checkpoint",
                    "end_condition":"Approved","time_limit_minutes":10,"max_iterations":10}
            }))
            .unwrap(),
        )
        .unwrap();
        let after = assigned_task(&path, "After", c.id);
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id, first.id);
        assert!(preflight_start_task_in(&path, DEFAULT_PROJECT_ID, human.id).is_err());
        assert!(claim_task(&path, false).unwrap().is_none());
        finish_execution(
            &path,
            first.id,
            admitted.execution_attempt.unwrap(),
            true,
            "complete",
            None,
            &[],
            true,
        )
        .unwrap();
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, human.id);
        assert!(claim_task(&path, false).unwrap().is_none());
        assert!(preflight_start_task_in(&path, DEFAULT_PROJECT_ID, after.id).is_err());
    }

    #[test]
    fn prerequisite_graph_rejects_invalid_references_and_cycles_atomically() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("prerequisite-graph.sqlite");
        test_initialize(&path).unwrap();
        let root = create(&path, input("Root")).unwrap();
        let mut child_input = input("Child");
        child_input.prerequisite_ids = vec![root.id];
        let child = create(&path, child_input).unwrap();
        let mut leaf_input = input("Leaf");
        leaf_input.prerequisite_ids = vec![child.id];
        let leaf = create(&path, leaf_input).unwrap();
        let foreign_project = test_create_project(&path, "Foreign".into()).unwrap();
        let foreign = create_in(&path, foreign_project.id, input("Foreign prerequisite")).unwrap();
        let observation =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "prompt", true);
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation]).unwrap();
        let native = list(&path)
            .unwrap()
            .into_iter()
            .find(|task| task.native_source.is_some())
            .unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        for ids in [
            vec![root.id],
            vec![leaf.id],
            vec![foreign.id],
            vec![native.id],
            vec![Uuid::new_v4()],
            vec![child.id, child.id],
            (0..65).map(|_| Uuid::new_v4()).collect(),
        ] {
            let update = serde_json::from_value(serde_json::json!({
                "title":"Must not change", "prerequisite_ids":ids
            }))
            .unwrap();
            assert!(matches!(
                update_in(&path, DEFAULT_PROJECT_ID, root.id, update),
                Err(StoreError::Validation(_))
            ));
            assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        }
        let mut invalid = input("Unknown prerequisite");
        invalid.prerequisite_ids = vec![Uuid::new_v4()];
        assert!(matches!(
            create_many_in(
                &path,
                DEFAULT_PROJECT_ID,
                vec![input("Rolled back"), invalid]
            ),
            Err(StoreError::Validation(_))
        ));
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        let mut forged_native = native;
        forged_native.id = Uuid::new_v4();
        forged_native.prerequisite_ids = vec![root.id];
        assert!(matches!(
            insert_task(&connect(&path).unwrap(), &forged_native),
            Err(StoreError::Validation(_))
        ));
    }

    #[test]
    fn prerequisite_patch_and_duplicate_preserve_authored_edges_not_blocker_authority() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("prerequisite-patch.sqlite");
        test_initialize(&path).unwrap();
        let root = create(&path, input("Root")).unwrap();
        let mut authored = input("Dependent");
        authored.prerequisite_ids = vec![root.id];
        let dependent = create(&path, authored).unwrap();
        assert_eq!(dependent.blocked_by, vec![root.id]);
        let omitted = serde_json::from_value(serde_json::json!({"title":"Renamed"})).unwrap();
        let preserved = update(&path, dependent.id, omitted).unwrap();
        assert_eq!(preserved.prerequisite_ids, vec![root.id]);
        let null = serde_json::from_value(serde_json::json!({
            "title":"Invalid", "prerequisite_ids":null
        }))
        .unwrap();
        assert!(matches!(
            update(&path, dependent.id, null),
            Err(StoreError::Validation(_))
        ));
        assert_eq!(get(&path, dependent.id).unwrap(), preserved);
        let mut prepared = prepare_duplicate_in(&path, DEFAULT_PROJECT_ID, dependent.id).unwrap();
        prepared.blocked_by = vec![Uuid::new_v4()];
        insert_duplicate_in(&path, DEFAULT_PROJECT_ID, dependent.id, &prepared).unwrap();
        let duplicate = get(&path, prepared.id).unwrap();
        assert_eq!(duplicate.prerequisite_ids, vec![root.id]);
        assert_eq!(duplicate.blocked_by, vec![root.id]);
        let clear = serde_json::from_value(serde_json::json!({
            "title":"Independent", "prerequisite_ids":[]
        }))
        .unwrap();
        let cleared = update(&path, dependent.id, clear).unwrap();
        assert!(cleared.prerequisite_ids.is_empty());
        assert!(cleared.blocked_by.is_empty());
        initialize(&path).unwrap();
        initialize(&path).unwrap();
        assert_eq!(
            get(&path, duplicate.id).unwrap().prerequisite_ids,
            vec![root.id]
        );
        set_status(&path, root.id, Status::Done).unwrap();
        assert!(get(&path, duplicate.id).unwrap().blocked_by.is_empty());
        delete(&path, duplicate.id).unwrap();
        delete(&path, root.id).unwrap();
    }

    #[test]
    fn prerequisites_select_ready_work_and_skips_and_failures_never_satisfy_them() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("prerequisite-ready.sqlite");
        test_initialize(&path).unwrap();
        let dependent = create(&path, input("Earlier dependent")).unwrap();
        let root = create(&path, input("Later prerequisite")).unwrap();
        let unrelated = create(&path, input("Other ready work")).unwrap();
        let update = serde_json::from_value(serde_json::json!({
            "title":dependent.title, "prerequisite_ids":[root.id]
        }))
        .unwrap();
        update_in(&path, DEFAULT_PROJECT_ID, dependent.id, update).unwrap();
        // Existing/routed Doing rows must not pin the queue before actual admission.
        connect(&path)
            .unwrap()
            .execute(
                "UPDATE tasks SET status='doing' WHERE id=?1",
                [dependent.id.to_string()],
            )
            .unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id, root.id);
        assert_eq!(get(&path, dependent.id).unwrap().status, Status::Todo);
        assert_eq!(get(&path, dependent.id).unwrap().blocked_by, vec![root.id]);
        finish_execution(
            &path,
            root.id,
            admitted.execution_attempt.unwrap(),
            false,
            "",
            Some("Failed"),
            &[],
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(get(&path, dependent.id).unwrap().blocked_by, vec![root.id]);
        let db = connect(&path).unwrap();
        db.execute(
            "UPDATE tasks SET status='todo' WHERE id=?1",
            [root.id.to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO connection_queue_skips(task_id,decision_id) VALUES(?1,?2)",
            params![root.id.to_string(), Uuid::new_v4().to_string()],
        )
        .unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id, unrelated.id);
        assert_eq!(get(&path, dependent.id).unwrap().blocked_by, vec![root.id]);
        finish_execution(
            &path,
            unrelated.id,
            admitted.execution_attempt.unwrap(),
            true,
            "Complete",
            None,
            &[],
            true,
        )
        .unwrap()
        .unwrap();
        assert!(claim_task(&path, false).unwrap().is_none());
        // Explicit manual Done is satisfaction, including a previously failed/skipped task.
        set_status(&path, root.id, Status::Done).unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id, dependent.id);
        set_status(&path, root.id, Status::Todo).unwrap();
        assert!(get(&path, dependent.id).unwrap().blocked_by.is_empty());
        finish_execution(
            &path,
            dependent.id,
            admitted.execution_attempt.unwrap(),
            true,
            "Complete",
            None,
            &[],
            false,
        )
        .unwrap()
        .unwrap();
        assert!(get(&path, dependent.id).unwrap().blocked_by.is_empty());
        assert!(matches!(
            start_task_in(&path, DEFAULT_PROJECT_ID, dependent.id, None, None, None),
            Err(StoreError::Conflict(_))
        ));
    }

    #[test]
    fn blocked_manual_start_rejects_before_preemption_order_or_skip_changes() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("prerequisite-preemption.sqlite");
        test_initialize(&path).unwrap();
        let running = create(&path, input("Current owner")).unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        let root = create(&path, input("Unresolved")).unwrap();
        let mut authored = input("Selected");
        authored.prerequisite_ids = vec![root.id];
        let selected = create(&path, authored).unwrap();
        let decision = Uuid::new_v4();
        connect(&path)
            .unwrap()
            .execute(
                "INSERT INTO connection_queue_skips(task_id,decision_id) VALUES(?1,?2)",
                params![selected.id.to_string(), decision.to_string()],
            )
            .unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(matches!(
            require_prerequisites_in(&path, DEFAULT_PROJECT_ID, selected.id),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            set_status(&path, selected.id, Status::Doing),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            start_task_in(
                &path,
                DEFAULT_PROJECT_ID,
                selected.id,
                Some(running.id),
                admitted.execution_attempt,
                Some(&["Do not replace evidence".into()])
            ),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        let skip: String = connect(&path)
            .unwrap()
            .query_row(
                "SELECT decision_id FROM connection_queue_skips WHERE task_id=?1",
                [selected.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(skip, decision.to_string());
    }

    #[test]
    fn unfinished_prerequisite_is_protected_from_manual_and_afk_deletion() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("prerequisite-delete.sqlite");
        test_initialize(&path).unwrap();
        let mut human = input("Required human");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let human = create(&path, human).unwrap();
        let mut authored = input("Dependent");
        authored.prerequisite_ids = vec![human.id];
        let dependent = create(&path, authored).unwrap();
        let running = claim_task(&path, false).unwrap().unwrap();
        crate::presence::set(
            &path,
            crate::types::UserPresence {
                mode: crate::types::UserMode::Afk,
            },
        )
        .unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(matches!(
            delete_afk_owned_in(
                &path,
                DEFAULT_PROJECT_ID,
                human.id,
                running.execution_attempt.unwrap()
            ),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            require_not_prerequisite_in(&path, DEFAULT_PROJECT_ID, human.id),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            delete(&path, human.id),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        set_status(&path, human.id, Status::Todo).unwrap();
        let ready = create(&path, input("Unrelated ready work")).unwrap();
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, ready.id);
        assert_eq!(get(&path, dependent.id).unwrap().blocked_by, vec![human.id]);
        assert!(
            snapshot_in(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .afk_deletions
                .is_empty()
        );
        assert!(matches!(delete(&path, human.id), Err(StoreError::Conflict(_))));
        // Removing the whole project removes both sides of the graph together.
        delete_project(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(matches!(
            get(&path, dependent.id),
            Err(StoreError::NotFound)
        ));
        assert!(matches!(get(&path, human.id), Err(StoreError::NotFound)));
    }

    #[test]
    fn failed_done_deletions_roll_back_surviving_prerequisites_and_board_version() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("done-delete-rollback.sqlite");
        test_initialize(&path).unwrap();
        let first = create(&path, input("First Done")).unwrap();
        let last = create(&path, input("Last Done")).unwrap();
        let mut dependent = input("Survivor");
        dependent.prerequisite_ids = vec![first.id, last.id];
        create(&path, dependent).unwrap();
        for id in [first.id, last.id] {
            set_status(&path, id, Status::Done).unwrap();
        }
        connect(&path).unwrap().execute_batch(
            "CREATE TRIGGER fail_last_delete BEFORE DELETE ON tasks WHEN OLD.title='Last Done'
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        ).unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(matches!(delete(&path, last.id), Err(StoreError::Sql(_))));
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        assert!(matches!(
            cleanup_completed_in(&path, DEFAULT_PROJECT_ID, std::iter::empty(), None),
            Err(StoreError::Sql(_))
        ));
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
    }

    fn roster_agent(path: &Path, project: Uuid, name: &str) -> ManagedAgent {
        create_managed_agent_in(
            path,
            project,
            CreateManagedAgent {
                name: name.into(),
                model: "provider/model".into(),
                color: "#12abcd".into(),
            },
        )
        .unwrap()
    }

    #[test]
    fn hierarchy_ownership_requires_exact_runtime_source_without_tasks() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("hierarchy-owner.sqlite");
        test_initialize(&path).unwrap();
        let owner = roster_agent(&path, DEFAULT_PROJECT_ID, "Owner");
        let evidence = serde_json::json!({
            "phase":"running","workspace":"workspace","pane":"pane","tab":"tab","name":"Owner",
            "identity":{"endpoint":"/isolated/herdr.sock","incarnation":"original"}
        });
        connect(&path).unwrap().execute(
            "INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes)
             VALUES(?1,?2,?3,?4,'[]')",
            params![DEFAULT_PROJECT_ID.to_string(),format!("agent:{}",owner.id),Uuid::new_v4().to_string(),evidence.to_string()],
        ).unwrap();
        let hierarchy = serde_json::json!({
            "workspaces":[{"id":"workspace","name":"Workspace","endpoint":"/isolated/herdr.sock","server_incarnation":"original"}],
            "tabs":[],"panes":[],
            "agents":[{"id":"pane","pane_id":"pane","tab_id":"tab","workspace_id":"workspace","name":"Owner"}]
        });
        let mut exact = serde_json::from_value(hierarchy.clone()).unwrap();
        annotate_managed_hierarchy(&path, &mut exact).unwrap();
        assert_eq!(exact.agents[0].managed_agent_id, Some(owner.id));
        let mut restarted: crate::types::HerdrHierarchy =
            serde_json::from_value(hierarchy.clone()).unwrap();
        restarted.workspaces[0].server_incarnation = "replacement".into();
        annotate_managed_hierarchy(&path, &mut restarted).unwrap();
        assert_eq!(
            restarted.agents[0].managed_agent_id, None,
            "reused native IDs after restart are not owned"
        );
        let mut unrelated: crate::types::HerdrHierarchy =
            serde_json::from_value(hierarchy).unwrap();
        unrelated.agents[0].pane_id = "other-pane".into();
        annotate_managed_hierarchy(&path, &mut unrelated).unwrap();
        assert_eq!(
            unrelated.agents[0].managed_agent_id, None,
            "matching names never imply ownership"
        );
    }

    #[test]
    fn native_mutation_ownership_protects_shared_partial_and_moved_session_roots() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-ownership.sqlite");
        test_initialize(&path).unwrap();
        let db = connect(&path).unwrap();
        let endpoint = "/isolated/herdr.sock";
        let incarnation = "original";
        let runtime = Uuid::new_v4();
        let evidence = serde_json::json!({
            "phase":"starting_agent","workspace":"workspace","pane":"pane","tab":"tab",
            "name":"Old shared name","identity":{"endpoint":endpoint,"incarnation":incarnation},
        });
        db.execute(
            "INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes)
             VALUES(?1,'shared',?2,?3,'[]')",
            params![DEFAULT_PROJECT_ID.to_string(),runtime.to_string(),evidence.to_string()],
        ).unwrap();
        assert_eq!(
            native_owned_runtime(
                &path,
                DEFAULT_PROJECT_ID,
                endpoint,
                incarnation,
                "workspace",
                "pane",
                "tab",
                "Old shared name"
            )
            .unwrap(),
            Some(("shared".into(), runtime))
        );
        assert_eq!(
            native_owned_runtime(
                &path,
                Uuid::new_v4(),
                endpoint,
                incarnation,
                "workspace",
                "pane",
                "tab",
                "Old shared name"
            )
            .unwrap(),
            None
        );
        assert!(
            native_owned_runtime(
                &path,
                DEFAULT_PROJECT_ID,
                endpoint,
                incarnation,
                "workspace",
                "pane",
                "tab",
                "Changed name"
            )
            .is_err()
        );
        require_runtime_identity(&path, DEFAULT_PROJECT_ID, "shared", runtime).unwrap();
        assert!(
            require_runtime_identity(&path, DEFAULT_PROJECT_ID, "shared", Uuid::new_v4()).is_err()
        );
        assert!(
            native_agent_is_owned(
                &path,
                endpoint,
                incarnation,
                "workspace",
                "pane",
                "tab",
                None
            )
            .unwrap()
        );
        assert!(
            !native_agent_is_owned(
                &path,
                endpoint,
                incarnation,
                "workspace",
                "peer",
                "other-tab",
                None
            )
            .unwrap()
        );
        assert!(
            !native_agent_is_owned(
                &path,
                endpoint,
                "replacement",
                "workspace",
                "pane",
                "tab",
                None
            )
            .unwrap()
        );
        db.execute(
            "UPDATE project_managed_runtimes SET evidence=json_set(evidence,'$.phase','creating_tab','$.pane',NULL,'$.tab',NULL)",
            [],
        ).unwrap();
        assert!(
            native_agent_is_owned(
                &path,
                endpoint,
                incarnation,
                "workspace",
                "new-pane",
                "new-tab",
                None
            )
            .unwrap()
        );
        assert!(
            !native_agent_is_owned(
                &path,
                endpoint,
                incarnation,
                "other-workspace",
                "new-pane",
                "new-tab",
                None
            )
            .unwrap()
        );
        db.execute("DELETE FROM project_managed_runtimes", [])
            .unwrap();
        let instance = Uuid::new_v4();
        let session_file = "/native/sessions/managed.jsonl";
        db.execute(
            "INSERT INTO project_session_provenance(project_id,binding_revision,endpoint,incarnation,
             workspace_id,task_id,session_id,instance_id,active,slot_key)
             VALUES(?1,1,?2,?3,'workspace',?4,'session',?5,1,'shared')",
            params![DEFAULT_PROJECT_ID.to_string(),endpoint,incarnation,Uuid::new_v4().to_string(),instance.to_string()],
        ).unwrap();
        db.execute(
            "INSERT INTO question_sessions(instance_id,session_id,snapshot,heartbeat_ms,active)
             VALUES(?1,'session',?2,0,0)",
            params![
                instance.to_string(),
                serde_json::json!({"session_file":session_file}).to_string()
            ],
        )
        .unwrap();
        assert!(
            native_agent_is_owned(
                &path,
                endpoint,
                incarnation,
                "moved-workspace",
                "moved-pane",
                "moved-tab",
                Some(session_file),
            )
            .unwrap(),
            "native session provenance prevents moved managed roots bypassing pane ownership"
        );
        let mut moved: crate::types::HerdrHierarchy = serde_json::from_value(serde_json::json!({
            "workspaces":[{"id":"moved-workspace","name":"Moved","endpoint":endpoint,"server_incarnation":incarnation}],
            "tabs":[],"panes":[],
            "agents":[{"id":"moved-pane","pane_id":"moved-pane","workspace_id":"moved-workspace",
                       "tab_id":"moved-tab","name":"External name","native_mutable":true}],
        })).unwrap();
        moved.agents[0].native_session_file = Some(session_file.into());
        annotate_managed_hierarchy(&path, &mut moved).unwrap();
        assert!(!moved.agents[0].native_mutable);
        assert_eq!(moved.agents[0].managed_agent_id, None);
    }

    #[test]
    fn named_agent_pause_migrates_persists_and_is_scoped_independently_of_metadata() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agent-pause.sqlite");
        let legacy_id = Uuid::new_v4();
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE projects (
                     id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL,
                     selected INTEGER NOT NULL DEFAULT 0 CHECK(selected IN (0,1)));
                 CREATE TABLE managed_agents (
                     id TEXT PRIMARY KEY NOT NULL, project_id TEXT NOT NULL REFERENCES projects(id),
                     name TEXT NOT NULL, model TEXT NOT NULL, color TEXT NOT NULL);",
            )
            .unwrap();
            db.execute(
                "INSERT INTO projects(id,name,selected) VALUES(?1,'Legacy project',1)",
                [DEFAULT_PROJECT_ID.to_string()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO managed_agents(id,project_id,name,model,color) VALUES(?1,?2,'Legacy','provider/model','#12abcd')",
                params![legacy_id.to_string(), DEFAULT_PROJECT_ID.to_string()],
            )
            .unwrap();
        }
        test_initialize(&path).unwrap();
        let provision_pending: bool = connect(&path).unwrap().query_row(
            "SELECT provision_pending FROM managed_agents WHERE id=?1",
            [legacy_id.to_string()],
            |row| row.get(0),
        ).unwrap();
        assert!(!provision_pending, "schema migration must not relaunch legacy owners");
        assert!(
            !get_managed_agent_in(&path, DEFAULT_PROJECT_ID, legacy_id)
                .unwrap()
                .paused
        );
        let local = roster_agent(&path, DEFAULT_PROJECT_ID, "Same model");
        let other = test_create_project(&path, "Other".into()).unwrap();
        let foreign = roster_agent(&path, other.id, "Same model");
        let mut authored = input("Assigned");
        authored.agent_id = Some(legacy_id);
        let task = create(&path, authored).unwrap();
        control_managed_agent_in(
            &path,
            DEFAULT_PROJECT_ID,
            legacy_id,
            ControlManagedAgent { playing: false },
        )
        .unwrap();
        assert!(matches!(
            control_managed_agent_in(
                &path,
                other.id,
                legacy_id,
                ControlManagedAgent { playing: true },
            ),
            Err(StoreError::ManagedAgentNotFound)
        ));
        let renamed = update_managed_agent_in(
            &path,
            DEFAULT_PROJECT_ID,
            legacy_id,
            UpdateManagedAgent {
                name: "Renamed".into(),
                model: "provider/model".into(),
                color: "#fedcba".into(),
            },
        )
        .unwrap();
        assert!(renamed.paused);
        initialize(&path).unwrap();
        assert_eq!(
            get_managed_agent_in(&path, DEFAULT_PROJECT_ID, legacy_id).unwrap(),
            renamed
        );
        assert_eq!(get(&path, task.id).unwrap().assigned_agent, Some(renamed));
        assert_eq!(
            get_managed_agent_in(&path, DEFAULT_PROJECT_ID, local.id).unwrap(),
            local
        );
        assert_eq!(
            get_managed_agent_in(&path, other.id, foreign.id).unwrap(),
            foreign
        );
    }

    #[test]
    fn owner_model_policy_preserves_completed_evidence_and_pause_without_provisioning() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("owner-model.sqlite");
        test_initialize(&path).unwrap();
        let owner = roster_agent(&path, DEFAULT_PROJECT_ID, "Owner");
        let completed = assigned_task(&path, "Completed on original model", owner.id);
        let attempt = claim_task(&path, false).unwrap().unwrap();
        finish_execution(
            &path,
            completed.id,
            attempt.execution_attempt.unwrap(),
            true,
            "Original execution evidence",
            None,
            &["PastChild".into()],
            false,
        )
        .unwrap();
        let past = get(&path, completed.id).unwrap();
        let pending = assigned_task(&path, "Future work", owner.id);
        control_managed_agent_in(
            &path,
            DEFAULT_PROJECT_ID,
            owner.id,
            ControlManagedAgent { playing: false },
        )
        .unwrap();
        let changed = update_managed_agent_in(
            &path,
            DEFAULT_PROJECT_ID,
            owner.id,
            UpdateManagedAgent {
                name: owner.name.clone(),
                color: owner.color.clone(),
                model: "provider/next".into(),
            },
        )
        .unwrap();
        assert!(changed.paused);
        assert_eq!(changed.id, owner.id);
        assert_eq!(
            get(&path, pending.id).unwrap().model.as_deref(),
            Some("provider/next")
        );
        let retained = get(&path, completed.id).unwrap();
        assert_eq!(retained.model, past.model);
        assert_eq!(retained.execution_output, past.execution_output);
        assert_eq!(retained.subtasks, past.subtasks);
        let duplicate = duplicate_in(&path, DEFAULT_PROJECT_ID, completed.id).unwrap();
        assert_eq!(duplicate.model.as_deref(), Some("provider/next"));
        assert_eq!(duplicate.agent_id, Some(owner.id));
        let runtimes: u64 = connect(&path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM project_managed_runtimes", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            runtimes, 0,
            "editing a policy-only owner must not create a conversation"
        );
    }

    #[test]
    fn paused_fifo_owner_blocks_admission_and_retry_without_bypassing_or_erasing_evidence() {
        for mode in [crate::types::UserMode::Active, crate::types::UserMode::Afk] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("paused-head.sqlite");
            test_initialize(&path).unwrap();
            crate::presence::set(&path, crate::types::UserPresence { mode }).unwrap();
            let agent = roster_agent(&path, DEFAULT_PROJECT_ID, "Head owner");
            let mut authored = input("First");
            authored.agent_id = Some(agent.id);
            let first = create(&path, authored).unwrap();
            let second = create(&path, input("Unpaused successor")).unwrap();
            control_managed_agent_in(
                &path,
                DEFAULT_PROJECT_ID,
                agent.id,
                ControlManagedAgent { playing: false },
            )
            .unwrap();
            let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
            assert!(claim_task(&path, false).unwrap().is_none());
            assert!(claim_task(&path, true).unwrap().is_none());
            assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
            let other = test_create_project(&path, "Independent queue".into()).unwrap();
            let foreign = create_in(&path, other.id, input("Other project")).unwrap();
            assert_eq!(
                claim_task_in(&path, other.id, false).unwrap().unwrap().id,
                foreign.id
            );
            control_managed_agent_in(
                &path,
                DEFAULT_PROJECT_ID,
                agent.id,
                ControlManagedAgent { playing: true },
            )
            .unwrap();
            let admitted = claim_task(&path, false).unwrap().unwrap();
            assert_eq!(admitted.id, first.id);
            finish_execution(
                &path,
                first.id,
                admitted.execution_attempt.unwrap(),
                false,
                "Partial evidence",
                Some("Retry required"),
                &["Completed step".into()],
                false,
            )
            .unwrap()
            .unwrap();
            control_managed_agent_in(
                &path,
                DEFAULT_PROJECT_ID,
                agent.id,
                ControlManagedAgent { playing: false },
            )
            .unwrap();
            let failed = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
            assert!(claim_task(&path, true).unwrap().is_none());
            assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), failed);
            control_managed_agent_in(
                &path,
                DEFAULT_PROJECT_ID,
                agent.id,
                ControlManagedAgent { playing: true },
            )
            .unwrap();
            assert!(claim_task(&path, false).unwrap().is_none());
            let retry = claim_task(&path, true).unwrap().unwrap();
            assert_eq!(retry.id, first.id);
            assert_ne!(retry.execution_attempt, admitted.execution_attempt);
            assert_eq!(get(&path, second.id).unwrap().status, Status::Todo);
            assert!(
                finish_execution(
                    &path,
                    first.id,
                    admitted.execution_attempt.unwrap(),
                    true,
                    "Stale result",
                    None,
                    &[],
                    true,
                )
                .unwrap()
                .is_none()
            );
            assert_eq!(
                get(&path, first.id).unwrap().execution_state,
                ExecutionState::Running
            );
        }
    }

    #[test]
    fn paused_manual_target_rejects_before_preemption_order_and_skip_mutation() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("paused-preemption.sqlite");
        test_initialize(&path).unwrap();
        let previous = create(&path, input("Running predecessor")).unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        let agent = roster_agent(&path, DEFAULT_PROJECT_ID, "Selected owner");
        let mut authored = input("Selected");
        authored.agent_id = Some(agent.id);
        let selected = create(&path, authored).unwrap();
        control_managed_agent_in(
            &path,
            DEFAULT_PROJECT_ID,
            agent.id,
            ControlManagedAgent { playing: false },
        )
        .unwrap();
        let decision = Uuid::new_v4();
        connect(&path)
            .unwrap()
            .execute(
                "INSERT INTO connection_queue_skips(task_id,decision_id) VALUES(?1,?2)",
                params![selected.id.to_string(), decision.to_string()],
            )
            .unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(matches!(
            set_status(&path, selected.id, Status::Doing),
            Err(StoreError::ManagedAgentConflict(_))
        ));
        assert!(matches!(
            start_task_in(
                &path,
                DEFAULT_PROJECT_ID,
                selected.id,
                Some(previous.id),
                admitted.execution_attempt,
                Some(&["Must not replace evidence".into()]),
            ),
            Err(StoreError::ManagedAgentConflict(_))
        ));
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        let skip: String = connect(&path)
            .unwrap()
            .query_row(
                "SELECT decision_id FROM connection_queue_skips WHERE task_id=?1",
                [selected.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(skip, decision.to_string());
        control_managed_agent_in(
            &path,
            DEFAULT_PROJECT_ID,
            agent.id,
            ControlManagedAgent { playing: true },
        )
        .unwrap();
        let TaskStatusResult::Task(started) = start_task_in(
            &path,
            DEFAULT_PROJECT_ID,
            selected.id,
            Some(previous.id),
            admitted.execution_attempt,
            Some(&["Captured interruption".into()]),
        )
        .unwrap() else {
            panic!("managed task was deleted");
        };
        assert_eq!(started.id, selected.id);
        assert_eq!(started.execution_state, ExecutionState::Running);
        assert_eq!(get(&path, previous.id).unwrap().status, Status::Todo);
        assert!(
            finish_execution(
                &path,
                previous.id,
                admitted.execution_attempt.unwrap(),
                true,
                "Obsolete predecessor",
                None,
                &[],
                true,
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn named_agents_preserve_distinct_identity_and_exact_models_after_restart() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agents.sqlite");
        test_initialize(&path).unwrap();
        let first = roster_agent(&path, DEFAULT_PROJECT_ID, "First");
        let second = roster_agent(&path, DEFAULT_PROJECT_ID, "Second");
        let mut a = input("A");
        a.agent_id = Some(first.id);
        let mut b = input("B");
        b.agent_id = Some(second.id);
        let a = create(&path, a).unwrap();
        let b = create(&path, b).unwrap();
        assert_eq!(a.model.as_deref(), Some("provider/model"));
        assert_ne!(a.agent_slot(), b.agent_slot());
        assert!(!other_agent_references(&path, &a).unwrap());
        let duplicate = duplicate_in(&path, DEFAULT_PROJECT_ID, a.id).unwrap();
        assert_eq!(duplicate.agent_id, a.agent_id);
        assert!(other_agent_references(&path, &a).unwrap());
        update_managed_agent_in(
            &path,
            DEFAULT_PROJECT_ID,
            first.id,
            UpdateManagedAgent {
                name: "Renamed".into(),
                model: first.model.clone(),
                color: "#fedcba".into(),
            },
        )
        .unwrap();
        initialize(&path).unwrap();
        let restored = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        let restored_a = restored.tasks.iter().find(|task| task.id == a.id).unwrap();
        let assigned = restored_a.assigned_agent.as_ref().unwrap();
        assert_eq!(assigned.id, first.id);
        assert_eq!(assigned.name, "Renamed");
        assert_eq!(assigned.color, "#fedcba");
        assert_eq!(restored_a.agent_slot(), a.agent_slot());
        assert_eq!(
            restored
                .managed_agents
                .iter()
                .map(|agent| agent.id)
                .collect::<Vec<_>>(),
            vec![first.id, second.id]
        );
        let mut isolated = restored_a.clone();
        isolated.context_spaces.push(ContextSpaceReference {
            id: Uuid::new_v4(),
            ordinal: 1,
            numeral: "I".into(),
            name: "Private".into(),
        });
        assert_ne!(isolated.agent_slot(), restored_a.agent_slot());
        assert_ne!(isolated.agent_slot(), duplicate.agent_slot());
    }

    #[test]
    fn invalid_assignments_reject_without_mutating_tasks_or_order() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agents.sqlite");
        test_initialize(&path).unwrap();
        let other = test_create_project(&path, "Other".into()).unwrap();
        let local = roster_agent(&path, DEFAULT_PROJECT_ID, "Local");
        let foreign = roster_agent(&path, other.id, "Foreign");
        let mut authored = input("Assigned");
        authored.agent_id = Some(local.id);
        let task = create(&path, authored).unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        for (id, model, kind) in [
            (Uuid::new_v4(), None, TaskKind::Standard),
            (foreign.id, None, TaskKind::Standard),
            (
                local.id,
                Some("provider/conflict".into()),
                TaskKind::Standard,
            ),
            (local.id, None, TaskKind::PromptUserToCompleteTask),
        ] {
            let mut invalid = input("Invalid");
            invalid.agent_id = Some(id);
            invalid.model = model;
            invalid.task_kind = kind;
            assert!(
                create_many_snapshot_in(
                    &path,
                    DEFAULT_PROJECT_ID,
                    vec![input("Must roll back"), invalid]
                )
                .is_err()
            );
            assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        }
        let conflicting: UpdateTask = serde_json::from_value(serde_json::json!({
            "title":"Must not change", "model":"provider/conflict"
        }))
        .unwrap();
        assert!(update(&path, task.id, conflicting).is_err());
        assert_eq!(get(&path, task.id).unwrap(), task);
        let clear: UpdateTask = serde_json::from_value(serde_json::json!({
            "title":"Shared", "agent_id":null
        }))
        .unwrap();
        let shared = update(&path, task.id, clear).unwrap();
        assert_eq!(shared.agent_id, None);
        assert_eq!(shared.assigned_agent, None);
        assert_eq!(shared.model, task.model);
        let mut forged = shared.clone();
        forged.assigned_agent = Some(foreign);
        resolve_managed_agent_in(&path, &mut forged).unwrap();
        assert_eq!(forged.assigned_agent, None);
        forged.agent_id = Some(local.id);
        forged.native_source = Some(
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "prompt", false).source,
        );
        assert!(resolve_managed_agent_in(&path, &mut forged).is_err());
    }

    #[test]
    fn roster_deletion_preserves_references_and_prevents_revival_after_runtime_cleanup() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("agents.sqlite");
        test_initialize(&path).unwrap();
        let agent = roster_agent(&path, DEFAULT_PROJECT_ID, "Retained");
        let mut authored = input("Task");
        authored.agent_id = Some(agent.id);
        let task = create(&path, authored).unwrap();
        let db = connect(&path).unwrap();
        let definition = serde_json::json!({"nodes":[{"operation":{"type":"task","task":{"agent_id":agent.id}}}]});
        let workflow = Uuid::new_v4();
        db.execute("INSERT INTO workflow_definitions(id,revision,definition,project_id) VALUES(?1,1,?2,?3)",
            params![workflow.to_string(), definition.to_string(), DEFAULT_PROJECT_ID.to_string()]).unwrap();
        let run = Uuid::new_v4();
        db.execute("INSERT INTO workflow_runs(id,workflow_id,revision,status,snapshot,project_id) VALUES(?1,?2,1,'completed',?3,?4)",
            params![run.to_string(), workflow.to_string(), serde_json::json!({"definition":definition}).to_string(), DEFAULT_PROJECT_ID.to_string()]).unwrap();
        db.execute("INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes) VALUES(?1,?2,?3,'{}','[]')",
            params![DEFAULT_PROJECT_ID.to_string(), format!("agent:{}:task:{}", agent.id, Uuid::new_v4()), Uuid::new_v4().to_string()]).unwrap();
        assert!(delete_managed_agent_in(&path, DEFAULT_PROJECT_ID, agent.id).is_err());
        db.execute("DELETE FROM project_managed_runtimes", [])
            .unwrap();
        delete_managed_agent_in(&path, DEFAULT_PROJECT_ID, agent.id).unwrap();
        assert!(
            list_managed_agents_in(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .agents
                .is_empty()
        );
        assert!(matches!(
            get_managed_agent_in(&path, DEFAULT_PROJECT_ID, agent.id),
            Err(StoreError::ManagedAgentNotFound)
        ));
        let retained = get(&path, task.id).unwrap();
        assert_eq!(retained.agent_id, Some(agent.id));
        assert!(retained.assigned_agent.unwrap().paused);
        assert_eq!(
            db.query_row(
                "SELECT definition FROM workflow_definitions WHERE id=?1",
                [workflow.to_string()],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            definition.to_string()
        );
        assert_eq!(
            db.query_row(
                "SELECT snapshot FROM workflow_runs WHERE id=?1",
                [run.to_string()],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            serde_json::json!({"definition":definition}).to_string()
        );
        assert!(
            control_managed_agent_in(
                &path,
                DEFAULT_PROJECT_ID,
                agent.id,
                ControlManagedAgent { playing: true }
            )
            .is_err()
        );
        assert!(claim_task(&path, true).unwrap().is_none());
    }

    #[test]
    fn native_owner_deletion_retains_results_without_roster_resurrection() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-owner-delete.sqlite");
        test_initialize(&path).unwrap();
        let mut observation =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "prompt", true);
        observation.execution_output = Some("Historical result".into());
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation.clone()]).unwrap();
        let before = list(&path).unwrap().remove(0);
        let source = &observation.source;
        delete_native_agent_projection(
            &path,
            DEFAULT_PROJECT_ID,
            &source.endpoint,
            source.workspace_durable_id,
            &source.agent_id,
            &source.tab_id,
            Some(&source.session_file),
        )
        .unwrap();
        let deleted = get(&path, before.id).unwrap();
        assert!(deleted.native_source.as_ref().unwrap().agent_deleted);
        assert_eq!(deleted.execution_output, before.execution_output);
        // The tombstone is a read-side overlay, not a journal change. Polling
        // the identical prompt must not rewrite its potentially large payload.
        let db = connect(&path).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_redundant_projection BEFORE UPDATE OF native_source_json ON tasks
             BEGIN SELECT RAISE(ABORT, 'unchanged projection was rewritten'); END;",
        ).unwrap();
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation.clone()]).unwrap();
        assert!(
            get(&path, before.id)
                .unwrap()
                .native_source
                .unwrap()
                .agent_deleted
        );
        observation.source.session_file = "/disposable/different-session.jsonl".into();
        observation.source.session_id = "different-session".into();
        observation.source.prompt_id = "different-prompt".into();
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation]).unwrap();
        assert!(
            list(&path)
                .unwrap()
                .iter()
                .any(|task| task
                    .native_source
                    .as_ref()
                    .is_some_and(
                        |source| source.session_id == "different-session" && !source.agent_deleted
                    ))
        );
    }

    #[test]
    fn loop_progress_survives_outcomes_but_new_attempts_and_duplicates_reset() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("loop.sqlite3");
        test_initialize(&path).unwrap();
        let task = create(
            &path,
            serde_json::from_value(serde_json::json!({
                "title":"Loop", "model":"provider/model", "task_kind":"agentic_loop",
                "task_config":{"type":"agentic_loop","loop_pattern":"autonomous",
                    "end_condition":"Verified","time_limit_minutes":10,"max_iterations":10}
            }))
            .unwrap(),
        )
        .unwrap();
        let claimed = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(claimed.id, task.id);
        assert_eq!(claimed.loop_progress, None);
        let limited = LoopProgress {
            iteration: 7,
            elapsed_ms: 42_000,
        };
        save_loop_progress(
            &path,
            task.project_id,
            task.id,
            claimed.execution_attempt.unwrap(),
            limited,
        )
        .unwrap();
        let retried = retry_execution(
            &path,
            task.id,
            claimed.execution_attempt.unwrap(),
            "Iteration limit",
        )
        .unwrap();
        assert_eq!(retried.loop_progress, Some(limited));
        assert_eq!(
            duplicate_in(&path, task.project_id, task.id)
                .unwrap()
                .loop_progress,
            None
        );
        let claimed = claim_task(&path, true).unwrap().unwrap();
        assert_eq!(claimed.id, task.id);
        assert_eq!(claimed.loop_progress, None);

        let interrupted = LoopProgress {
            iteration: 1,
            elapsed_ms: 3_000,
        };
        save_loop_progress(
            &path,
            task.project_id,
            task.id,
            claimed.execution_attempt.unwrap(),
            interrupted,
        )
        .unwrap();
        interrupt_all_running(&path, "Restarted").unwrap();
        initialize(&path).unwrap();
        assert_eq!(
            get(&path, task.id).unwrap().loop_progress,
            Some(interrupted)
        );
        crate::project_binding::test_authorize(&path, task.project_id).unwrap();
        let claimed = claim_task(&path, true).unwrap().unwrap();
        assert_eq!(claimed.loop_progress, None);
        let cancelled = LoopProgress {
            iteration: 2,
            elapsed_ms: 4_000,
        };
        save_loop_progress(
            &path,
            task.project_id,
            task.id,
            claimed.execution_attempt.unwrap(),
            cancelled,
        )
        .unwrap();
        cancel_execution(
            &path,
            task.id,
            claimed.execution_attempt.unwrap(),
            "Cancelled",
        )
        .unwrap();
        assert_eq!(get(&path, task.id).unwrap().loop_progress, Some(cancelled));
        let claimed = claim_task(&path, true).unwrap().unwrap();
        assert_eq!(claimed.loop_progress, None);

        let completed = LoopProgress {
            iteration: 3,
            elapsed_ms: 5_000,
        };
        save_loop_progress(
            &path,
            task.project_id,
            task.id,
            claimed.execution_attempt.unwrap(),
            completed,
        )
        .unwrap();
        let finished = finish_execution(
            &path,
            task.id,
            claimed.execution_attempt.unwrap(),
            true,
            "Verified",
            None,
            &[],
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(finished.loop_progress, Some(completed));
        assert_eq!(finished.execution_state, ExecutionState::Succeeded);
        let standard = create(&path, input("Standard")).unwrap();
        set_status(&path, standard.id, Status::Doing).unwrap();
        let standard = claim_task(&path, false).unwrap().unwrap();
        assert!(
            !save_loop_progress(
                &path,
                standard.project_id,
                standard.id,
                standard.execution_attempt.unwrap(),
                completed
            )
            .unwrap()
        );
        assert_eq!(get(&path, standard.id).unwrap().loop_progress, None);
        let config = serde_json::json!({
            "type":"agentic_loop","loop_pattern":"autonomous",
            "end_condition":"Verified","time_limit_minutes":10,"max_iterations":2
        });
        let edited = update(
            &path,
            task.id,
            serde_json::from_value(serde_json::json!({
                "title":"Changed bounds", "task_config":config
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(edited.loop_progress, Some(completed));
        let converted = update(
            &path,
            task.id,
            serde_json::from_value(serde_json::json!({
                "title":"Standard now", "task_kind":"standard", "task_config":null
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(converted.loop_progress, None);
        let fresh_loop = update(
            &path,
            task.id,
            serde_json::from_value(serde_json::json!({
                "title":"Loop again", "task_kind":"agentic_loop", "task_config":config
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(fresh_loop.loop_progress, None);
    }

    #[test]
    fn images_persist_duplicate_and_patch_atomically() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("images.sqlite3");
        test_initialize(&path).unwrap();
        let images = serde_json::json!([
            {"type":"image","data":"AQID","mimeType":"image/png"},
            {"type":"image","data":"BA==","mimeType":"image/webp"}
        ]);
        let task = create(
            &path,
            serde_json::from_value(serde_json::json!({
                "title":"Attached", "model":"provider/model", "images":images
            }))
            .unwrap(),
        )
        .unwrap();
        test_initialize(&path).unwrap();
        assert_eq!(get(&path, task.id).unwrap().images, task.images);
        let copy = duplicate_in(&path, DEFAULT_PROJECT_ID, task.id).unwrap();
        assert_eq!(copy.images, task.images);
        let preserved = update(
            &path,
            task.id,
            serde_json::from_value(serde_json::json!({
                "title":"Renamed"
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(preserved.images, task.images);
        for invalid in [
            serde_json::Value::Null,
            serde_json::json!([{"type":"image","data":"not base64","mimeType":"image/png"}]),
        ] {
            let patch: UpdateTask = serde_json::from_value(serde_json::json!({
                "title":"Must not apply", "images":invalid
            }))
            .unwrap();
            assert!(preview_update_in(&path, DEFAULT_PROJECT_ID, task.id, patch.clone()).is_err());
            assert!(update(&path, task.id, patch).is_err());
            assert_eq!(get(&path, task.id).unwrap(), preserved);
        }
        let clear: UpdateTask = serde_json::from_value(serde_json::json!({
            "title":"Cleared", "images":[]
        }))
        .unwrap();
        assert!(
            preview_update_in(&path, DEFAULT_PROJECT_ID, task.id, clear.clone())
                .unwrap()
                .images
                .is_empty()
        );
        assert!(update(&path, task.id, clear).unwrap().images.is_empty());
        assert_eq!(get(&path, copy.id).unwrap().images, task.images);
    }

    #[test]
    fn native_input_precedes_pending_work_and_retains_steering_chronology() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-placement.sqlite3");
        test_initialize(&path).unwrap();
        let done = create(&path, input("Completed")).unwrap();
        set_status(&path, done.id, Status::Done).unwrap();
        let pending = create(&path, input("Pending")).unwrap();
        let later = create(&path, input("Later")).unwrap();
        let mut prompt =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "prompt", true);
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[prompt.clone()]).unwrap();
        let first = list(&path).unwrap();
        let native = first
            .iter()
            .find(|task| task.native_source.is_some())
            .unwrap()
            .id;
        assert_eq!(
            first.iter().map(|task| task.id).collect::<Vec<_>>(),
            [done.id, native, pending.id, later.id]
        );
        let mut steering =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "steering", true);
        steering.source.steering = true;
        steering.title = "OMP Steering - Nov 4, 14:32".into();
        steering.source.parent_prompt_id = Some("prompt".into());
        upsert_native_observations(
            &path,
            DEFAULT_PROJECT_ID,
            &[prompt.clone(), steering.clone()],
        )
        .unwrap();
        let second = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        let steer = second.tasks[2].id;
        assert_eq!(
            second.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
            [done.id, native, steer, pending.id, later.id]
        );
        assert!(matches!(
            reorder_in(
                &path,
                DEFAULT_PROJECT_ID,
                ReorderTasks {
                    expected_version: second.ordering_version - 1,
                    task_ids: second.tasks.iter().map(|task| task.id).collect(),
                }
            ),
            Err(StoreError::OrderingConflict)
        ));
        let reordered = reorder_in(
            &path,
            DEFAULT_PROJECT_ID,
            ReorderTasks {
                expected_version: second.ordering_version,
                task_ids: vec![done.id, native, steer, later.id, pending.id],
            },
        )
        .unwrap();
        assert_eq!(reordered.tasks[1].id, native);
        assert_eq!(reordered.tasks[2].id, steer);
        prompt.status = Status::Done;
        prompt.execution_state = ExecutionState::Succeeded;
        steering.status = Status::Done;
        steering.execution_state = ExecutionState::Succeeded;
        upsert_native_observations(
            &path,
            DEFAULT_PROJECT_ID,
            &[prompt.clone(), steering.clone()],
        )
        .unwrap();
        set_status(&path, later.id, Status::Done).unwrap();
        let next = test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "next", true);
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[prompt, steering, next]).unwrap();
        let final_snapshot = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            final_snapshot.tasks[..4]
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            [done.id, native, steer, later.id]
        );
        assert_eq!(
            final_snapshot.tasks[4]
                .native_source
                .as_ref()
                .unwrap()
                .prompt_id,
            "next"
        );
        assert_eq!(final_snapshot.tasks[5].id, pending.id);
        initialize(&path).unwrap();
        assert_eq!(
            snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(),
            final_snapshot
        );
        crate::project_binding::test_authorize(&path, DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, pending.id);
    }

    #[test]
    fn managed_steering_follows_its_corroborated_parent_without_claiming_execution() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("managed-steering-placement.sqlite3");
        test_initialize(&path).unwrap();
        let pending = create(&path, input("Queued before selected parent")).unwrap();
        let parent = create(&path, input("Selected managed parent")).unwrap();
        set_status(&path, parent.id, Status::Doing).unwrap();
        let done = create(&path, input("Completed history")).unwrap();
        set_status(&path, done.id, Status::Done).unwrap();
        let mut managed =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "managed-parent", true);
        managed.managed = true;
        managed.description = Some(format!(
            "[Trackr managed run {} task {}]\n\nManaged request",
            Uuid::new_v4(),
            parent.id,
        ));
        let mut steer =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "steer", true);
        steer.source.steering = true;
        steer.source.parent_prompt_id = Some("managed-parent".into());
        steer.title = "OMP Steering - Nov 4, 14:32".into();
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[managed.clone(), steer.clone()])
            .unwrap();
        let first = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            first.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
            [parent.id, done.id, first.tasks[2].id, pending.id]
        );
        assert_eq!(
            first.tasks[2]
                .native_source
                .as_ref()
                .unwrap()
                .parent_prompt_id
                .as_deref(),
            Some("managed-parent")
        );
        assert_eq!(get(&path, parent.id).unwrap(), {
            let mut expected = parent;
            expected.status = Status::Doing;
            expected
        });
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[managed, steer]).unwrap();
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), first);
    }

    #[test]
    fn disabled_observation_keeps_history_without_creating_or_backfilling_tasks() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("optional-native.sqlite3");
        test_initialize(&path).unwrap();
        let mut retained =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "retained", true);
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[retained.clone()]).unwrap();
        let original = list(&path).unwrap().remove(0);
        retained.publish = false;
        retained.execution_output = Some("Existing history still updates".into());
        let mut disabled =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "disabled", true);
        disabled.publish = false;
        upsert_native_observations(
            &path,
            DEFAULT_PROJECT_ID,
            &[retained.clone(), disabled.clone()],
        )
        .unwrap();
        let rows = list(&path).unwrap();
        assert_eq!(
            rows.iter().map(|task| task.id).collect::<Vec<_>>(),
            vec![original.id]
        );
        assert_eq!(rows[0].execution_output, retained.execution_output);
        initialize(&path).unwrap();
        crate::project_binding::test_authorize(&path, DEFAULT_PROJECT_ID).unwrap();
        let refreshed =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "retained", true);
        retained.server_incarnation = refreshed.server_incarnation.clone();
        retained.binding_revision = refreshed.binding_revision;
        disabled.server_incarnation = refreshed.server_incarnation;
        disabled.binding_revision = refreshed.binding_revision;
        retained.publish = true;
        disabled.publish = true;
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[retained, disabled]).unwrap();
        assert_eq!(
            list(&path)
                .unwrap()
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![original.id]
        );
        let next =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "after-enable", true);
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[next]).unwrap();
        assert!(list(&path).unwrap().iter().any(|task| {
            task.native_source
                .as_ref()
                .is_some_and(|source| source.prompt_id == "after-enable")
        }));
    }

    #[test]
    fn corroborated_managed_prompts_stay_ignored_after_evidence_disappears() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-managed-ledger.sqlite3");
        test_initialize(&path).unwrap();
        let managed = create(&path, input("Managed execution")).unwrap();
        let mut observations = vec![
            test_native_observation(
                &path,
                DEFAULT_PROJECT_ID,
                "session",
                "real user prompt",
                true,
            ),
            test_native_observation(
                &path,
                DEFAULT_PROJECT_ID,
                "session",
                "verified managed prompt",
                true,
            ),
        ];
        observations[1].managed = true;
        observations[0].source.steering = true;
        observations[0].source.parent_prompt_id = Some("verified managed prompt".into());
        observations[0].title = "OMP Steering - Nov 4, 14:32".into();
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &observations).unwrap();
        let genuine = list(&path)
            .unwrap()
            .into_iter()
            .find(|task| task.native_source.is_some())
            .unwrap();
        assert_eq!(
            genuine.native_source.as_ref().unwrap().prompt_id,
            "real user prompt"
        );
        assert!(genuine.native_source.as_ref().unwrap().steering);
        assert_eq!(
            genuine
                .native_source
                .as_ref()
                .unwrap()
                .parent_prompt_id
                .as_deref(),
            Some("verified managed prompt")
        );
        observations.push(test_native_observation(
            &path,
            DEFAULT_PROJECT_ID,
            "session",
            "unverified prompt",
            false,
        ));
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &observations).unwrap();
        assert_eq!(list(&path).unwrap().len(), 3);
        observations[2].managed = true;
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &observations).unwrap();
        assert_eq!(list(&path).unwrap(), vec![genuine.clone(), managed.clone()]);
        initialize(&path).unwrap();
        crate::project_binding::test_authorize(&path, DEFAULT_PROJECT_ID).unwrap();
        for observation in &mut observations {
            observation.managed = false;
        }
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &observations).unwrap();
        assert_eq!(list(&path).unwrap(), vec![genuine, managed]);
    }

    #[test]
    fn native_bootstrap_ledger_survives_restart_without_backfilling_history() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-bootstrap.sqlite3");
        test_initialize(&path).unwrap();
        let mut observations = vec![
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "old", false),
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "current", true),
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "steering", true),
        ];
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &observations).unwrap();
        let first = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            first
                .tasks
                .iter()
                .map(|task| task.native_source.as_ref().unwrap().prompt_id.as_str())
                .collect::<Vec<_>>(),
            ["current", "steering"]
        );
        assert_eq!(first.default_model, None);
        assert!(
            first
                .tasks
                .iter()
                .all(|task| !task.owns_agent() && task.agent_binding.is_none())
        );
        initialize(&path).unwrap();
        crate::project_binding::test_authorize(&path, DEFAULT_PROJECT_ID).unwrap();
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &observations).unwrap();
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), first);
        let mut ignored =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "old", true);
        ignored.execution_state = ExecutionState::Succeeded;
        ignored.status = Status::Done;
        observations[0] = ignored;
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &observations).unwrap();
        observations.push(test_native_observation(
            &path,
            DEFAULT_PROJECT_ID,
            "session",
            "later",
            false,
        ));
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &observations).unwrap();
        let updated = list(&path).unwrap();
        assert_eq!(
            updated
                .iter()
                .map(|task| task.native_source.as_ref().unwrap().prompt_id.as_str())
                .collect::<Vec<_>>(),
            ["current", "steering", "later"]
        );
        assert_eq!(updated[..2], first.tasks);
        observations.retain(|observation| observation.source.prompt_id != "current");
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &observations).unwrap();
        let removed = get(&path, first.tasks[0].id).unwrap();
        assert_eq!(
            removed.native_source.unwrap().activity,
            NativeTaskActivity::Offline
        );
        assert_eq!(removed.execution_state, ExecutionState::Idle);
        assert_eq!(removed.status, Status::Doing);
    }

    #[test]
    fn initialization_repairs_only_failed_native_cards_without_reordering() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-failed.sqlite3");
        test_initialize(&path).unwrap();
        let managed = create(&path, input("Retryable managed task")).unwrap();
        connect(&path).unwrap().execute(
            "UPDATE tasks SET status='doing',execution_state='failed',execution_error='retry me' WHERE id=?1",
            [managed.id.to_string()],
        ).unwrap();
        for (prompt, activity, state) in [
            ("abort", NativeTaskActivity::Idle, ExecutionState::Failed),
            ("lost", NativeTaskActivity::Offline, ExecutionState::Failed),
            ("working", NativeTaskActivity::Working, ExecutionState::Running),
            ("blocked", NativeTaskActivity::Blocked, ExecutionState::Idle),
            ("unknown", NativeTaskActivity::Offline, ExecutionState::Idle),
            ("success", NativeTaskActivity::Idle, ExecutionState::Succeeded),
        ] {
            let mut row = test_native_observation(&path, DEFAULT_PROJECT_ID, prompt, prompt, true);
            row.source.activity = activity;
            row.execution_state = state;
            if state == ExecutionState::Failed {
                row.execution_error = Some(format!("Exact error for {prompt}\n"));
            } else if state == ExecutionState::Succeeded {
                row.status = Status::Done;
                row.execution_output = Some("Success".into());
            }
            upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[row]).unwrap();
        }
        let mut expected = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        let mut repaired = 0;
        for task in &mut expected.tasks {
            if task.native_source.as_ref().is_some_and(|source| {
                matches!(source.prompt_id.as_str(), "abort" | "lost")
            }) {
                task.status = Status::Done;
                repaired += 1;
            }
        }
        assert_eq!(repaired, 2);
        for _ in 0..2 {
            initialize(&path).unwrap();
            assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), expected);
        }
    }

    #[test]
    fn native_doing_rows_never_compete_with_managed_execution_or_recovery() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-queue.sqlite3");
        test_initialize(&path).unwrap();
        upsert_native_observations(
            &path,
            DEFAULT_PROJECT_ID,
            &[
                test_native_observation(&path, DEFAULT_PROJECT_ID, "session-a", "native-a", true),
                test_native_observation(&path, DEFAULT_PROJECT_ID, "session-b", "native-b", true),
            ],
        )
        .unwrap();
        let native = list(&path).unwrap();
        let mut managed = input("Managed");
        managed.model = Some("managed/model".into());
        let managed = create(&path, managed).unwrap();
        let next = create(&path, input("Next")).unwrap();
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, managed.id);
        assert_eq!(
            snapshot_in(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .default_model,
            managed.model
        );
        interrupt_all_running(&path, "restart").unwrap();
        assert_eq!(list(&path).unwrap()[..2], native);
        let admitted = claim_task(&path, true).unwrap().unwrap();
        assert_eq!(admitted.id, managed.id);
        finish_execution(
            &path,
            managed.id,
            admitted.execution_attempt.unwrap(),
            true,
            "managed output",
            None,
            &[],
            true,
        )
        .unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id, next.id);
        finish_execution(
            &path,
            next.id,
            admitted.execution_attempt.unwrap(),
            true,
            "next output",
            None,
            &[],
            true,
        )
        .unwrap();
        assert!(claim_task(&path, false).unwrap().is_none());
        assert_eq!(list(&path).unwrap()[..2], native);
        initialize(&path).unwrap();
        assert_eq!(list(&path).unwrap()[..2], native);
    }

    #[test]
    fn deleting_native_observation_survives_reconciliation_and_restart() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-delete.sqlite3");
        test_initialize(&path).unwrap();
        let managed = create(&path, input("Managed work")).unwrap();
        let observation =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "one", true);
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation.clone()]).unwrap();
        let observed = list(&path)
            .unwrap()
            .into_iter()
            .find(|task| task.native_source.is_some())
            .unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID)
            .unwrap()
            .ordering_version;
        delete(&path, observed.id).unwrap();
        assert_eq!(list(&path).unwrap(), vec![managed.clone()]);
        assert!(
            snapshot_in(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .ordering_version
                > before
        );
        initialize(&path).unwrap();
        crate::project_binding::test_authorize(&path, DEFAULT_PROJECT_ID).unwrap();
        let mut completed =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "one", true);
        completed.status = Status::Done;
        completed.execution_state = ExecutionState::Succeeded;
        completed.execution_output = Some("Native work continued".into());
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[completed.clone()]).unwrap();
        assert_eq!(list(&path).unwrap(), vec![managed.clone()]);
        let mut next = test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "two", true);
        next.description = observation.description;
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[completed, next]).unwrap();
        let tasks = list(&path).unwrap();
        assert_eq!(tasks[1], managed);
        assert_eq!(tasks.len(), 2);
        assert_ne!(tasks[0].id, observed.id);
        assert_eq!(tasks[0].native_source.as_ref().unwrap().prompt_id, "two");
    }

    #[test]
    fn failed_native_deletion_rolls_back_suppression_with_the_task() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-delete-rollback.sqlite3");
        test_initialize(&path).unwrap();
        let mut observation =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "one", true);
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation.clone()]).unwrap();
        let observed = list(&path).unwrap().remove(0);
        connect(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_native_delete BEFORE DELETE ON tasks
             BEGIN SELECT RAISE(ABORT,'injected delete failure'); END;",
            )
            .unwrap();
        assert!(delete(&path, observed.id).is_err());
        observation.status = Status::Done;
        observation.execution_state = ExecutionState::Succeeded;
        observation.execution_output = Some("Still observed".into());
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation]).unwrap();
        assert_eq!(
            get(&path, observed.id).unwrap().execution_output.as_deref(),
            Some("Still observed")
        );
    }
    #[test]
    fn native_duplicate_snapshots_verbatim_prompt_without_session_state() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-replay.sqlite3");
        test_initialize(&path).unwrap();
        let mut observation =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "prompt", true);
        observation.description = Some(format!("\n  {}\n\t", "Exact saved prompt\n".repeat(400)));
        observation.images = serde_json::from_value(serde_json::json!([
            {"type":"image","data":"AQID","mimeType":"image/png"}
        ]))
        .unwrap();
        observation.model = Some("openai-codex/gpt-5.6-luna".into());
        observation.execution_output = Some("Original live output".into());
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation.clone()]).unwrap();
        let original = list(&path).unwrap().remove(0);
        let prepared = prepare_duplicate_in(&path, DEFAULT_PROJECT_ID, original.id).unwrap();
        // Synchronization may advance the observation during provisioning.
        // The copy must retain the prompt/model that were actually provisioned.
        observation.description = Some("Later persisted text".into());
        observation.model = Some("native/changed".into());
        observation.images.clear();
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation]).unwrap();
        let refreshed = get(&path, original.id).unwrap();
        insert_duplicate_in(&path, DEFAULT_PROJECT_ID, original.id, &prepared).unwrap();
        let copy = get(&path, prepared.id).unwrap();
        assert_eq!(copy.description, original.description);
        assert_eq!(copy.images, original.images);
        assert!(refreshed.images.is_empty());
        assert_eq!(copy.model, original.model);
        assert_eq!(copy.task_kind, TaskKind::Standard);
        assert_eq!(copy.task_config, None);
        assert_eq!(copy.status, Status::Todo);
        assert_eq!(copy.execution_state, ExecutionState::Idle);
        assert_eq!(copy.execution_output, None);
        assert_eq!(copy.execution_error, None);
        assert!(copy.native_source.is_none() && copy.agent_binding.is_none());
        assert!(copy.context_spaces.is_empty() && copy.subtasks.is_empty());
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, copy.id);
        assert_eq!(get(&path, original.id).unwrap(), refreshed);
    }

    #[test]
    fn native_replay_rejects_missing_prompt_or_model_without_mutation() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-replay-incomplete.sqlite3");
        test_initialize(&path).unwrap();
        for (description, model) in [
            (None, Some("native/model")),
            // Legacy image-only observations did not capture attachment bytes.
            (Some(""), Some("native/model")),
            (Some(" \n\t "), Some("native/model")),
            (Some("Saved user prompt"), None),
            (Some("Saved user prompt"), Some(" \t ")),
        ] {
            let mut observation =
                test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "prompt", true);
            observation.description = description.map(str::to_owned);
            observation.model = model.map(str::to_owned);
            upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation]).unwrap();
            let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
            let original = &before.tasks[0];
            assert!(matches!(
                duplicate_in(&path, DEFAULT_PROJECT_ID, original.id),
                Err(StoreError::Conflict(_))
            ));
            assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        }
    }

    #[test]
    fn native_image_only_prompt_replays_captured_attachments() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-image-replay.sqlite3");
        test_initialize(&path).unwrap();
        let mut observation =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "prompt", true);
        observation.description = Some(String::new());
        observation.images = serde_json::from_value(serde_json::json!([
            {"type":"image","data":"AQID","mimeType":"image/png"}
        ]))
        .unwrap();
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation]).unwrap();
        let native = list(&path).unwrap().remove(0);
        let replay = duplicate_in(&path, DEFAULT_PROJECT_ID, native.id).unwrap();
        assert_eq!(replay.description, native.description);
        assert_eq!(replay.images, native.images);
        assert!(replay.owns_agent());
    }

    #[test]
    fn native_mutations_are_rejected_and_observed_positions_cannot_be_reordered() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-readonly.sqlite3");
        test_initialize(&path).unwrap();
        upsert_native_observations(
            &path,
            DEFAULT_PROJECT_ID,
            &[
                test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "one", true),
                test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "two", true),
            ],
        )
        .unwrap();
        let native = list(&path).unwrap();
        let id = native[0].id;
        assert!(set_status(&path, id, Status::Doing).is_err());
        assert!(
            update(
                &path,
                id,
                serde_json::from_str(r#"{"title":"Edited"}"#).unwrap()
            )
            .is_err()
        );
        assert!(
            assign_context_space_in(
                &path,
                DEFAULT_PROJECT_ID,
                id,
                AssignContextSpace {
                    context_space_id: Uuid::new_v4()
                }
            )
            .is_err()
        );
        assert!(unassign_context_space_in(&path, DEFAULT_PROJECT_ID, id, Uuid::new_v4()).is_err());
        assert!(start_task_in(&path, DEFAULT_PROJECT_ID, id, None, None, None).is_err());
        assert!(
            finish_execution(
                &path,
                id,
                Uuid::new_v4(),
                true,
                "not native evidence",
                None,
                &[],
                true
            )
            .is_err()
        );
        assert!(retry_execution(&path, id, Uuid::new_v4(), "retry").is_err());
        assert!(cancel_execution(&path, id, Uuid::new_v4(), "cancel").is_err());
        assert_eq!(list(&path).unwrap(), native);
        let a = create(&path, input("a")).unwrap();
        let b = create(&path, input("b")).unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        let reordered = reorder_in(
            &path,
            DEFAULT_PROJECT_ID,
            ReorderTasks {
                expected_version: before.ordering_version,
                task_ids: vec![native[0].id, native[1].id, b.id, a.id],
            },
        )
        .unwrap();
        for task_ids in [
            vec![b.id, a.id, native[1].id, native[0].id],
            vec![native[0].id, b.id, a.id, native[1].id],
        ] {
            assert!(
                reorder_in(
                    &path,
                    DEFAULT_PROJECT_ID,
                    ReorderTasks {
                        expected_version: reordered.ordering_version,
                        task_ids,
                    }
                )
                .is_err()
            );
        }
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), reordered);
    }

    #[test]
    fn native_observation_commit_rechecks_binding_and_offline_is_not_failure() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("native-binding.sqlite3");
        test_initialize(&path).unwrap();
        let mut observation =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "one", true);
        observation.binding_revision += 1;
        assert!(upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation]).is_err());
        assert!(list(&path).unwrap().is_empty());
        let observation =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "one", true);
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation]).unwrap();
        let native = list(&path).unwrap().remove(0);
        mark_native_observations_offline(&path, &[], "Native source disconnected", &[]).unwrap();
        let offline = get(&path, native.id).unwrap();
        assert_eq!(offline.status, Status::Doing);
        assert_eq!(offline.execution_state, ExecutionState::Idle);
        assert_eq!(offline.execution_error, None);
        assert_eq!(
            offline.native_source.unwrap().activity,
            NativeTaskActivity::Offline
        );
        let observation =
            test_native_observation(&path, DEFAULT_PROJECT_ID, "session", "one", true);
        upsert_native_observations(&path, DEFAULT_PROJECT_ID, &[observation]).unwrap();
        assert_eq!(get(&path, native.id).unwrap(), native);
        delete_project(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(projects(&path).unwrap().0.is_empty());
    }

    #[test]
    fn model_default_tracks_creation_not_display_order_and_respects_project() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("defaults.sqlite3");
        test_initialize(&path).unwrap();
        let mut first = input("First");
        first.model = Some("provider/luna".into());
        let first = create(&path, first).unwrap();
        let mut second = input("Second");
        second.model = Some("provider/astra".into());
        let second = create(&path, second).unwrap();
        let snapshot = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        let reordered = reorder_in(
            &path,
            DEFAULT_PROJECT_ID,
            ReorderTasks {
                expected_version: snapshot.ordering_version,
                task_ids: vec![second.id, first.id],
            },
        )
        .unwrap();
        assert_eq!(reordered.default_model.as_deref(), Some("provider/astra"));
        let prepared = prepare_task_in(&path, DEFAULT_PROJECT_ID, input("Inherited")).unwrap();
        assert_eq!(prepared.model, second.model);
        assert!(matches!(get(&path, prepared.id), Err(StoreError::NotFound)));
        let other = test_create_project(&path, "Other workspace".into()).unwrap();
        assert!(matches!(
            prepare_task_in(&path, other.id, input("No default")),
            Err(StoreError::Validation(_))
        ));
    }

    #[test]
    fn preferred_defaults_never_retarget_saved_explicit_edited_or_duplicated_tasks() {
        for (selected, preferred) in [
            ("openai-codex/gpt-5.6-luna", "openai-codex/gpt-6-luna"),
            ("openai-codex/gpt-5.6-sol", "openai-codex/gpt-6.1-sol"),
            ("openai-codex/gpt-6-sol", "openai-codex/gpt-6.1-sol"),
            ("openai-codex/gpt-5.6-terra", "openai-codex/gpt-6.1-terra"),
            ("openai-codex/gpt-6-terra", "openai-codex/gpt-6.1-terra"),
            ("openai-codex/gpt-6-astra", "openai-codex/gpt-6-astra"),
            ("other/gpt-5.6-luna", "other/gpt-5.6-luna"),
            ("openai-codex/another-model", "openai-codex/another-model"),
        ] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("preferred.sqlite3");
            test_initialize(&path).unwrap();
            assert!(prepare_task_in(&path, DEFAULT_PROJECT_ID, input("First")).is_err());
            let mut explicit = input("Explicit");
            explicit.model = Some(selected.into());
            let saved = prepare_task_in(&path, DEFAULT_PROJECT_ID, explicit.clone()).unwrap();
            insert_prepared_in(&path, &[saved.clone()]).unwrap();
            assert_eq!(
                get(&path, saved.id).unwrap().model.as_deref(),
                Some(selected)
            );
            let snapshot = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
            assert_eq!(snapshot.default_model.as_deref(), Some(preferred));
            for inherited in [
                input("Omitted"),
                serde_json::from_str(r#"{"title":"Null","model":null}"#).unwrap(),
            ] {
                let prepared = prepare_task_in(&path, DEFAULT_PROJECT_ID, inherited).unwrap();
                assert_eq!(prepared.model, snapshot.default_model);
            }
            assert_eq!(
                prepare_task_in(&path, DEFAULT_PROJECT_ID, explicit)
                    .unwrap()
                    .model,
                saved.model
            );
            let edited = update(
                &path,
                saved.id,
                serde_json::from_str(r#"{"title":"Edited"}"#).unwrap(),
            )
            .unwrap();
            assert_eq!(edited.model, saved.model);
            let copied = duplicate_in(&path, DEFAULT_PROJECT_ID, saved.id).unwrap();
            assert_eq!(copied.model, saved.model);
            let snapshot = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
            let reordered = reorder_in(
                &path,
                DEFAULT_PROJECT_ID,
                ReorderTasks {
                    expected_version: snapshot.ordering_version,
                    task_ids: vec![copied.id, saved.id],
                },
            )
            .unwrap();
            assert_eq!(reordered.default_model.as_deref(), Some(preferred));
            let mut human = input("Human");
            human.task_kind = TaskKind::PromptUserToCompleteTask;
            assert_eq!(
                prepare_task_in(&path, DEFAULT_PROJECT_ID, human)
                    .unwrap()
                    .model,
                None
            );
        }
    }

    #[test]
    fn agent_references_require_exact_model_project_and_context_boundary() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("references.sqlite3");
        test_initialize(&path).unwrap();
        let mut selected = input("First");
        selected.model = Some("provider/model".into());
        let first = create(&path, selected.clone()).unwrap();
        let second = create(&path, selected.clone()).unwrap();
        assert!(other_agent_references(&path, &first).unwrap());
        delete(&path, second.id).unwrap();
        selected.model = Some("other-provider/model".into());
        create(&path, selected.clone()).unwrap();
        assert!(!other_agent_references(&path, &first).unwrap());
        let other = test_create_project(&path, "Other project".into()).unwrap();
        selected.model = first.model.clone();
        create_in(&path, other.id, selected).unwrap();
        assert!(!other_agent_references(&path, &first).unwrap());
        let mut isolated = first.clone();
        isolated
            .context_spaces
            .push(crate::types::ContextSpaceReference {
                id: Uuid::new_v4(),
                ordinal: 1,
                numeral: "I".into(),
                name: "Private".into(),
            });
        assert_ne!(isolated.agent_slot(), first.agent_slot());
        let mut another = isolated.clone();
        another.id = Uuid::new_v4();
        assert_ne!(isolated.agent_slot(), another.agent_slot());
    }

    fn todo_input(title: &str) -> CreateTask {
        serde_json::from_value(serde_json::json!({
            "title": title,
            "model": "provider/supervisor",
            "task_kind": "standard",
            "task_config": {
                "type": "todo_list",
                "phases": [{"id":Uuid::new_v4(),"title":"Configured work","items":[
                    {"id":Uuid::new_v4(),"content":"Inspect","execution":{"instructions":"Inspect","agent":"scout","model":"provider/fast"}},
                    {"id":Uuid::new_v4(),"content":"Implement","execution":{"instructions":"Implement","agent":"task","model":"provider/strong"}}
                ]}]
            }
        }))
        .unwrap()
    }

    #[test]
    fn afk_claim_preserves_unowned_running_and_unretried_failed_humans() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("afk-unowned.sqlite3");
        test_initialize(&path).unwrap();
        let mut human = input("Unowned human activation");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let human = create(&path, human).unwrap();
        let running = claim_task(&path, false).unwrap().unwrap();
        crate::presence::set(
            &path,
            crate::types::UserPresence {
                mode: crate::types::UserMode::Afk,
            },
        )
        .unwrap();
        assert!(claim_task(&path, false).unwrap().is_none());
        assert!(claim_task(&path, true).unwrap().is_none());
        assert_eq!(
            get(&path, human.id).unwrap(),
            Task {
                execution_attempt: None,
                ..running.clone()
            }
        );
        assert!(
            snapshot_in(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .afk_deletions
                .is_empty()
        );
        let failed = finish_execution(
            &path,
            human.id,
            running.execution_attempt.unwrap(),
            false,
            "",
            Some("Critical failure"),
            &[],
            false,
        )
        .unwrap()
        .unwrap();
        assert!(claim_task(&path, false).unwrap().is_none());
        assert_eq!(get(&path, human.id).unwrap(), failed);
        assert!(
            snapshot_in(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .afk_deletions
                .is_empty()
        );
        assert!(claim_task(&path, true).unwrap().is_none());
        assert!(matches!(get(&path, human.id), Err(StoreError::NotFound)));
        assert_eq!(
            snapshot_in(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .afk_deletions[0]
                .task
                .id,
            human.id
        );
    }

    #[test]
    fn afk_deletion_events_are_sanitized_positioned_project_scoped_and_expire() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("afk-events.sqlite3");
        test_initialize(&path).unwrap();
        let removed_gap = create(&path, input("Earlier removed task")).unwrap();
        let done = create(&path, input("Retained completed task")).unwrap();
        set_status(&path, done.id, Status::Done).unwrap();
        let mut human = input("Private title");
        human.description = Some("Private description".into());
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let human = create(&path, human).unwrap();
        connect(&path).unwrap().execute(
            "UPDATE tasks SET subtasks_json='[\"Private subtask\"]',execution_output='Private output',
             execution_error='Private error' WHERE id=?1",
            [human.id.to_string()],
        ).unwrap();
        delete(&path, removed_gap.id).unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        let other = test_create_project(&path, "Other project".into()).unwrap();
        crate::presence::set(
            &path,
            crate::types::UserPresence {
                mode: crate::types::UserMode::Afk,
            },
        )
        .unwrap();
        assert!(claim_task(&path, false).unwrap().is_none());
        let snapshot = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            snapshot
                .tasks
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![done.id]
        );
        assert_eq!(snapshot.ordering_version, before.ordering_version + 1);
        assert_eq!(snapshot.afk_deletions.len(), 1);
        let event = &snapshot.afk_deletions[0];
        assert_eq!((event.task.id, event.position), (human.id, 1));
        assert_eq!(event.task.title, "Task deleted due to User being AFK!");
        assert!(event.task.description.is_none());
        assert!(event.task.subtasks.is_empty());
        assert!(event.task.execution_output.is_none());
        assert!(event.task.execution_error.is_none());
        assert!(
            snapshot_in(&path, other.id)
                .unwrap()
                .afk_deletions
                .is_empty()
        );
        test_initialize(&path).unwrap();
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), snapshot);
        connect(&path)
            .unwrap()
            .execute(
                "UPDATE afk_task_deletions SET deleted_at_ms=?1",
                [afk_deletion_time_ms() - AFK_DELETION_RETENTION_MS - 1],
            )
            .unwrap();
        let expired = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(expired.afk_deletions.is_empty());
        assert_eq!(expired.tasks, snapshot.tasks);
        assert_eq!(expired.ordering_version, snapshot.ordering_version);
        let count: u64 = connect(&path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM afk_task_deletions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn afk_deletion_and_question_cancellation_roll_back_when_event_cannot_commit() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("afk-atomic.sqlite3");
        test_initialize(&path).unwrap();
        let mut human = input("Reserved human question");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let human = create(&path, human).unwrap();
        let running = claim_task(&path, false).unwrap().unwrap();
        let question = crate::questions::list(&path)
            .unwrap()
            .questions
            .pop()
            .unwrap();
        crate::questions::reserve(
            &path,
            question.id,
            &crate::questions::QuestionAnswer::PromptUserToCompleteTask {
                outcome: crate::types::HumanOutcome::Finished,
                response: Some("Reserved, not accepted".into()),
            },
        )
        .unwrap();
        crate::presence::set(
            &path,
            crate::types::UserPresence {
                mode: crate::types::UserMode::Afk,
            },
        )
        .unwrap();
        let db = connect(&path).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_afk_event BEFORE INSERT ON afk_task_deletions
             BEGIN SELECT RAISE(ABORT, 'event storage unavailable'); END;",
        )
        .unwrap();
        assert!(
            delete_afk_owned_in(
                &path,
                DEFAULT_PROJECT_ID,
                human.id,
                running.execution_attempt.unwrap()
            )
            .is_err()
        );
        assert_eq!(
            get(&path, human.id).unwrap(),
            Task {
                execution_attempt: None,
                ..running.clone()
            }
        );
        assert_eq!(
            crate::questions::get(&path, question.id).unwrap().status,
            crate::questions::QuestionStatus::Pending
        );
        assert!(
            snapshot_in(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .afk_deletions
                .is_empty()
        );
        db.execute_batch("DROP TRIGGER reject_afk_event").unwrap();
        let deleted = delete_afk_owned_in(
            &path,
            DEFAULT_PROJECT_ID,
            human.id,
            running.execution_attempt.unwrap(),
        )
        .unwrap();
        assert_eq!(
            snapshot_in(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .afk_deletions,
            vec![deleted]
        );
        let cancelled = crate::questions::get(&path, question.id).unwrap();
        assert_eq!(
            cancelled.status,
            crate::questions::QuestionStatus::Cancelled
        );
        assert!(cancelled.answer.is_none());
        assert!(matches!(get(&path, human.id), Err(StoreError::NotFound)));
    }

    #[test]
    fn explicit_start_order_survives_restart_and_preempts_only_its_project() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("start.sqlite3");
        test_initialize(&path).unwrap();
        let earlier = create(&path, input("Earlier Todo")).unwrap();
        let previous = create(&path, input("Previous behind Todo")).unwrap();
        let done = create(&path, input("Done")).unwrap();
        let selected = create(&path, input("Selected")).unwrap();
        set_status(&path, done.id, Status::Done).unwrap();
        set_status(&path, previous.id, Status::Doing).unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        let other = test_create_project(&path, "Other".into()).unwrap();
        let foreign = create_in(&path, other.id, input("Foreign active")).unwrap();
        claim_task_in(&path, other.id, false).unwrap().unwrap();
        let foreign_before = snapshot_in(&path, other.id).unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();

        let TaskStatusResult::Task(started) = start_task_in(
            &path,
            DEFAULT_PROJECT_ID,
            selected.id,
            Some(previous.id),
            admitted.execution_attempt,
            Some(&["Captured before interruption".into()]),
        )
        .unwrap() else {
            panic!("standard task was deleted")
        };
        assert_eq!(started.execution_state, ExecutionState::Running);
        let after = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            after.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
            vec![selected.id, previous.id, earlier.id, done.id]
        );
        assert!(after.ordering_version > before.ordering_version);
        assert_eq!(
            get(&path, previous.id).unwrap().execution_state,
            ExecutionState::Idle
        );
        assert_eq!(get(&path, previous.id).unwrap().status, Status::Todo);
        assert_eq!(
            get(&path, previous.id).unwrap().subtasks,
            vec!["Captured before interruption"]
        );
        assert_eq!(snapshot_in(&path, other.id).unwrap(), foreign_before);
        assert_eq!(
            get_in(&path, other.id, foreign.id).unwrap().status,
            Status::Doing
        );

        test_initialize(&path).unwrap();
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), after);
        interrupt_running(&path, "restart interruption").unwrap();
        let admitted = claim_task(&path, true).unwrap().unwrap();
        assert_eq!(admitted.id, selected.id);
        finish_execution(
            &path,
            selected.id,
            admitted.execution_attempt.unwrap(),
            true,
            "selected complete",
            None,
            &[],
            true,
        )
        .unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id, previous.id);
        finish_execution(
            &path,
            previous.id,
            admitted.execution_attempt.unwrap(),
            true,
            "previous complete",
            None,
            &[],
            true,
        )
        .unwrap();
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, earlier.id);
        assert_eq!(snapshot_in(&path, other.id).unwrap(), foreign_before);
    }

    #[test]
    fn explicit_start_rejects_stale_ownership_and_rolls_back_failed_order_writes() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("atomic-start.sqlite3");
        test_initialize(&path).unwrap();
        let previous = create(&path, input("Previous")).unwrap();
        let selected = create(&path, input("Selected")).unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(matches!(
            start_task_in(&path, DEFAULT_PROJECT_ID, selected.id, None, None, None),
            Err(StoreError::DoingConflict)
        ));
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        connect(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_order BEFORE UPDATE OF ordering_position ON tasks
             BEGIN SELECT RAISE(ABORT, 'cannot persist order'); END;",
            )
            .unwrap();
        assert!(matches!(
            start_task_in(
                &path,
                DEFAULT_PROJECT_ID,
                selected.id,
                Some(previous.id),
                admitted.execution_attempt,
                None
            ),
            Err(StoreError::Sql(_))
        ));
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
    }

    #[test]
    fn reordered_insertion_persists_and_drives_claim_and_completion() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("order.sqlite3");
        test_initialize(&path).unwrap();
        let first = create(&path, input("First")).unwrap();
        let second = create(&path, input("Second")).unwrap();
        let third = create(&path, input("Third")).unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        let reordered = reorder_in(
            &path,
            DEFAULT_PROJECT_ID,
            ReorderTasks {
                expected_version: before.ordering_version,
                task_ids: vec![third.id, first.id, second.id],
            },
        )
        .unwrap();
        assert_eq!(
            reordered.tasks,
            vec![third.clone(), first.clone(), second.clone()]
        );
        assert!(reordered.ordering_version > before.ordering_version);
        test_initialize(&path).unwrap();
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), reordered);
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id, third.id);
        finish_execution(
            &path,
            third.id,
            admitted.execution_attempt.unwrap(),
            true,
            "third complete",
            None,
            &[],
            true,
        )
        .unwrap();
        assert_eq!(get(&path, first.id).unwrap().status, Status::Doing);
        let current = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        let moved = reorder_in(
            &path,
            DEFAULT_PROJECT_ID,
            ReorderTasks {
                expected_version: current.ordering_version,
                task_ids: vec![first.id, second.id, third.id],
            },
        )
        .unwrap();
        assert_eq!(
            moved.tasks,
            vec![
                current.tasks[1].clone(),
                current.tasks[2].clone(),
                current.tasks[0].clone(),
            ]
        );
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id, first.id);
        finish_execution(
            &path,
            first.id,
            admitted.execution_attempt.unwrap(),
            true,
            "first complete",
            None,
            &[],
            true,
        )
        .unwrap();
        assert_eq!(get(&path, second.id).unwrap().status, Status::Doing);
    }

    #[test]
    fn stale_invalid_and_foreign_orders_do_not_partially_mutate_either_project() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("order.sqlite3");
        test_initialize(&path).unwrap();
        let first = create(&path, input("First")).unwrap();
        let second = create(&path, input("Second")).unwrap();
        let other = test_create_project(&path, "Other".into()).unwrap();
        let foreign = create_in(&path, other.id, input("Private")).unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        let foreign_before = snapshot_in(&path, other.id).unwrap();
        for task_ids in [
            vec![second.id],
            vec![second.id, second.id],
            vec![second.id, foreign.id],
            vec![second.id, Uuid::new_v4()],
        ] {
            assert!(matches!(
                reorder_in(
                    &path,
                    DEFAULT_PROJECT_ID,
                    ReorderTasks {
                        expected_version: before.ordering_version,
                        task_ids,
                    }
                ),
                Err(StoreError::Validation(_))
            ));
            assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
            assert_eq!(snapshot_in(&path, other.id).unwrap(), foreign_before);
        }
        assert!(matches!(
            duplicate_in(&path, DEFAULT_PROJECT_ID, foreign.id),
            Err(StoreError::NotFound)
        ));
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), before);
        let stale = ReorderTasks {
            expected_version: before.ordering_version,
            task_ids: vec![second.id, first.id],
        };
        let created = create(&path, input("Added")).unwrap();
        let after_create = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(matches!(
            reorder_in(&path, DEFAULT_PROJECT_ID, stale.clone()),
            Err(StoreError::OrderingConflict)
        ));
        assert_eq!(
            snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(),
            after_create
        );
        delete(&path, created.id).unwrap();
        let after_delete = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(after_delete.ordering_version > after_create.ordering_version);
        assert!(matches!(
            reorder_in(&path, DEFAULT_PROJECT_ID, stale),
            Err(StoreError::OrderingConflict)
        ));
        assert_eq!(
            snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(),
            after_delete
        );
        let duplicated = duplicate_in(&path, DEFAULT_PROJECT_ID, first.id).unwrap();
        let after_duplicate = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(after_duplicate.tasks, vec![first, duplicated, second]);
        assert!(matches!(
            reorder_in(
                &path,
                DEFAULT_PROJECT_ID,
                ReorderTasks {
                    expected_version: after_delete.ordering_version,
                    task_ids: after_duplicate.tasks.iter().map(|task| task.id).collect(),
                }
            ),
            Err(StoreError::OrderingConflict)
        ));
        assert_eq!(
            snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(),
            after_duplicate
        );
        assert_eq!(snapshot_in(&path, other.id).unwrap(), foreign_before);
    }

    #[test]
    fn competing_reorders_have_one_atomic_winner() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("order.sqlite3");
        test_initialize(&path).unwrap();
        let tasks = create_many(&path, vec![input("A"), input("B"), input("C")]).unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let handles: Vec<_> = [
            vec![tasks[2].id, tasks[0].id, tasks[1].id],
            vec![tasks[1].id, tasks[2].id, tasks[0].id],
        ]
        .into_iter()
        .map(|task_ids| {
            let path = path.clone();
            let barrier = barrier.clone();
            let expected_version = before.ordering_version;
            thread::spawn(move || {
                barrier.wait();
                reorder_in(
                    &path,
                    DEFAULT_PROJECT_ID,
                    ReorderTasks {
                        expected_version,
                        task_ids,
                    },
                )
            })
        })
        .collect();
        barrier.wait();
        let mut winner = None;
        let mut conflicts = 0;
        for handle in handles {
            match handle.join().unwrap() {
                Ok(snapshot) => {
                    assert!(winner.replace(snapshot).is_none());
                }
                Err(StoreError::OrderingConflict) => conflicts += 1,
                Err(error) => panic!("unexpected order error: {error}"),
            }
        }
        assert_eq!(conflicts, 1);
        assert_eq!(
            snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(),
            winner.unwrap()
        );
    }

    #[test]
    fn duplicates_keep_configuration_and_context_but_never_execution_state() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("duplicate.sqlite3");
        test_initialize(&path).unwrap();
        let context = create_context_space(
            &path,
            CreateContextSpace {
                name: "Shared".into(),
                file_path: directory
                    .path()
                    .join("context.txt")
                    .to_string_lossy()
                    .into_owned(),
                text: Some("Durable shared context".into()),
            },
        )
        .unwrap();
        let loop_task: CreateTask = serde_json::from_value(serde_json::json!({
            "title":"Loop", "task_kind":"agentic_loop",
            "task_config":{"type":"agentic_loop","loop_pattern":"autonomous",
                "end_condition":"Verified", "time_limit_minutes":10,"max_iterations":3}
        }))
        .unwrap();
        let mut human = input("Human");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let mut dialog = input("Dialog");
        dialog.task_kind = TaskKind::AskUser;
        dialog.task_config = Some(TaskConfig::AskUser {
            tab_id: "tab".into(),
            agent_id: "agent".into(),
            agent_name: "Reviewer".into(),
        });
        for mut request in [
            input("Standard"),
            todo_input("Todo"),
            loop_task,
            human,
            dialog,
        ] {
            request.description = Some("Keep instructions".into());
            request.model = Some("provider/model".into());
            request.space_id = Some("workspace".into());
            request.space_name = Some("Workspace".into());
            let source = create(&path, request).unwrap();
            if source.task_kind != TaskKind::AskUser {
                assign_context_space_in(
                    &path,
                    DEFAULT_PROJECT_ID,
                    source.id,
                    AssignContextSpace {
                        context_space_id: context.id,
                    },
                )
                .unwrap();
            }
            set_status(&path, source.id, Status::Doing).unwrap();
            let admitted = claim_task(&path, false).unwrap().unwrap();
            let active = get(&path, source.id).unwrap();
            let duplicate = duplicate_in(&path, DEFAULT_PROJECT_ID, source.id).unwrap();
            assert_ne!(duplicate.id, source.id);
            let mut expected = active.clone();
            expected.id = duplicate.id;
            expected.status = Status::Todo;
            expected.execution_state = ExecutionState::Idle;
            if let (
                Some(TaskConfig::TodoList { phases: old }),
                Some(TaskConfig::TodoList { phases: new }),
            ) = (&mut expected.task_config, &duplicate.task_config)
            {
                for (old, new) in old.iter_mut().zip(new) {
                    assert_ne!(old.id, new.id);
                    old.id = new.id;
                    for (old, new) in old.items.iter_mut().zip(&new.items) {
                        assert_ne!(old.id, new.id);
                        old.id = new.id;
                    }
                }
            }
            assert_eq!(duplicate, expected);
            assert_eq!(get(&path, source.id).unwrap(), active);
            assert_eq!(
                execution_context_spaces_in(&path, DEFAULT_PROJECT_ID, duplicate.id).unwrap(),
                if source.task_kind == TaskKind::AskUser {
                    Vec::new()
                } else {
                    vec![context.clone()]
                }
            );
            finish_execution(
                &path,
                source.id,
                admitted.execution_attempt.unwrap(),
                true,
                "Original evidence",
                None,
                &["Completed step".into()],
                false,
            )
            .unwrap();
            let done = get(&path, source.id).unwrap();
            let completed_duplicate = duplicate_in(&path, DEFAULT_PROJECT_ID, source.id).unwrap();
            expected.id = completed_duplicate.id;
            if let (
                Some(TaskConfig::TodoList { phases: old }),
                Some(TaskConfig::TodoList { phases: new }),
            ) = (&mut expected.task_config, &completed_duplicate.task_config)
            {
                for (old, new) in old.iter_mut().zip(new) {
                    assert_ne!(old.id, new.id);
                    old.id = new.id;
                    for (old, new) in old.items.iter_mut().zip(&new.items) {
                        assert_ne!(old.id, new.id);
                        old.id = new.id;
                    }
                }
            }
            assert_eq!(completed_duplicate, expected);
            assert_eq!(get(&path, source.id).unwrap(), done);
            assert_eq!(done.subtasks, vec!["Completed step"]);
            delete(&path, duplicate.id).unwrap();
            delete(&path, completed_duplicate.id).unwrap();
        }
    }

    #[test]
    fn duplicate_position_follows_source_status_and_scoped_doing_task() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("duplicate.sqlite3");
        test_initialize(&path).unwrap();
        let done = create(&path, input("Done")).unwrap();
        set_status(&path, done.id, Status::Done).unwrap();
        let todo = create(&path, input("Todo")).unwrap();
        let doing = create(&path, input("Doing")).unwrap();
        set_status(&path, doing.id, Status::Doing).unwrap();
        let copy = duplicate_in(&path, DEFAULT_PROJECT_ID, done.id).unwrap();
        assert_eq!(
            list(&path)
                .unwrap()
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![done.id, todo.id, doing.id, copy.id]
        );
        delete(&path, copy.id).unwrap();
        let todo_copy = duplicate_in(&path, DEFAULT_PROJECT_ID, todo.id).unwrap();
        assert_eq!(
            list(&path)
                .unwrap()
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![done.id, todo.id, todo_copy.id, doing.id]
        );
        delete(&path, todo_copy.id).unwrap();
        set_status(&path, doing.id, Status::Done).unwrap();
        let other = test_create_project(&path, "Other".into()).unwrap();
        let foreign = create_in(&path, other.id, input("Other Doing")).unwrap();
        set_status_in(&path, other.id, foreign.id, Status::Doing).unwrap();
        let copy = duplicate_in(&path, DEFAULT_PROJECT_ID, done.id).unwrap();
        assert_eq!(
            list(&path)
                .unwrap()
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![done.id, copy.id, todo.id, doing.id]
        );
        delete(&path, copy.id).unwrap();
        set_status(&path, todo.id, Status::Done).unwrap();
        let copy = duplicate_in(&path, DEFAULT_PROJECT_ID, done.id).unwrap();
        assert_eq!(
            list(&path)
                .unwrap()
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![done.id, todo.id, doing.id, copy.id]
        );
        assert_eq!(
            get_in(&path, other.id, foreign.id).unwrap().status,
            Status::Doing
        );
    }

    #[test]
    fn legacy_rowid_order_migrates_once_without_rewriting_identity() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("legacy.sqlite3");
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let connection = connect(&path).unwrap();
        connection.execute_batch(
            "CREATE TABLE tasks(id TEXT PRIMARY KEY NOT NULL,title TEXT NOT NULL,description TEXT,status TEXT NOT NULL);",
        ).unwrap();
        connection.execute("INSERT INTO tasks(rowid,id,title,status) VALUES(9,?1,'First','done'),(42,?2,'Second','todo')",
            params![first.to_string(), second.to_string()]).unwrap();
        test_initialize(&path).unwrap();
        let before = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(before.tasks.iter().all(|task| task.images.is_empty()));
        assert_eq!(
            before.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
            vec![first, second]
        );
        let reordered = reorder_in(
            &path,
            DEFAULT_PROJECT_ID,
            ReorderTasks {
                expected_version: before.ordering_version,
                task_ids: vec![second, first],
            },
        )
        .unwrap();
        test_initialize(&path).unwrap();
        assert_eq!(snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap(), reordered);
        let rowids = connection
            .prepare("SELECT rowid FROM tasks ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rowids, vec![9, 42]);
    }

    #[test]
    fn tasks_are_persisted_in_creation_order() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let first = create(
            &path,
            CreateTask {
                trigger_mode: Default::default(),
                prerequisite_ids: Vec::new(),
                agent_id: None,
                title: "First".into(),
                description: None,
                images: Vec::new(),
                model: None,
                space_id: None,
                space_name: None,
                task_kind: TaskKind::Standard,
                task_config: None,
            },
        )
        .unwrap();
        let second = create(
            &path,
            CreateTask {
                trigger_mode: Default::default(),
                prerequisite_ids: Vec::new(),
                agent_id: None,
                title: "Second".into(),
                description: None,
                images: Vec::new(),
                model: None,
                space_id: None,
                space_name: None,
                task_kind: TaskKind::Standard,
                task_config: None,
            },
        )
        .unwrap();
        assert_eq!(
            list(&path)
                .unwrap()
                .into_iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![first.id, second.id]
        );
    }

    #[test]
    fn update_preview_preserves_omitted_model_and_rejects_null_before_mutation() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("update-model.sqlite3");
        test_initialize(&path).unwrap();
        let mut selected = input("Original");
        selected.model = Some("provider/model".into());
        let task = create(&path, selected).unwrap();
        let omitted = preview_update_in(
            &path,
            DEFAULT_PROJECT_ID,
            task.id,
            serde_json::from_str(r#"{"title":"Edited"}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(omitted.model, task.model);
        assert!(matches!(
            preview_update_in(
                &path,
                DEFAULT_PROJECT_ID,
                task.id,
                serde_json::from_str(r#"{"title":"Edited","model":null}"#).unwrap()
            ),
            Err(StoreError::Validation(_))
        ));
        assert_eq!(get(&path, task.id).unwrap(), task);
        let human = preview_update_in(
            &path,
            DEFAULT_PROJECT_ID,
            task.id,
            serde_json::from_str(
                r#"{"title":"Human","model":null,"task_kind":"prompt_user_to_complete_task"}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(!human.owns_agent());
        assert_eq!(human.model, None);
    }

    #[test]
    fn update_inherits_project_authority_and_preserves_omitted_model() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let task = create(
            &path,
            CreateTask {
                trigger_mode: Default::default(),
                prerequisite_ids: Vec::new(),
                agent_id: None,
                title: "Original".into(),
                description: Some("Original description".into()),
                images: Vec::new(),
                model: Some("provider/model".into()),
                space_id: Some("space".into()),
                space_name: Some("Space".into()),
                task_kind: TaskKind::Standard,
                task_config: None,
            },
        )
        .unwrap();
        let updated = update(
            &path,
            task.id,
            serde_json::from_str::<UpdateTask>(r#"{"title":"Updated"}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(updated.model.as_deref(), Some("provider/model"));
        let project = crate::project_binding::project(&path, DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(updated.space_id, project.workspace_binding.workspace_id);
        assert_eq!(updated.space_name, project.workspace_binding.observed_name);
        assert_eq!(updated.description, None);
        let cleared = update(
            &path,
            task.id,
            serde_json::from_str::<UpdateTask>(
                r#"{"title":"Updated","model":null,"space_id":null,"space_name":null}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(cleared.model, None);
        assert_eq!(cleared.space_id, project.workspace_binding.workspace_id);
        assert_eq!(cleared.space_name, project.workspace_binding.observed_name);
        assert_eq!(get(&path, task.id).unwrap(), cleared);
    }

    #[test]
    fn todo_definitions_round_trip_and_update_atomically() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let task = create(&path, todo_input("Coordinate release")).unwrap();
        assert_eq!(task.task_kind, TaskKind::Standard);
        assert!(matches!(
            task.task_config,
            Some(TaskConfig::TodoList { ref phases }) if phases[0].items.len() == 2
        ));
        test_initialize(&path).unwrap();
        assert_eq!(get(&path, task.id).unwrap(), task);

        let invalid = serde_json::from_value(serde_json::json!({
            "title": "Ordinary task",
            "task_kind": "agentic_loop"
        }))
        .unwrap();
        assert!(matches!(
            update(&path, task.id, invalid),
            Err(StoreError::Validation(_))
        ));
        assert_eq!(get(&path, task.id).unwrap(), task);
        let retained = update(
            &path,
            task.id,
            serde_json::from_value(serde_json::json!({
                "title": "Retained checklist", "task_kind": "standard"
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(retained.task_config, task.task_config);
        let standard = update(
            &path,
            task.id,
            serde_json::from_value(serde_json::json!({
                "title": "Ordinary task",
                "task_kind": "standard",
                "task_config": null
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(standard.task_kind, TaskKind::Standard);
        assert_eq!(standard.task_config, None);
    }

    #[test]
    fn public_writes_validate_before_mutating() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        assert!(matches!(
            create(&path, input(" \n ")),
            Err(StoreError::Validation(_))
        ));
        assert_eq!(list(&path).unwrap(), Vec::<Task>::new());
        let task = create(&path, input("  Original \n")).unwrap();
        assert_eq!(task.title, "Original");
        let invalid =
            serde_json::from_str::<UpdateTask>(r#"{"title":"Changed","model":"not-a-selector"}"#)
                .unwrap();
        assert!(matches!(
            update(&path, task.id, invalid),
            Err(StoreError::Validation(_))
        ));
        assert_eq!(get(&path, task.id).unwrap(), task);
    }

    #[test]
    fn generated_lists_insert_atomically_in_fifo_order() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let mut invalid = input(" ");
        invalid.task_kind = TaskKind::Standard;
        assert!(create_many(&path, vec![input("First"), invalid]).is_err());
        assert!(list(&path).unwrap().is_empty());

        let todo = todo_input("Coordinate");
        let created = create_many(&path, vec![input("Implement"), todo]).unwrap();
        assert_eq!(
            created
                .iter()
                .map(|task| task.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Implement", "Coordinate"]
        );
        assert_eq!(list(&path).unwrap(), created);
        assert!(created.iter().all(|task| task.status == Status::Todo));
    }

    #[test]
    fn same_status_preserves_execution_and_reopening_clears_it() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let task = create(&path, input("Task")).unwrap();
        let running = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(
            set_status(&path, task.id, Status::Doing).unwrap(),
            Task {
                execution_attempt: None,
                ..running.clone()
            }
        );
        assert!(claim_task(&path, true).unwrap().is_none());
        let failed = finish_execution(
            &path,
            task.id,
            running.execution_attempt.unwrap(),
            false,
            "partial result",
            Some("failed"),
            &[],
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(set_status(&path, task.id, Status::Doing).unwrap(), failed);
        assert!(claim_task(&path, false).unwrap().is_none());
        let reopened = set_status(&path, task.id, Status::Todo).unwrap();
        assert_eq!(reopened.execution_state, ExecutionState::Idle);
        assert_eq!(reopened.execution_error, None);
        assert_eq!(reopened.execution_output, None);
        let admitted = claim_task(&path, false).unwrap().unwrap();
        let complete = finish_execution(
            &path,
            task.id,
            admitted.execution_attempt.unwrap(),
            true,
            "final result",
            None,
            &[],
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(set_status(&path, task.id, Status::Done).unwrap(), complete);
        let reopened = set_status(&path, task.id, Status::Doing).unwrap();
        assert_eq!(reopened.execution_state, ExecutionState::Idle);
        assert_eq!(reopened.execution_error, None);
        assert_eq!(reopened.execution_output, None);
    }

    #[test]
    fn running_edits_have_a_distinct_conflict_and_preserve_task() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        create(&path, input("Task")).unwrap();
        let running = claim_task(&path, false).unwrap().unwrap();
        let change = serde_json::from_str::<UpdateTask>(r#"{"title":"Changed"}"#).unwrap();
        assert!(matches!(
            update(&path, running.id, change),
            Err(StoreError::RunningConflict)
        ));
        assert_eq!(
            get(&path, running.id).unwrap(),
            Task {
                execution_attempt: None,
                ..running
            }
        );
    }

    #[test]
    fn simultaneous_claims_dispatch_the_oldest_task_only_once() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let first = create(&path, input("First")).unwrap();
        let second = create(&path, input("Second")).unwrap();
        let start = Barrier::new(3);
        let claimed = thread::scope(|scope| {
            let left = scope.spawn(|| {
                start.wait();
                claim_task(&path, false).unwrap()
            });
            let right = scope.spawn(|| {
                start.wait();
                claim_task(&path, false).unwrap()
            });
            start.wait();
            [left.join().unwrap(), right.join().unwrap()]
        });
        assert_eq!(
            claimed
                .into_iter()
                .flatten()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![first.id]
        );
        assert_eq!(
            get(&path, first.id).unwrap().execution_state,
            ExecutionState::Running
        );
        assert_eq!(get(&path, second.id).unwrap().status, Status::Todo);
    }

    #[test]
    fn simultaneous_doing_transitions_return_one_domain_conflict() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let first = create(&path, input("First")).unwrap();
        let second = create(&path, input("Second")).unwrap();
        let start = Barrier::new(3);
        let results = thread::scope(|scope| {
            let left = scope.spawn(|| {
                start.wait();
                set_status(&path, first.id, Status::Doing)
            });
            let right = scope.spawn(|| {
                start.wait();
                set_status(&path, second.id, Status::Doing)
            });
            start.wait();
            [left.join().unwrap(), right.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(StoreError::DoingConflict)))
                .count(),
            1
        );
        let winner = results.into_iter().find_map(Result::ok).unwrap();
        assert_eq!(
            list(&path)
                .unwrap()
                .into_iter()
                .filter(|task| task.status == Status::Doing)
                .collect::<Vec<_>>(),
            vec![winner]
        );
    }

    #[test]
    fn cancelled_completion_is_ignored_without_promoting_waiting_tasks() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let first = create(&path, input("First")).unwrap();
        create(&path, input("Second")).unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        cancel_execution(
            &path,
            first.id,
            admitted.execution_attempt.unwrap(),
            "cancelled",
        )
        .unwrap();
        let before = list(&path).unwrap();
        assert!(
            finish_execution(
                &path,
                first.id,
                admitted.execution_attempt.unwrap(),
                true,
                "late result",
                None,
                &[],
                true
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(list(&path).unwrap(), before);
        let retried = claim_task(&path, true).unwrap().unwrap();
        assert_eq!(retried.id, first.id);
        assert_eq!(retried.execution_state, ExecutionState::Running);
        assert_eq!(retried.execution_error, None);
    }

    #[test]
    fn moved_or_deleted_tasks_ignore_stale_completions() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let first = create(&path, input("First")).unwrap();
        let second = create(&path, input("Second")).unwrap();
        let original = claim_task(&path, false).unwrap().unwrap();
        set_status(&path, first.id, Status::Todo).unwrap();
        set_status(&path, second.id, Status::Doing).unwrap();
        claim_task(&path, false).unwrap().unwrap();
        let before = list(&path).unwrap();
        assert!(
            finish_execution(
                &path,
                first.id,
                original.execution_attempt.unwrap(),
                true,
                "late result",
                None,
                &[],
                true
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(list(&path).unwrap(), before);
        delete(&path, first.id).unwrap();
        let before = list(&path).unwrap();
        assert!(
            finish_execution(
                &path,
                first.id,
                original.execution_attempt.unwrap(),
                true,
                "late result",
                None,
                &[],
                true
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(list(&path).unwrap(), before);
    }

    #[test]
    fn restart_recovers_running_claims_in_every_status_without_replaying() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let todo = create(&path, input("Todo")).unwrap();
        let doing = create(&path, input("Doing")).unwrap();
        let done = create(&path, input("Done")).unwrap();
        let idle = create(&path, input("Idle")).unwrap();
        set_status(&path, doing.id, Status::Doing).unwrap();
        set_status(&path, done.id, Status::Done).unwrap();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE tasks SET execution_state='running' WHERE id<>?1",
                [idle.id.to_string()],
            )
            .unwrap();
        drop(connection);
        interrupt_running(&path, "interrupted").unwrap();
        for (id, status) in [
            (todo.id, Status::Todo),
            (doing.id, Status::Doing),
            (done.id, Status::Done),
        ] {
            let task = get(&path, id).unwrap();
            assert_eq!(task.status, status);
            assert_eq!(task.execution_state, ExecutionState::Failed);
            assert_eq!(task.execution_error.as_deref(), Some("interrupted"));
        }
        assert_eq!(get(&path, idle.id).unwrap(), idle);
        assert!(claim_task(&path, false).unwrap().is_none());
    }

    #[test]
    fn migration_failure_rolls_back_added_columns_and_status_changes() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("legacy.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY NOT NULL, title TEXT NOT NULL, description TEXT, status TEXT NOT NULL, project_id TEXT);
             INSERT INTO tasks VALUES ('c715be74-6a5c-4d36-8c91-5208b86671ae', 'First', NULL, 'doing', 'missing-project');
             INSERT INTO tasks VALUES ('2c275df2-929a-48df-8305-93b696879918', 'Second', NULL, 'doing', 'missing-project');",
        ).unwrap();
        assert!(initialize(&path).is_err());
        let columns = connection
            .prepare("PRAGMA table_info(tasks)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            columns,
            vec!["id", "title", "description", "status", "project_id"]
        );
        let statuses = connection
            .prepare("SELECT status FROM tasks ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(statuses, vec!["doing", "doing"]);
    }

    #[test]
    fn claim_and_finish_advance_fifo_without_overlap() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let first = create(
            &path,
            CreateTask {
                trigger_mode: Default::default(),
                prerequisite_ids: Vec::new(),
                agent_id: None,
                title: "First".into(),
                description: None,
                images: Vec::new(),
                model: None,
                space_id: None,
                space_name: None,
                task_kind: TaskKind::Standard,
                task_config: None,
            },
        )
        .unwrap();
        let second = create(
            &path,
            CreateTask {
                trigger_mode: Default::default(),
                prerequisite_ids: Vec::new(),
                agent_id: None,
                title: "Second".into(),
                description: None,
                images: Vec::new(),
                model: None,
                space_id: None,
                space_name: None,
                task_kind: TaskKind::Standard,
                task_config: None,
            },
        )
        .unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id, first.id);
        assert!(claim_task(&path, false).unwrap().is_none());
        let complete = finish_execution(
            &path,
            first.id,
            admitted.execution_attempt.unwrap(),
            true,
            "done",
            None,
            &[],
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(complete.status, Status::Done);
        assert_eq!(get(&path, second.id).unwrap().status, Status::Doing);
    }

    #[test]
    fn stale_completion_cannot_finish_a_reclaimed_task() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let task = create(&path, input("Retry source")).unwrap();
        let successor = create(&path, input("Must remain queued")).unwrap();
        let original = claim_task(&path, false).unwrap().unwrap();
        interrupt_running(&path, "Backend restart").unwrap();
        let fresh = claim_task(&path, true).unwrap().unwrap();
        assert_eq!(fresh.id, original.id);

        let stale = finish_execution(
            &path,
            original.id,
            original.execution_attempt.unwrap(),
            true,
            "obsolete worker output",
            None,
            &[],
            true,
        )
        .unwrap();
        assert!(
            stale.is_none(),
            "an old completion must not finish a newer admission"
        );
        let retained = get(&path, task.id).unwrap();
        assert_eq!(retained.execution_state, ExecutionState::Running);
        assert_eq!(retained.execution_output, None);
        assert_eq!(get(&path, successor.id).unwrap().status, Status::Todo);
        let completed = finish_execution(
            &path,
            fresh.id,
            fresh.execution_attempt.unwrap(),
            true,
            "current worker output",
            None,
            &[],
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            completed.execution_output.as_deref(),
            Some("current worker output")
        );
        assert_eq!(get(&path, successor.id).unwrap().status, Status::Doing);
    }

    #[test]
    fn execution_authority_is_not_recovered_from_reads_or_imported_task_values() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("authority.sqlite3");
        test_initialize(&path).unwrap();
        let task = create(&path, input("Admitted only")).unwrap();
        assert!(task.execution_attempt.is_none());
        let admitted = claim_task(&path, false).unwrap().unwrap();
        let attempt = admitted.execution_attempt.unwrap();
        assert!(get(&path, task.id).unwrap().execution_attempt.is_none());
        assert!(
            snapshot_in(&path, task.project_id).unwrap().tasks[0]
                .execution_attempt
                .is_none()
        );
        let mut exported = serde_json::to_value(&admitted).unwrap();
        assert!(exported.get("execution_attempt").is_none());
        exported["execution_attempt"] = serde_json::json!(attempt);
        let mut imported: Task = serde_json::from_value(exported).unwrap();
        assert!(imported.execution_attempt.is_none());
        finish_execution(
            &path,
            task.id,
            attempt,
            true,
            "Original complete",
            None,
            &[],
            false,
        )
        .unwrap()
        .unwrap();
        imported.id = Uuid::new_v4();
        insert_task(&connect(&path).unwrap(), &imported).unwrap();
        assert!(get(&path, imported.id).unwrap().execution_attempt.is_none());
        assert!(
            finish_execution(
                &path,
                imported.id,
                attempt,
                true,
                "Forged import",
                None,
                &[],
                true
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            get(&path, imported.id).unwrap().execution_state,
            ExecutionState::Running
        );
    }

    #[test]
    fn stale_progress_retry_and_cancel_cannot_mutate_a_new_loop_attempt() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("loop-attempt.sqlite3");
        test_initialize(&path).unwrap();
        let other = test_create_project(&path, "Other".into()).unwrap();
        let task = create(
            &path,
            serde_json::from_value(serde_json::json!({
                "title":"Loop", "model":"provider/model", "task_kind":"agentic_loop",
                "task_config":{"type":"agentic_loop","loop_pattern":"autonomous",
                    "end_condition":"Verified","time_limit_minutes":10,"max_iterations":10}
            }))
            .unwrap(),
        )
        .unwrap();
        let original = claim_task(&path, false).unwrap().unwrap();
        let old_attempt = original.execution_attempt.unwrap();
        retry_execution(&path, task.id, old_attempt, "Retry original").unwrap();
        let current = claim_task(&path, true).unwrap().unwrap();
        let attempt = current.execution_attempt.unwrap();
        assert_ne!(old_attempt, attempt);
        let progress = LoopProgress {
            iteration: 2,
            elapsed_ms: 4_000,
        };
        assert!(save_loop_progress(&path, task.project_id, task.id, attempt, progress).unwrap());
        let before = snapshot_in(&path, task.project_id).unwrap();
        let late = LoopProgress {
            iteration: 9,
            elapsed_ms: 90_000,
        };
        assert!(!save_loop_progress(&path, task.project_id, task.id, old_attempt, late).unwrap());
        assert!(matches!(
            retry_execution(&path, task.id, old_attempt, "Stale retry"),
            Err(StoreError::RunningConflict)
        ));
        cancel_execution(&path, task.id, old_attempt, "Stale cancel").unwrap();
        assert!(!save_loop_progress(&path, other.id, task.id, attempt, late).unwrap());
        assert!(
            finish_execution_in(
                &path,
                other.id,
                task.id,
                attempt,
                true,
                "Foreign finish",
                None,
                &[],
                true
            )
            .unwrap()
            .is_none()
        );
        assert!(matches!(
            retry_execution_in(&path, other.id, task.id, attempt, "Foreign retry"),
            Err(StoreError::RunningConflict)
        ));
        cancel_execution_in(&path, other.id, task.id, attempt, "Foreign cancel").unwrap();
        assert_eq!(snapshot_in(&path, task.project_id).unwrap(), before);
        cancel_execution(&path, task.id, attempt, "Current cancel").unwrap();
        assert_eq!(
            get(&path, task.id).unwrap().execution_state,
            ExecutionState::Failed
        );
        assert!(!save_loop_progress(&path, task.project_id, task.id, attempt, late).unwrap());
        assert_eq!(get(&path, task.id).unwrap().loop_progress, Some(progress));
        let latest = claim_task(&path, true).unwrap().unwrap();
        let latest_attempt = latest.execution_attempt.unwrap();
        assert_ne!(latest_attempt, attempt);
        assert!(
            save_loop_progress(&path, task.project_id, task.id, latest_attempt, progress).unwrap()
        );
        finish_execution(
            &path,
            task.id,
            latest_attempt,
            true,
            "Verified",
            None,
            &[],
            false,
        )
        .unwrap()
        .unwrap();
        assert!(
            !save_loop_progress(&path, task.project_id, task.id, latest_attempt, late).unwrap()
        );
        assert_eq!(get(&path, task.id).unwrap().loop_progress, Some(progress));
    }

    #[test]
    fn owned_deferrals_reject_stale_attempts_before_side_effects() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("defer-attempt.sqlite3");
        test_initialize(&path).unwrap();
        let task = create(&path, input("Owned work")).unwrap();
        let original = claim_task(&path, false).unwrap().unwrap();
        retry_execution(&path, task.id, original.execution_attempt.unwrap(), "Retry").unwrap();
        let current = claim_task(&path, true).unwrap().unwrap();
        let before = snapshot_in(&path, task.project_id).unwrap();
        assert!(matches!(
            crate::presence::defer_owned(
                &path,
                task.project_id,
                task.id,
                original.execution_attempt.unwrap(),
                Some(&["Stale evidence".into()])
            ),
            Err(StoreError::RunningConflict)
        ));
        assert_eq!(snapshot_in(&path, task.project_id).unwrap(), before);
        let deferred_count = || {
            connect(&path)
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM presence_deferred_tasks WHERE task_id=?1",
                    [task.id.to_string()],
                    |row| row.get::<_, u64>(0),
                )
                .unwrap()
        };
        assert_eq!(deferred_count(), 0);
        crate::presence::defer_owned(
            &path,
            task.project_id,
            task.id,
            current.execution_attempt.unwrap(),
            Some(&["Retained evidence".into()]),
        )
        .unwrap();
        let deferred = get(&path, task.id).unwrap();
        assert_eq!(deferred.status, Status::Todo);
        assert_eq!(deferred.execution_state, ExecutionState::Idle);
        assert_eq!(deferred.subtasks, vec!["Retained evidence"]);
        assert_eq!(deferred_count(), 1);
        let latest = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(deferred_count(), 0);
        let finish_failed = |attempt: Uuid| {
            finish_queue_execution_in(
                &path, task.project_id, task.id, attempt, false, "Failure evidence",
                Some("Current failure"), &[], false, true,
            )
        };
        let before = snapshot_in(&path, task.project_id).unwrap();
        assert!(finish_failed(current.execution_attempt.unwrap()).unwrap().is_none());
        assert_eq!(snapshot_in(&path, task.project_id).unwrap(), before);
        let db = connect(&path).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_deferral BEFORE INSERT ON presence_deferred_tasks
             BEGIN SELECT RAISE(ABORT,'fixture cannot write deferral'); END;"
        ).unwrap();
        assert!(finish_failed(latest.execution_attempt.unwrap()).is_err());
        assert_eq!(snapshot_in(&path, task.project_id).unwrap(), before);
        assert_eq!(deferred_count(), 0);
        db.execute_batch("DROP TRIGGER fail_deferral").unwrap();
        finish_failed(latest.execution_attempt.unwrap()).unwrap().unwrap();
        let deferred = get(&path, task.id).unwrap();
        assert_eq!(deferred.status, Status::Todo);
        assert_eq!(deferred.execution_state, ExecutionState::Failed);
        assert_eq!(
            deferred.execution_output.as_deref(),
            Some("Failure evidence")
        );
        assert_eq!(deferred_count(), 1);
    }

    #[test]
    fn manual_replacement_requires_the_exact_running_admission() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("manual-attempt.sqlite3");
        test_initialize(&path).unwrap();
        let previous = create(&path, input("Previous")).unwrap();
        let selected = create(&path, input("Selected")).unwrap();
        let original = claim_task(&path, false).unwrap().unwrap();
        interrupt_running(&path, "Restart").unwrap();
        let current = claim_task(&path, true).unwrap().unwrap();
        let before = snapshot_in(&path, previous.project_id).unwrap();
        for target in [previous.id, selected.id] {
            for authority in [None, original.execution_attempt] {
                assert!(matches!(
                    start_task_in(
                        &path,
                        previous.project_id,
                        target,
                        Some(previous.id),
                        authority,
                        Some(&["Stale interruption".into()])
                    ),
                    Err(StoreError::RunningConflict)
                ));
                assert_eq!(snapshot_in(&path, previous.project_id).unwrap(), before);
            }
        }
        let TaskStatusResult::Task(restarted) = start_task_in(
            &path,
            previous.project_id,
            previous.id,
            Some(previous.id),
            current.execution_attempt,
            None,
        )
        .unwrap() else {
            panic!("standard task was deleted")
        };
        assert_ne!(restarted.execution_attempt, current.execution_attempt);
        assert!(
            finish_execution(
                &path,
                previous.id,
                current.execution_attempt.unwrap(),
                true,
                "Stale completion",
                None,
                &[],
                true
            )
            .unwrap()
            .is_none()
        );
        let TaskStatusResult::Task(selected) = start_task_in(
            &path,
            previous.project_id,
            selected.id,
            Some(previous.id),
            restarted.execution_attempt,
            Some(&["Current interruption".into()]),
        )
        .unwrap() else {
            panic!("standard task was deleted")
        };
        assert_eq!(
            get(&path, previous.id).unwrap().subtasks,
            vec!["Current interruption"]
        );
        cancel_execution(
            &path,
            selected.id,
            selected.execution_attempt.unwrap(),
            "Released",
        )
        .unwrap();
        let TaskStatusResult::Task(reclaimed) = start_task_in(
            &path,
            previous.project_id,
            previous.id,
            Some(selected.id),
            None,
            None,
        )
        .unwrap() else {
            panic!("standard task was deleted")
        };
        assert_eq!(reclaimed.id, previous.id);
        assert_ne!(reclaimed.execution_attempt, restarted.execution_attempt);
    }

    #[test]
    fn stale_afk_deletion_cannot_cancel_a_new_human_question() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("afk-attempt.sqlite3");
        test_initialize(&path).unwrap();
        let mut request = input("Human work");
        request.task_kind = TaskKind::PromptUserToCompleteTask;
        let task = create(&path, request).unwrap();
        let original = claim_task(&path, false).unwrap().unwrap();
        retry_execution(&path, task.id, original.execution_attempt.unwrap(), "Retry").unwrap();
        let current = claim_task(&path, true).unwrap().unwrap();
        crate::presence::set(
            &path,
            crate::types::UserPresence {
                mode: crate::types::UserMode::Afk,
            },
        )
        .unwrap();
        let before = snapshot_in(&path, task.project_id).unwrap();
        let question = crate::questions::for_source(
            &path,
            &crate::questions::QuestionSource::PromptUserToCompleteTask {
                task_id: task.id,
                attempt_id: current.execution_attempt.unwrap(),
            },
        )
        .unwrap();
        let questions = serde_json::to_value(crate::questions::list(&path).unwrap()).unwrap();
        assert!(matches!(
            delete_afk_owned_in(
                &path,
                task.project_id,
                task.id,
                original.execution_attempt.unwrap()
            ),
            Err(StoreError::RunningConflict)
        ));
        assert_eq!(snapshot_in(&path, task.project_id).unwrap(), before);
        assert_eq!(
            serde_json::to_value(crate::questions::list(&path).unwrap()).unwrap(),
            questions
        );
        delete_afk_owned_in(
            &path,
            task.project_id,
            task.id,
            current.execution_attempt.unwrap(),
        )
        .unwrap();
        assert!(matches!(get(&path, task.id), Err(StoreError::NotFound)));
        assert_eq!(
            crate::questions::get(&path, question.id).unwrap().status,
            crate::questions::QuestionStatus::Cancelled
        );
    }

    #[test]
    fn todo_progress_persists_across_statuses_and_restart() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("tasks.sqlite3");
        test_initialize(&path).unwrap();
        let task = create(&path, todo_input("Coordinate release")).unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        let subtasks = vec![
            "InspectChanges".to_owned(),
            "ImplementRelease".to_owned(),
            "ReviewRelease".to_owned(),
        ];
        let done = finish_execution(
            &path,
            task.id,
            admitted.execution_attempt.unwrap(),
            true,
            "done",
            None,
            &subtasks,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(done.subtasks, subtasks);
        assert_eq!(
            set_status(&path, task.id, Status::Todo).unwrap().subtasks,
            subtasks
        );
        assert_eq!(
            set_status(&path, task.id, Status::Doing).unwrap().subtasks,
            subtasks
        );
        test_initialize(&path).unwrap();
        assert_eq!(get(&path, task.id).unwrap().subtasks, subtasks);
    }

    #[test]
    fn migration_converts_legacy_orchestration_to_plain_default_task() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("legacy.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(
            "CREATE TABLE tasks (
                id TEXT PRIMARY KEY NOT NULL,
                title TEXT NOT NULL,
                description TEXT,
                model TEXT,
                space_id TEXT,
                space_name TEXT,
                task_kind TEXT NOT NULL CHECK (task_kind IN ('standard', 'agentic_loop', 'prompt_user_to_complete_task', 'ask_user', 'orchestration')),
                usage_policy TEXT,
                task_config_json TEXT,
                subtasks_json TEXT NOT NULL DEFAULT '[]',
                status TEXT NOT NULL CHECK (status IN ('todo', 'doing', 'done')),
                execution_state TEXT NOT NULL DEFAULT 'idle',
                execution_error TEXT,
                execution_output TEXT
             );
             INSERT INTO tasks VALUES (
                'c715be74-6a5c-4d36-8c91-5208b86671ae',
                'Legacy Meta',
                'Preserve this description',
                'provider/model',
                'workspace',
                'Workspace',
                'orchestration',
                'quality',
                NULL,
                '[\"OldChild\"]',
                'todo',
                'idle',
                NULL,
                NULL
             );",
        )
        .unwrap();
        connection
            .execute(
                "ALTER TABLE tasks ADD COLUMN images_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )
            .unwrap();
        let images = serde_json::json!([{"type":"image","data":"AQID","mimeType":"image/png"}]);
        connection
            .execute("UPDATE tasks SET images_json=?1", [images.to_string()])
            .unwrap();
        drop(connection);

        test_initialize(&path).unwrap();
        let migrated = get(
            &path,
            Uuid::parse_str("c715be74-6a5c-4d36-8c91-5208b86671ae").unwrap(),
        )
        .unwrap();
        assert_eq!(migrated.title, "Legacy Meta");
        assert_eq!(
            migrated.description.as_deref(),
            Some("Preserve this description")
        );
        assert_eq!(migrated.model.as_deref(), Some("provider/model"));
        assert_eq!(migrated.space_id.as_deref(), Some("workspace"));
        assert_eq!(migrated.task_kind, TaskKind::Standard);
        assert_eq!(migrated.task_config, None);
        assert!(migrated.subtasks.is_empty());
        assert_eq!(serde_json::to_value(&migrated.images).unwrap(), images);

        let connection = Connection::open(&path).unwrap();
        let columns = connection
            .prepare("PRAGMA table_info(tasks)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(!columns.iter().any(|column| column == "usage_policy"));
    }

    #[test]
    fn migration_preserves_multiple_doing_rows_without_concurrent_admission() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("legacy.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY NOT NULL, title TEXT NOT NULL, description TEXT, status TEXT NOT NULL, MODEL TEXT);
             INSERT INTO tasks VALUES ('c715be74-6a5c-4d36-8c91-5208b86671ae', 'First', 'Saved notes', 'doing', 'provider/first');
             INSERT INTO tasks VALUES ('2c275df2-929a-48df-8305-93b696879918', 'Second', NULL, 'doing', 'provider/second');",
        ).unwrap();
        drop(connection);
        test_initialize(&path).unwrap();
        let tasks = list(&path).unwrap();
        assert_eq!(tasks[0].status, Status::Doing);
        assert_eq!(tasks[1].status, Status::Doing);
        assert!(
            tasks
                .iter()
                .all(|task| task.execution_state == ExecutionState::Idle)
        );
        assert_eq!(
            tasks
                .iter()
                .map(|task| task.title.as_str())
                .collect::<Vec<_>>(),
            vec!["First", "Second"]
        );
        assert_eq!(
            tasks[0].id,
            Uuid::parse_str("c715be74-6a5c-4d36-8c91-5208b86671ae").unwrap()
        );
        assert_eq!(
            tasks[1].id,
            Uuid::parse_str("2c275df2-929a-48df-8305-93b696879918").unwrap()
        );
        assert_eq!(tasks[0].description.as_deref(), Some("Saved notes"));
        assert_eq!(tasks[0].model.as_deref(), Some("provider/first"));
        assert_eq!(tasks[1].model.as_deref(), Some("provider/second"));
        test_initialize(&path).unwrap();
        assert_eq!(list(&path).unwrap(), tasks);
        let first = claim_task_in(&path, DEFAULT_PROJECT_ID, false)
            .unwrap()
            .unwrap();
        assert_eq!(first.id, tasks[0].id);
        assert!(
            claim_task_in(&path, DEFAULT_PROJECT_ID, false)
                .unwrap()
                .is_none()
        );
        finish_execution_in(
            &path,
            DEFAULT_PROJECT_ID,
            first.id,
            first.execution_attempt.unwrap(),
            true,
            "",
            None,
            &[],
            false,
        )
        .unwrap();
        let second = claim_task_in(&path, DEFAULT_PROJECT_ID, false)
            .unwrap()
            .unwrap();
        assert_eq!(second.id, tasks[1].id);
    }
    #[test]
    fn project_terminology_migration_preserves_names_selection_and_task_ownership() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("project-terminology.sqlite3");
        let legacy = ["list", "space"].concat();
        let legacy_title = ["List", "space"].concat();
        let legacy_table = format!("{legacy}s");
        let legacy_column = format!("{legacy}_id");
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let task = Uuid::new_v4();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(&format!(
                "CREATE TABLE {legacy_table}(
                     id TEXT PRIMARY KEY NOT NULL,
                     name TEXT NOT NULL UNIQUE,
                     selected INTEGER NOT NULL
                 );
                 CREATE TABLE tasks(
                     id TEXT PRIMARY KEY NOT NULL,
                     title TEXT NOT NULL,
                     description TEXT,
                     status TEXT NOT NULL,
                     {legacy_column} TEXT NOT NULL
                 );"
            ))
            .unwrap();
        connection
            .execute(
                &format!("INSERT INTO {legacy_table}(id,name,selected) VALUES (?1,?2,0)"),
                params![first.to_string(), format!("{legacy_title} 1")],
            )
            .unwrap();
        connection
            .execute(
                &format!("INSERT INTO {legacy_table}(id,name,selected) VALUES (?1,?2,1)"),
                params![second.to_string(), format!("Team {legacy}")],
            )
            .unwrap();
        connection
            .execute(
                &format!(
                    "INSERT INTO tasks(id,title,description,status,{legacy_column})
                     VALUES (?1,'Preserved',NULL,'todo',?2)"
                ),
                params![task.to_string(), second.to_string()],
            )
            .unwrap();
        drop(connection);

        test_initialize(&path).unwrap();

        let (projects, selected) = projects(&path).unwrap();
        assert_eq!(
            projects
                .into_iter()
                .map(|project| (project.id, project.name))
                .collect::<Vec<_>>(),
            vec![(first, "Project 1".into()), (second, "Team project".into())]
        );
        assert_eq!(selected, Some(second));
        assert_eq!(get_in(&path, second, task).unwrap().project_id, second);

        let connection = Connection::open(&path).unwrap();
        assert!(
            !table_exists(&connection.unchecked_transaction().unwrap(), &legacy_table).unwrap()
        );
        let columns = connection
            .prepare("PRAGMA table_info(tasks)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(columns.iter().any(|column| column == "project_id"));
        assert!(!columns.iter().any(|column| column == &legacy_column));
    }

    #[test]
    fn projects_persist_selection_and_isolate_doing_claims() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("projects.sqlite3");
        test_initialize(&path).unwrap();
        let first = create(&path, input("default")).unwrap();
        let second_space = test_create_project(&path, "Second".into()).unwrap();
        let second = create_in(&path, second_space.id, input("second")).unwrap();

        set_status(&path, first.id, Status::Doing).unwrap();
        set_status_in(&path, second_space.id, second.id, Status::Doing).unwrap();
        assert_eq!(list(&path).unwrap(), vec![get(&path, first.id).unwrap()]);
        assert_eq!(
            list_in(&path, second_space.id).unwrap(),
            vec![get_in(&path, second_space.id, second.id).unwrap()]
        );
        assert!(get_in(&path, second_space.id, first.id).is_err());

        select_project(&path, second_space.id).unwrap();
        assert_eq!(selected_project(&path).unwrap(), second_space.id);
        let before = projects(&path).unwrap();
        assert!(matches!(
            select_project(&path, Uuid::new_v4()),
            Err(StoreError::ProjectNotFound)
        ));
        assert_eq!(projects(&path).unwrap(), before);
        test_initialize(&path).unwrap();
        assert_eq!(selected_project(&path).unwrap(), second_space.id);
        assert_eq!(get(&path, first.id).unwrap().project_id, DEFAULT_PROJECT_ID);
        assert_eq!(
            get_in(&path, second_space.id, second.id)
                .unwrap()
                .project_id,
            second_space.id
        );
    }
    #[test]
    fn project_delete_removes_owned_state_and_preserves_selection() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("delete-project.sqlite3");
        test_initialize(&path).unwrap();
        let task = create(&path, input("owned task")).unwrap();
        let second = test_create_project(&path, "Project 2".into()).unwrap();
        let surviving_task = create_in(&path, second.id, input("surviving task")).unwrap();
        let target = create(&path, input("owned destination")).unwrap();
        let context = create_context_space(
            &path,
            CreateContextSpace {
                name: "Deletion context".into(),
                file_path: directory
                    .path()
                    .join("context.txt")
                    .to_string_lossy()
                    .into_owned(),
                text: Some("Retained context evidence".into()),
            },
        )
        .unwrap();
        assign_context_space_in(
            &path,
            DEFAULT_PROJECT_ID,
            task.id,
            AssignContextSpace {
                context_space_id: context.id,
            },
        )
        .unwrap();
        let connection = crate::routing::save_in(
            &path,
            DEFAULT_PROJECT_ID,
            None,
            crate::routing::SaveBody {
                expected_revision: None,
                configuration: crate::routing::Configuration {
                    composition: None,
                    source: crate::routing::BoardRef::Task { task_id: task.id },
                    kind: crate::routing::Kind::Human,
                    description: "Choose the next task".into(),
                    model: None,
                    space_id: None,
                    human_message_mode: crate::routing::HumanMessageMode::Written,
                    normal_label: None,
                    options: vec![crate::routing::Choice {
                        id: Uuid::new_v4(),
                        target: crate::routing::BoardRef::Task { task_id: target.id },
                        label: "Continue".into(),
                        condition: None,
                    }],
                    max_traversals: 12,
                    timeout_seconds: 100,
                    code: None,
                },
                generation_id: None,
                approve_code: false,
                replay_native_tasks: false,
            },
        )
        .unwrap();
        set_status(&path, task.id, Status::Doing).unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        finish_execution(
            &path,
            task.id,
            admitted.execution_attempt.unwrap(),
            true,
            "Retained execution output",
            None,
            &[],
            false,
        )
        .unwrap();
        let decision = crate::routing::decisions(&path).unwrap().remove(0);
        let workflow = crate::workflow::create(
            &path,
            crate::workflow::WorkflowDefinition {
                name: "Owned workflow".into(),
                nodes: vec![crate::workflow::Node {
                    id: "review".into(),
                    title: "Review".into(),
                    operation: crate::workflow::Operation::Manual {
                        prompt: "Review retained evidence".into(),
                    },
                    metadata: serde_json::json!({}),
                }],
                edges: vec![],
                loops: vec![],
                max_steps: 10,
                time_limit_seconds: 100,
                metadata: serde_json::json!({}),
            },
        )
        .unwrap();
        crate::workflow::start(
            &path,
            workflow.id,
            crate::workflow::StartInput {
                inputs: serde_json::json!({"evidence":"retained"}),
            },
        )
        .unwrap();
        let generation = crate::routing::Generation {
            id: Uuid::new_v4(),
            status: "failed".into(),
            configuration: connection.configuration.clone(),
            code: None,
            code_sha256: None,
            error: Some("Retained generation failure".into()),
        };

        let db = connect(&path).unwrap();
        db.execute(
            "INSERT INTO connection_generations(id,snapshot,project_id) VALUES (?1,?2,?3)",
            params![
                generation.id.to_string(),
                serde_json::to_string(&generation).unwrap(),
                DEFAULT_PROJECT_ID.to_string(),
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO connection_queue_skips(task_id,decision_id) VALUES (?1,?2)",
            params![target.id.to_string(), decision.id.to_string()],
        )
        .unwrap();
        drop(db);
        let saves = directory.path().join("saves");
        let saved = crate::project_saves::save(&path, &saves, DEFAULT_PROJECT_ID).unwrap();
        let before: serde_json::Value =
            serde_json::from_slice(&std::fs::read(saves.join(saved.filename)).unwrap()).unwrap();

        assert_eq!(
            delete_project(&path, DEFAULT_PROJECT_ID).unwrap(),
            Some(second.id)
        );
        assert_eq!(selected_project(&path).unwrap(), second.id);
        let db = connect(&path).unwrap();
        for table in [
            "tasks",
            "task_context_spaces",
            "connections",
            "connection_revisions",
            "connection_generations",
            "connection_decisions",
            "connection_decision_events",
            "connection_task_history",
            "connection_queue_skips",
            "connection_task_attempts",
            "workflow_definitions",
            "workflow_runs",
        ] {
            let count: i64 = db
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            let expected = if table == "tasks" { 1 } else { 0 };
            assert_eq!(count, expected, "{table} retained deleted project state");
        }
        drop(db);
        assert_eq!(list_in(&path, second.id).unwrap(), vec![surviving_task]);
        assert_eq!(get_context_space(&path, context.id).unwrap(), context);
        let history = crate::project_saves::history(&path, DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(history.archives.len(), 1);
        for field in [
            "tasks",
            "contexts",
            "assignments",
            "workflows",
            "runs",
            "connections",
            "revisions",
            "generations",
            "decisions",
            "decision_events",
            "task_history",
            "queue_skips",
            "task_attempts",
        ] {
            assert_eq!(
                history.archives[0]["data"][field], before["data"][field],
                "{field} history changed during deletion",
            );
        }
        assert!(
            crate::project_saves::history(&path, second.id)
                .unwrap()
                .archives
                .is_empty()
        );

        initialize(&path).unwrap();
        let (remaining, selected) = projects(&path).unwrap();
        assert_eq!(
            remaining
                .iter()
                .map(|project| project.id)
                .collect::<Vec<_>>(),
            vec![second.id],
            "initialization must not resurrect a deleted default project"
        );
        assert_eq!(selected, Some(second.id));
        assert_eq!(delete_project(&path, second.id).unwrap(), None);
        initialize(&path).unwrap();
        assert_eq!(projects(&path).unwrap(), (vec![], None));
        assert_eq!(
            crate::project_saves::history(&path, DEFAULT_PROJECT_ID)
                .unwrap()
                .archives,
            history.archives,
        );
    }
    #[test]
    fn migration_preserves_legacy_connection_workflow_and_execution_history() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("legacy-history.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(
            "CREATE TABLE connections(id TEXT PRIMARY KEY, source TEXT NOT NULL, revision INTEGER NOT NULL, enabled INTEGER NOT NULL, traversals INTEGER NOT NULL);
             CREATE TABLE connection_revisions(id TEXT NOT NULL, revision INTEGER NOT NULL, snapshot TEXT NOT NULL, PRIMARY KEY(id,revision));
             CREATE TABLE connection_decisions(id TEXT PRIMARY KEY, connection_id TEXT NOT NULL, status TEXT NOT NULL, run_id TEXT, gate_attempt TEXT, snapshot TEXT NOT NULL);
             CREATE TABLE connection_decision_events(sequence INTEGER PRIMARY KEY, decision_id TEXT NOT NULL, snapshot TEXT NOT NULL, evidence TEXT);
             CREATE TABLE connection_task_history(sequence INTEGER PRIMARY KEY, decision_id TEXT NOT NULL, task_id TEXT NOT NULL, snapshot TEXT NOT NULL);
             CREATE TABLE connection_queue_skips(task_id TEXT PRIMARY KEY, decision_id TEXT NOT NULL);
             CREATE TABLE connection_task_attempts(task_id TEXT PRIMARY KEY, attempt_id TEXT NOT NULL);
             CREATE TABLE workflow_definitions(id TEXT NOT NULL, revision INTEGER NOT NULL, definition TEXT NOT NULL, PRIMARY KEY(id,revision));
             CREATE TABLE workflow_runs(id TEXT PRIMARY KEY NOT NULL, workflow_id TEXT NOT NULL, revision INTEGER NOT NULL, status TEXT NOT NULL, deadline_ms INTEGER, snapshot TEXT NOT NULL);
             INSERT INTO connections VALUES ('11111111-1111-1111-1111-111111111111','{}',1,1,0);
             INSERT INTO connection_revisions VALUES ('11111111-1111-1111-1111-111111111111',1,'{}');
             INSERT INTO connection_decisions VALUES ('22222222-2222-2222-2222-222222222222','11111111-1111-1111-1111-111111111111','resolved',NULL,NULL,'{}');
             INSERT INTO connection_decision_events VALUES (1,'22222222-2222-2222-2222-222222222222','{}','evidence');
             INSERT INTO connection_task_history VALUES (1,'22222222-2222-2222-2222-222222222222','33333333-3333-3333-3333-333333333333','{}');
             INSERT INTO workflow_definitions VALUES ('44444444-4444-4444-4444-444444444444',1,'{}');
             INSERT INTO workflow_runs VALUES ('55555555-5555-5555-5555-555555555555','44444444-4444-4444-4444-444444444444',1,'paused',NULL,'{}');",
        ).unwrap();
        drop(connection);
        test_initialize(&path).unwrap();
        let connection = Connection::open(&path).unwrap();
        for (table, expected) in [
            ("connections", 1),
            ("connection_revisions", 1),
            ("connection_decisions", 1),
            ("connection_decision_events", 1),
            ("connection_task_history", 1),
            ("workflow_definitions", 1),
            ("workflow_runs", 1),
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, expected, "{table}");
        }
        for table in ["connections", "workflow_definitions", "workflow_runs"] {
            let owner: String = connection
                .query_row(
                    &format!("SELECT project_id FROM {table} LIMIT 1"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(owner, DEFAULT_PROJECT_ID.to_string(), "{table}");
        }
    }
    #[test]
    fn context_spaces_are_global_but_assignments_are_project_scoped_and_ordered() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("contexts.sqlite3");
        test_initialize(&path).unwrap();
        let first = create_context_space(
            &path,
            CreateContextSpace {
                name: "Release".into(),
                file_path: directory
                    .path()
                    .join("release.txt")
                    .to_string_lossy()
                    .into_owned(),
                text: Some("release context".into()),
            },
        )
        .unwrap();
        let second = create_context_space(
            &path,
            CreateContextSpace {
                name: "Security".into(),
                file_path: directory
                    .path()
                    .join("security.txt")
                    .to_string_lossy()
                    .into_owned(),
                text: Some("security context".into()),
            },
        )
        .unwrap();
        assert_eq!((first.ordinal, first.numeral.as_str()), (1, "i"));
        assert_eq!((second.ordinal, second.numeral.as_str()), (2, "ii"));

        let default_task = create(&path, input("default")).unwrap();
        let second_space = test_create_project(&path, "Second".into()).unwrap();
        let other_task = create_in(&path, second_space.id, input("other")).unwrap();
        assign_context_space_in(
            &path,
            DEFAULT_PROJECT_ID,
            default_task.id,
            AssignContextSpace {
                context_space_id: second.id,
            },
        )
        .unwrap();
        let assigned = assign_context_space_in(
            &path,
            DEFAULT_PROJECT_ID,
            default_task.id,
            AssignContextSpace {
                context_space_id: first.id,
            },
        )
        .unwrap();
        assert_eq!(
            assigned
                .context_spaces
                .iter()
                .map(|context| context.numeral.as_str())
                .collect::<Vec<_>>(),
            vec!["i", "ii"]
        );
        assign_context_space_in(
            &path,
            second_space.id,
            other_task.id,
            AssignContextSpace {
                context_space_id: second.id,
            },
        )
        .unwrap();
        assert!(matches!(
            assign_context_space_in(
                &path,
                second_space.id,
                default_task.id,
                AssignContextSpace {
                    context_space_id: first.id,
                },
            ),
            Err(StoreError::NotFound)
        ));

        unassign_context_space_in(&path, DEFAULT_PROJECT_ID, default_task.id, first.id).unwrap();
        delete_context_space(&path, first.id).unwrap();
        let third = create_context_space(
            &path,
            CreateContextSpace {
                name: "Operations".into(),
                file_path: directory
                    .path()
                    .join("operations.txt")
                    .to_string_lossy()
                    .into_owned(),
                text: Some("operations context".into()),
            },
        )
        .unwrap();
        assert_eq!((third.ordinal, third.numeral.as_str()), (3, "iii"));
        test_initialize(&path).unwrap();
        assert_eq!(
            list_context_spaces(&path)
                .unwrap()
                .context_spaces
                .into_iter()
                .map(|context| (context.ordinal, context.numeral))
                .collect::<Vec<_>>(),
            vec![(2, "ii".into()), (3, "iii".into())]
        );
    }

    #[test]
    fn external_context_edits_require_explicit_reload() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("contexts.sqlite3");
        let file_path = directory.path().join("assigned.txt");
        test_initialize(&path).unwrap();
        let context = create_context_space(
            &path,
            CreateContextSpace {
                name: "Assigned".into(),
                file_path: file_path.to_string_lossy().into_owned(),
                text: Some("saved text".into()),
            },
        )
        .unwrap();
        let assigned_task = create(&path, input("assigned")).unwrap();
        let unassigned_task = create(&path, input("unassigned")).unwrap();
        assign_context_space_in(
            &path,
            DEFAULT_PROJECT_ID,
            assigned_task.id,
            AssignContextSpace {
                context_space_id: context.id,
            },
        )
        .unwrap();
        fs::write(&file_path, "outside edit").unwrap();

        assert!(matches!(
            update_context_space(
                &path,
                context.id,
                UpdateContextSpace {
                    name: "Assigned".into(),
                    file_path: file_path.to_string_lossy().into_owned(),
                    text: Some("Trackr replacement".into()),
                    expected_revision: context.revision,
                },
            ),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(fs::read_to_string(&file_path).unwrap(), "outside edit");
        assert!(matches!(
            execution_context_spaces_in(&path, DEFAULT_PROJECT_ID, assigned_task.id),
            Err(StoreError::ContextFile(_))
        ));
        assert!(
            execution_context_spaces_in(&path, DEFAULT_PROJECT_ID, unassigned_task.id)
                .unwrap()
                .is_empty()
        );
        let imported = update_context_space(
            &path,
            context.id,
            UpdateContextSpace {
                name: context.name.clone(),
                file_path: context.file_path.clone(),
                text: None,
                expected_revision: context.revision,
            },
        )
        .unwrap();
        assert_eq!(imported.id, context.id);
        assert_eq!(imported.numeral, context.numeral);
        assert_eq!(fs::read_to_string(&file_path).unwrap(), "outside edit");
        assert_eq!(
            execution_context_spaces_in(&path, DEFAULT_PROJECT_ID, assigned_task.id).unwrap()[0]
                .text,
            "outside edit"
        );
    }

    #[test]
    fn context_location_recovers_without_overwriting_external_files() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("contexts.sqlite3");
        test_initialize(&path).unwrap();
        let original = directory.path().join("original.txt");
        let context = create_context_space(
            &path,
            CreateContextSpace {
                name: "Recoverable".into(),
                file_path: original.to_string_lossy().into_owned(),
                text: Some("saved".into()),
            },
        )
        .unwrap();
        fs::write(&original, "external edit").unwrap();
        let unrelated = directory.path().join("unrelated.txt");
        fs::write(&unrelated, "unrelated").unwrap();
        let update = |target: &Path, revision| UpdateContextSpace {
            name: context.name.clone(),
            file_path: target.to_string_lossy().into_owned(),
            text: Some("recovered".into()),
            expected_revision: revision,
        };
        assert!(matches!(
            update_context_space(&path, context.id, update(&unrelated, 1)),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(fs::read_to_string(&unrelated).unwrap(), "unrelated");
        let relocated = directory.path().join("relocated.txt");
        let saved = update_context_space(&path, context.id, update(&relocated, 1)).unwrap();
        assert_eq!(saved.id, context.id);
        assert_eq!(saved.numeral, context.numeral);
        assert_eq!(fs::read_to_string(&original).unwrap(), "external edit");
        fs::remove_file(&relocated).unwrap();
        let repaired = directory.path().join("repaired.txt");
        let saved =
            update_context_space(&path, context.id, update(&repaired, saved.revision)).unwrap();
        assert_eq!(fs::read_to_string(&repaired).unwrap(), saved.text);
        connect(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_context_update BEFORE UPDATE ON context_spaces
             BEGIN SELECT RAISE(ABORT, 'simulated failed save'); END;",
            )
            .unwrap();
        let mut rejected = update(&repaired, saved.revision);
        rejected.text = Some("must not replace saved text".into());
        assert!(update_context_space(&path, context.id, rejected).is_err());
        assert_eq!(fs::read_to_string(&repaired).unwrap(), saved.text);
        assert_eq!(get_context_space(&path, context.id).unwrap(), saved);
    }

    #[test]
    fn running_context_assignments_cannot_change_retained_turn_history() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("contexts.sqlite3");
        test_initialize(&path).unwrap();
        let context = create_context_space(
            &path,
            CreateContextSpace {
                name: "Task context".into(),
                file_path: directory
                    .path()
                    .join("task.txt")
                    .to_string_lossy()
                    .into_owned(),
                text: Some("private context".into()),
            },
        )
        .unwrap();
        let task = create(&path, input("Context task")).unwrap();
        assign_context_space_in(
            &path,
            DEFAULT_PROJECT_ID,
            task.id,
            AssignContextSpace {
                context_space_id: context.id,
            },
        )
        .unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(admitted.id, task.id);
        assert!(matches!(
            unassign_context_space_in(&path, DEFAULT_PROJECT_ID, task.id, context.id),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            assign_context_space_in(
                &path,
                DEFAULT_PROJECT_ID,
                task.id,
                AssignContextSpace {
                    context_space_id: context.id,
                }
            ),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(
            task_context_spaces_in(&path, DEFAULT_PROJECT_ID, task.id)
                .unwrap()
                .context_spaces,
            vec![context.reference()]
        );
        finish_execution(
            &path,
            task.id,
            admitted.execution_attempt.unwrap(),
            true,
            "done",
            None,
            &[],
            false,
        )
        .unwrap();
        assert!(
            unassign_context_space_in(&path, DEFAULT_PROJECT_ID, task.id, context.id)
                .unwrap()
                .context_spaces
                .is_empty()
        );
    }
}
