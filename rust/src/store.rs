mod retire_workflows;
pub(crate) mod idle;
pub(crate) mod goal_recovery;
pub(crate) mod workspace_goals;
pub(crate) mod supervision;
pub mod completion_checks;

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

use crate::watchdog::{CONFIRM_MS, WatchClock, WatchDecision, WatchSample, StopState};
use crate::types::{
    AfkTaskDeletion, AssignContextSpace, ContextSpace, ContextSpaceList, ContextSpaceReference,
    ControlManagedAgent, CreateContextSpace, CreateManagedAgent, CreateTask, DEFAULT_PROJECT_ID,
    EffectCheckpoint, EffectClass, ExecutionState, GoalAttempt, GoalOutcome, GoalReport, LoopProgress, MAX_CONTEXT_TEXT_BYTES, ManagedAgent, ManagedAgentList,
    NativeTaskActivity, Patch, Project, ProjectGoals, ProjectParallelism, ReorderTasks, Status, Task, TaskConfig,
    TaskContextSpaceList, TaskKind, TaskLaneMove, TaskList, TaskStatusResult, TaskTriggerMode,
    UpdateContextSpace, UpdateManagedAgent, UpdateProjectGoals, UpdateTask, ValidationError, validate_prerequisite_ids,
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
    #[error("The project is at capacity or another run is using this task's execution slot.")]
    DoingConflict,
    #[error(
        "Wait for the current run to finish or stop it before editing this task or deleting a task that shares its agent."
    )]
    RunningConflict,
    #[error("Task description or attachments changed. Reopen the saved task before editing.")]
    TaskContentConflict,
    #[error("The task order changed. Reload the list before reordering tasks.")]
    OrderingConflict,
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Routing(#[from] crate::execution_support::ExecutionError),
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

const COLUMNS: &str = "id, title, description, model, space_id, space_name, task_kind, task_config_json, subtasks_json, status, execution_state, execution_error, execution_output, project_id, native_source_json, images_json, loop_progress_json, agent_id, prerequisite_ids_json, trigger_mode, subagents_json, recovery_origin_attempt IS NOT NULL, elapsed_ms, attempt_started_ms";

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
            "This task can start only when a Connection selects it.".into(),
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
           AND json_extract(d.snapshot,'$.choice')=a.choice_id)",
        params![task.id.to_string(), task.project_id.to_string()],
        |row| row.get(0),
    )?)
}

fn queue_admission_permitted_db(db: &Connection, task: &Task, manual_start: bool) -> Result<bool, StoreError> {
    supervision::require_current_task(db,task.id)?;
    // Moving a card, project Play, AFK and a new traversal cannot clear a
    // goal hold. Only the per-task Doing transaction may start a fresh cycle.
    let hold = db.query_row(
        "SELECT CASE
            WHEN g.replay_pending=1 AND (a.goal_scope_current IS NOT 1 OR a.worker_cancelled
                OR (g.disposition IN ('diagnostic_scheduled','repair_scheduled','prerequisite_wait') AND NOT EXISTS(
                    SELECT 1 FROM project_playback_intent WHERE project_id=?2 AND playing))
                OR EXISTS(SELECT 1 FROM unmet_goal_prerequisites w
                    WHERE w.task_id=g.task_id AND w.attempt_id=g.attempt_id)
                OR (a.source_decision_id IS NULL AND EXISTS(
                    SELECT 1 FROM connection_task_admissions WHERE task_id=g.task_id))) THEN 2
            WHEN g.replay_pending=1 AND a.source_decision_id IS NOT NULL
                AND NOT EXISTS(SELECT 1 FROM goal_retry_traversals v JOIN connection_task_admissions s
                    ON s.task_id=v.task_id AND s.decision_id=v.decision_id AND s.choice_id=v.choice_id
                    WHERE v.task_id=g.task_id AND v.attempt_id=g.attempt_id) THEN 2
            WHEN g.imported OR (g.disposition!='achieved' AND g.replay_pending=0) THEN 1 ELSE 0 END
         FROM task_goal_attempts g LEFT JOIN connection_task_attempts a
           ON a.task_id=g.task_id AND a.attempt_id=g.attempt_id
         WHERE g.task_id=?1 ORDER BY g.sequence DESC LIMIT 1",
        params![task.id.to_string(),task.project_id.to_string()], |r| r.get::<_, u8>(0),
    ).optional()?.unwrap_or(0);
    if hold != 0 && !manual_start {
        return Ok(false);
    }
    if hold == 2 {
        // Explicit per-task FIFO start is a fresh admission, not a retry of
        // a superseded traversal. Connection-only still has no manual entry.
        db.execute("UPDATE task_goal_attempts SET replay_pending=0 WHERE task_id=?1 AND replay_pending=1",
            [task.id.to_string()])?;
    }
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
        "SELECT prerequisite_ids_json FROM queue_current_tasks
         WHERE id=?1 AND project_id=?2 AND native_source_json IS NULL",
    )?;
    let project = task.project_id.to_string();
    while let Some(id) = pending.pop() {
        if id == task.id {
            return Err(ValidationError::new(
                "A task can't be its own prerequisite, even through another task.",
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
            serde_json::from_str(&raw).map_err(crate::execution_support::ExecutionError::from)?;
        validate_prerequisite_ids(&ids)?;
        pending.extend(
            ids.into_iter()
                .filter(|id| !visited.contains(id) || *id == task.id),
        );
    }
    Ok(())
}

/// Historical tasks with no goal report retain their existing Done semantics.
fn unresolved_prerequisites_db(db: &Connection, task: &Task) -> Result<Vec<Uuid>, StoreError> {
    if task.prerequisite_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM satisfied_prerequisites WHERE id=?1 AND project_id=?2)",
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
            "Task {} is blocked. These prerequisites aren't Done or haven't met their goals: {}",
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
                    elapsed_ms: observation.elapsed_ms,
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
        let (raw, running): (Option<String>, bool) = tx.query_row(
            "SELECT native_source_json,execution_state='running' FROM tasks WHERE id=?1 AND project_id=?2",
            params![task_id.to_string(), project_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?.ok_or(StoreError::NotFound)?;
        let Some(raw) = raw else {
            return Err(StoreError::Conflict(
                "Native prompt ledger references a managed task.".into(),
            ));
        };
        let previous: crate::types::NativeTaskSource =
            serde_json::from_str(&raw).map_err(crate::execution_support::ExecutionError::from)?;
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
        // Resuming a journal in a new pane occupation may publish new prompts,
        // but it does not transfer ownership of prompts already observed.
        if previous.agent_id != source.agent_id
            || previous.tab_id != source.tab_id
            || previous.session_file != source.session_file
            || previous.occupancy_id != source.occupancy_id
        {
            mark_native_task_offline(
                &tx,
                NativeRecord { id: task_id, project_id, source: previous, running },
                "The native prompt belongs to a different pane, session file or occupancy.",
            )?;
            continue;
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
             status=?8,execution_state=?9,execution_error=?10,execution_output=?11,native_source_json=?12,images_json=?13,subagents_json=?14,elapsed_ms=?15
             WHERE id=?1 AND project_id=?2 AND
             (title,description,model,space_id,space_name,status,execution_state,
              execution_error,execution_output,native_source_json,images_json,subagents_json,elapsed_ms)
             IS NOT (?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            params![task_id.to_string(), project_id.to_string(), observation.title, observation.description,
                observation.model, binding.workspace_id, binding.observed_name, observation.status.as_str(),
                observation.execution_state.as_str(), observation.execution_error, observation.execution_output,
                serde_json::to_string(source).map_err(crate::execution_support::ExecutionError::from)?,
                serde_json::to_string(&observation.images).map_err(crate::execution_support::ExecutionError::from)?,
                serde_json::to_string(&observation.subagents).expect("child evidence serializes"), observation.elapsed_ms],
        )?;
    }
    for task in native_records(&tx, Some(project_id), None)? {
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
    endpoint: Option<&str>,
    active: &[crate::native_tasks::NativeSessionKey],
    diagnostic: &str,
    failures: &[crate::native_tasks::SourceFailure],
) -> Result<(), StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let tasks = native_records(&tx, None, endpoint)?;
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

fn native_records(db: &Connection, project: Option<Uuid>, endpoint: Option<&str>) -> Result<Vec<NativeRecord>, StoreError> {
    // Reconciliation needs identities, not potentially large prompt/output bodies.
    let mut statement = db.prepare(
        "SELECT id,project_id,native_source_json,execution_state='running' FROM tasks
         WHERE native_source_json IS NOT NULL AND (?1 IS NULL OR project_id=?1)
           AND (?2 IS NULL OR json_extract(native_source_json,'$.endpoint')=?2)",
    )?;
    Ok(statement
        .query_map(params![project.map(|id| id.to_string()), endpoint], |row| {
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
        params![task.id.to_string(), serde_json::to_string(&source).map_err(crate::execution_support::ExecutionError::from)?],
    )?;
    Ok(())
}

/// Versions 4 and 5 preserve the native identity policy of 2 and 3 respectively,
/// but pre-checker binaries must never open them and substitute a model judgment.
pub(crate) fn supported_schema_version(db: &Connection) -> Result<i32, StoreError> {
    let raw: i32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let native_version = match raw {
        0..=3 => raw,
        4 => 2,
        5 => 3,
        _ => return Err(StoreError::ProjectConflict(format!(
            "Unsupported Trackr database schema version {raw}; no migration committed."
        ))),
    };
    let has_table: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='completion_enrollments')", [], |r| r.get(0))?;
    let enrolled = has_table && db.query_row("SELECT EXISTS(SELECT 1 FROM completion_enrollments)", [], |r| r.get::<_,bool>(0))?;
    if enrolled != matches!(raw, 4 | 5) {
        return Err(StoreError::ProjectConflict("Completion enrollment/schema inconsistency. No recovery or downgrade performed.".into()));
    }
    Ok(native_version)
}

/// Offline native cleanup may compare an existing source policy but never
/// enroll new endpoints. Call only under the exclusive backend database lock.
pub fn check_recovery_source_policy(path: &Path) -> Result<(), StoreError> {
    let db = connect(path)?;
    crate::native_sources::database_policy(&db, supported_schema_version(&db)?,
        &crate::native_sources::Authority::installation(), false, false)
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
    let legacy_configs = if table_sql.contains("'todo_list'")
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
            "DROP VIEW IF EXISTS goal_retry_traversals;
             DROP VIEW IF EXISTS unmet_goal_prerequisites;
             DROP VIEW IF EXISTS satisfied_prerequisites;
             DROP TRIGGER IF EXISTS task_goal_owner_model;
             DROP TRIGGER IF EXISTS task_goal_revoke_scope;
             DROP TRIGGER IF EXISTS task_goal_workspace;
             DROP TRIGGER IF EXISTS task_goal_checkpoint_source;
             DROP INDEX IF EXISTS tasks_single_doing;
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
        legacy_configs
    } else {
        Vec::new()
    };
    if !column_exists(&transaction, "tasks", "trigger_mode")? {
        transaction.execute(
            "ALTER TABLE tasks ADD COLUMN trigger_mode TEXT NOT NULL DEFAULT 'fifo'
             CHECK (trigger_mode IN ('fifo','fifo_entry_connection_only_exit','connection_only_entry_fifo_exit','connection_only'))",
            [],
        )?;
    }
    for column in ["elapsed_ms", "attempt_started_ms"] {
        if !column_exists(&transaction, "tasks", column)? {
            transaction.execute(&format!("ALTER TABLE tasks ADD COLUMN {column} INTEGER"), [])?;
        }
    }
    // Only a real claim starts a clock. After a backend restart there is no
    // trustworthy end for an open interval: do not count the offline gap.
    transaction.execute_batch(
        "UPDATE tasks SET attempt_started_ms=NULL WHERE attempt_started_ms IS NOT NULL;
         CREATE TRIGGER IF NOT EXISTS freeze_task_elapsed AFTER UPDATE OF execution_state ON tasks
         WHEN OLD.attempt_started_ms IS NOT NULL AND NEW.execution_state!='running'
         BEGIN
           UPDATE tasks SET attempt_started_ms=NULL,
             elapsed_ms=CASE WHEN ROUND(unixepoch('subsec')*1000)>=OLD.attempt_started_ms
               THEN CAST(ROUND(unixepoch('subsec')*1000) AS INTEGER)-OLD.attempt_started_ms END
             WHERE id=NEW.id;
         END;"
    )?;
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
    if !column_exists(&transaction, "projects", "goals")? {
        transaction.execute_batch(
            "ALTER TABLE projects ADD COLUMN goals TEXT NOT NULL DEFAULT '';
             ALTER TABLE projects ADD COLUMN goals_revision INTEGER NOT NULL DEFAULT 0 CHECK(goals_revision>=0);",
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
    crate::routing::initialize(&transaction)?;
    crate::usage::initialize(&transaction)?;
    crate::project_saves::initialize(&transaction)?;
    // Legacy Trackr databases have user_version 0. Inspect potentially large
    // archive blobs only once; a failed migration rolls back the stamp too.
    if version == 0 {
        crate::project_saves::repair_native_board_history(&transaction)?;
    }
    crate::interaction_migration::stored_json(&transaction)?;
    crate::questions::initialize(&transaction)?;
    crate::todos::initialize(&transaction)?;
    if version < 2 {
        retire_workflows::migrate(&transaction)?;
        transaction.pragma_update(None, "user_version", 2)?;
    }
    crate::presence::initialize(&transaction)?;
    crate::maintenance::initialize(&transaction)?;
    crate::inspection::draft::initialize(&transaction)?;
    crate::inspection::owner::initialize(&transaction)?;
    // The current attempt remembers the exact traversal it consumed. These
    // columns are never serialized or reconstructed from historical reports.
    for column in ["source_decision_id", "source_choice_id"] {
        if !column_exists(&transaction, "connection_task_attempts", column)? {
            transaction.execute(&format!("ALTER TABLE connection_task_attempts ADD COLUMN {column} TEXT"), [])?;
        }
    }
    for (column, ty) in [
        ("worker_dispatch", "TEXT"),
        ("worker_result", "TEXT"),
        ("worker_cancelled", "INTEGER NOT NULL DEFAULT 0"),
        ("worker_candidate", "TEXT"),
        ("worker_cleanup_verified", "INTEGER NOT NULL DEFAULT 0"),
        ("worker_watch", "TEXT"),
        ("worker_prior_turn", "INTEGER NOT NULL DEFAULT 0"),
        ("goal_scope_current", "INTEGER NOT NULL DEFAULT 0"),
        ("goal_detached_prerequisites_json", "TEXT NOT NULL DEFAULT '{}'"),
        ("goal_play_armed", "INTEGER NOT NULL DEFAULT 0"),
        ("effect_checkpoint_json", "TEXT"),
        ("diagnostic_readback", "INTEGER"),
        ("goal_play_generation", "INTEGER"),
    ] {
        if !column_exists(&transaction, "connection_task_attempts", column)? {
            transaction.execute(&format!("ALTER TABLE connection_task_attempts ADD COLUMN {column} {ty}"), [])?;
        }
    }
    // SQLite cannot widen an existing CHECK in place. Preserve every receipt
    // (including sequence, import and spent-grant links) in this transaction.
    let migrate_goals: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='task_goal_attempts'
            AND instr(sql,'''diagnostic_scheduled''')=0)", [], |r| r.get(0),
    )?;
    let previous_waits = migrate_goals && column_exists(&transaction, "task_goal_attempts", "wait_prerequisite_ids_json")?;
    if migrate_goals {
        transaction.execute_batch("CREATE TEMP TABLE previous_goal_attempts AS SELECT * FROM task_goal_attempts;
            DROP TABLE task_goal_attempts;")?;
    }
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS task_goal_attempts (
           sequence INTEGER PRIMARY KEY,
           task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
           attempt_id TEXT NOT NULL, report_json TEXT NOT NULL, execution_output TEXT NOT NULL,
           execution_succeeded INTEGER NOT NULL CHECK(execution_succeeded IN (0,1)), execution_error TEXT,
           disposition TEXT NOT NULL CHECK(disposition IN ('achieved','retry_scheduled','diagnostic_scheduled','repair_scheduled','prerequisite_wait','waiting','escalated')),
           replay_pending INTEGER NOT NULL DEFAULT 0 CHECK(replay_pending IN (0,1)),
           imported INTEGER NOT NULL DEFAULT 0 CHECK(imported IN (0,1)),
           replay_attempt_id TEXT,
           parent_attempt_id TEXT, effect_checkpoint_json TEXT, checkpoint_source_json TEXT, diagnostic_readback INTEGER CHECK(diagnostic_readback IN (0,1)),
           wait_prerequisite_ids_json TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(wait_prerequisite_ids_json)
             AND json_type(wait_prerequisite_ids_json)='array'
             AND (disposition='prerequisite_wait')=(json_array_length(wait_prerequisite_ids_json)>0)),
           UNIQUE(task_id,attempt_id)
         );
         CREATE INDEX IF NOT EXISTS task_goals_by_task ON task_goal_attempts(task_id,sequence);
         CREATE UNIQUE INDEX IF NOT EXISTS task_goal_continuation ON task_goal_attempts(task_id,replay_attempt_id)
           WHERE replay_attempt_id IS NOT NULL;
         DROP TRIGGER IF EXISTS task_goal_scope_edit;
         DROP TRIGGER IF EXISTS task_goal_context_attach;
         DROP TRIGGER IF EXISTS task_goal_context_detach;
         CREATE TRIGGER IF NOT EXISTS task_goal_revoke_scope AFTER UPDATE OF goal_scope_current ON connection_task_attempts
         WHEN OLD.goal_scope_current AND NOT NEW.goal_scope_current
         BEGIN
           UPDATE tasks SET execution_state='failed',
             execution_error='Pending goal continuation revoked: its original task, owner or context changed. Inspect historical evidence before an explicit new start.'
             WHERE id=NEW.task_id AND status!='done' AND execution_state='idle' AND EXISTS(
               SELECT 1 FROM task_goal_attempts WHERE task_id=NEW.task_id AND attempt_id=NEW.attempt_id AND replay_pending);
           UPDATE task_goal_attempts SET replay_pending=0 WHERE task_id=NEW.task_id AND attempt_id=NEW.attempt_id AND replay_pending;
         END;
         CREATE TRIGGER task_goal_scope_edit
         AFTER UPDATE OF title,description,images_json,agent_id,model,task_kind,task_config_json,trigger_mode,prerequisite_ids_json ON tasks
         WHEN OLD.title IS NOT NEW.title OR OLD.description IS NOT NEW.description
           OR OLD.images_json IS NOT NEW.images_json OR OLD.agent_id IS NOT NEW.agent_id
           OR OLD.model IS NOT NEW.model OR OLD.task_kind IS NOT NEW.task_kind
           OR OLD.task_config_json IS NOT NEW.task_config_json OR OLD.trigger_mode IS NOT NEW.trigger_mode
           OR (OLD.prerequisite_ids_json IS NOT NEW.prerequisite_ids_json AND NOT EXISTS(
               SELECT 1 FROM connection_task_attempts a WHERE a.task_id=NEW.id AND a.goal_scope_current
                 AND json_array_length(NEW.prerequisite_ids_json)<json_array_length(OLD.prerequisite_ids_json)
                 AND NEW.prerequisite_ids_json=(
                     SELECT json_group_array(p.value ORDER BY p.key) FROM json_each(OLD.prerequisite_ids_json) p
                     WHERE p.value NOT IN (SELECT key FROM json_each(a.goal_detached_prerequisites_json)))))
         BEGIN UPDATE connection_task_attempts SET goal_scope_current=0 WHERE task_id=NEW.id; END;
         CREATE TRIGGER IF NOT EXISTS task_goal_context_attach AFTER INSERT ON task_context_spaces
         BEGIN UPDATE connection_task_attempts SET goal_scope_current=0 WHERE task_id=NEW.task_id; END;
         CREATE TRIGGER IF NOT EXISTS task_goal_context_detach AFTER DELETE ON task_context_spaces
         BEGIN UPDATE connection_task_attempts SET goal_scope_current=0 WHERE task_id=OLD.task_id; END;
         CREATE TRIGGER IF NOT EXISTS task_goal_context_revision AFTER UPDATE ON context_spaces
         WHEN OLD.revision != NEW.revision OR OLD.file_sha256 != NEW.file_sha256
         BEGIN UPDATE connection_task_attempts SET goal_scope_current=0
           WHERE task_id IN (SELECT task_id FROM task_context_spaces WHERE context_space_id=NEW.id); END;
         CREATE TRIGGER IF NOT EXISTS task_goal_owner_model AFTER UPDATE OF model ON managed_agents WHEN OLD.model != NEW.model
         BEGIN UPDATE connection_task_attempts SET goal_scope_current=0
           WHERE task_id IN (SELECT id FROM tasks WHERE agent_id=NEW.id); END;"
    )?;
    if migrate_goals {
        let waits = if previous_waits { "wait_prerequisite_ids_json" } else { "'[]'" };
        transaction.execute_batch(&format!("INSERT INTO task_goal_attempts(
                sequence,task_id,attempt_id,report_json,execution_output,execution_succeeded,execution_error,
                disposition,replay_pending,imported,replay_attempt_id,wait_prerequisite_ids_json,parent_attempt_id)
            SELECT p.sequence,p.task_id,p.attempt_id,p.report_json,p.execution_output,p.execution_succeeded,p.execution_error,
                p.disposition,p.replay_pending,p.imported,p.replay_attempt_id,{waits},(SELECT prev.attempt_id FROM previous_goal_attempts prev
                    WHERE prev.task_id=p.task_id AND prev.replay_attempt_id=p.attempt_id)
                FROM previous_goal_attempts p;
            DROP TABLE previous_goal_attempts;"))?;
        transaction.execute_batch("
            UPDATE tasks SET status='todo',execution_state='failed',
                execution_error='Pre-upgrade continuation lacks a bound scope. Read its recorded evidence and inspect current effects before any explicit individual start.'
              WHERE status!='done' AND execution_state!='running' AND id IN
                (SELECT g.task_id FROM task_goal_attempts g WHERE g.replay_pending AND NOT EXISTS(
                    SELECT 1 FROM connection_task_attempts a WHERE a.task_id=g.task_id AND a.attempt_id=g.attempt_id AND a.goal_scope_current));
            UPDATE task_goal_attempts AS g SET replay_pending=0 WHERE g.replay_pending AND NOT EXISTS(
                SELECT 1 FROM connection_task_attempts a WHERE a.task_id=g.task_id AND a.attempt_id=g.attempt_id AND a.goal_scope_current);")?;
    }
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS project_playback_intent (
            project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE
         );
         CREATE TABLE IF NOT EXISTS task_worker_incidents (
            task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            attempt_id TEXT NOT NULL,
            first_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL, deadline_ms INTEGER NOT NULL,
            first_failure TEXT NOT NULL, observation TEXT NOT NULL, detail TEXT NOT NULL,
            runtime_id TEXT, cleanup_phase TEXT, progress TEXT NOT NULL,
            play_generation INTEGER NOT NULL, retry_spent INTEGER NOT NULL,
            escalated_ms INTEGER, resolved_ms INTEGER, disposition TEXT,
            PRIMARY KEY(task_id,attempt_id)
         );
         CREATE TABLE IF NOT EXISTS worker_runtime_cleanup (
            runtime_id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            stop_requested_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL,
            decision TEXT NOT NULL, detail TEXT NOT NULL
         );",
    )?;
    transaction.execute_batch("CREATE TABLE IF NOT EXISTS recovery_owner_turns(
        operation TEXT PRIMARY KEY,task_id TEXT NOT NULL,attempt_id TEXT NOT NULL,play_generation INTEGER NOT NULL,
        state TEXT NOT NULL,inspected INTEGER NOT NULL DEFAULT 0,requested INTEGER NOT NULL DEFAULT 0,
        verified INTEGER NOT NULL DEFAULT 0,diagnostic TEXT,UNIQUE(task_id,attempt_id),
        FOREIGN KEY(task_id,attempt_id) REFERENCES task_worker_incidents(task_id,attempt_id) ON DELETE CASCADE);")?;
    if !column_exists(&transaction, "recovery_owner_turns", "backend_incarnation")? {
        transaction.execute_batch("ALTER TABLE recovery_owner_turns ADD COLUMN backend_incarnation TEXT;
            ALTER TABLE recovery_owner_turns ADD COLUMN resumptions INTEGER NOT NULL DEFAULT 0;")?;
    }
    goal_recovery::initialize(&transaction)?;
    idle::initialize(&transaction)?;
    if !column_exists(&transaction,"tasks","recovery_origin_attempt")? {
        transaction.execute("ALTER TABLE tasks ADD COLUMN recovery_origin_attempt TEXT",[])?;
    }
    transaction.execute_batch("CREATE VIEW IF NOT EXISTS satisfied_prerequisites AS
        SELECT id,project_id FROM tasks WHERE native_source_json IS NULL AND status='done' AND execution_state!='failed'
          AND COALESCE((SELECT disposition='achieved' FROM task_goal_attempts WHERE task_id=tasks.id ORDER BY sequence DESC LIMIT 1),1);")?;
    // A conditional repair needs actual success, not just manual Done. Only the
    // same pending attempt may use a success witnessed before its input was deleted.
    transaction.execute_batch("CREATE VIEW IF NOT EXISTS unmet_goal_prerequisites AS
        SELECT g.task_id,g.attempt_id,w.value AS prerequisite_id
        FROM task_goal_attempts g JOIN tasks t ON t.id=g.task_id
        LEFT JOIN connection_task_attempts a ON a.task_id=g.task_id AND a.attempt_id=g.attempt_id,
             json_each(g.wait_prerequisite_ids_json) w
        WHERE g.replay_pending AND NOT g.imported AND g.disposition='prerequisite_wait'
          AND NOT EXISTS(SELECT 1 FROM satisfied_prerequisites s JOIN tasks fact ON fact.id=s.id
              WHERE s.id=w.value AND s.project_id=t.project_id AND fact.execution_state='succeeded')
          AND NOT EXISTS(SELECT 1 FROM json_each(a.goal_detached_prerequisites_json)
              WHERE key=w.value AND value=1);")?;
    if !column_exists(&transaction,"recovery_owner_turns","answer_turn")? {
        transaction.execute("ALTER TABLE recovery_owner_turns ADD COLUMN answer_turn INTEGER NOT NULL DEFAULT 0",[])?;
    }
    if !column_exists(&transaction, "task_worker_incidents", "watch_json")? {
        transaction.execute("ALTER TABLE task_worker_incidents ADD COLUMN watch_json TEXT", [])?;
    }
    if !column_exists(&transaction, "task_worker_incidents", "first_cleanup_failure")? {
        transaction.execute("ALTER TABLE task_worker_incidents ADD COLUMN first_cleanup_failure TEXT", [])?;
    }
    // A hold may begin AND end between two observations. Invalidate the
    // stranded interval at the durable policy boundary, not just on a tick.
    for (name, event, when, scope) in [
        ("maintenance", "UPDATE OF operation_id ON maintenance", "OLD.operation_id IS NOT NEW.operation_id", "1"),
        ("quota", "UPDATE ON usage_guard",
            "OLD.enabled!=NEW.enabled OR OLD.five_hour_percent!=NEW.five_hour_percent OR OLD.weekly_percent!=NEW.weekly_percent
             OR EXISTS(SELECT 1 FROM json_each(OLD.windows_json) WHERE json_extract(value,'$.blocking'))
              != EXISTS(SELECT 1 FROM json_each(NEW.windows_json) WHERE json_extract(value,'$.blocking'))", "1"),
        ("owner_pause", "UPDATE OF paused ON managed_agents", "OLD.paused!=NEW.paused",
            "task_id IN (SELECT id FROM tasks WHERE project_id=NEW.project_id AND agent_id=NEW.id)"),
        ("question", "INSERT ON shared_questions", "NEW.status='pending'", "task_id=NEW.task_id"),
        ("answer", "UPDATE OF status ON shared_questions", "NEW.status!=OLD.status", "task_id=NEW.task_id"),
    ] {
        transaction.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS watch_gate_{name} AFTER {event} WHEN {when}
             BEGIN UPDATE connection_task_attempts SET worker_watch=CASE WHEN json_extract(worker_watch,'$.stop') IS NULL
               THEN json_set(worker_watch,'$.since_ms',NULL,'$.confirm_ms',NULL)
               ELSE json_set(worker_watch,'$.inhibited',json('true')) END
             WHERE worker_watch IS NOT NULL AND {scope}; END;"
        ))?;
    }
    for (column, ty) in [("playing", "INTEGER NOT NULL DEFAULT 1"), ("generation", "INTEGER NOT NULL DEFAULT 1")] {
        if !column_exists(&transaction, "project_playback_intent", column)? {
            transaction.execute(&format!("ALTER TABLE project_playback_intent ADD COLUMN {column} {ty}"), [])?;
        }
    }
    transaction.execute_batch(
        "CREATE VIEW IF NOT EXISTS goal_retry_traversals AS
         SELECT a.task_id,a.attempt_id,d.id AS decision_id,a.source_choice_id AS choice_id
         FROM connection_task_attempts a JOIN tasks t ON t.id=a.task_id
         JOIN connection_decisions d ON d.id=a.source_decision_id
         JOIN connections c ON c.id=d.connection_id AND c.project_id=t.project_id
         WHERE c.enabled=1 AND d.status='resolved'
           AND json_extract(d.snapshot,'$.choice')=a.source_choice_id
           AND json_extract(d.snapshot,'$.revision')=c.revision;"
    )?;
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
    workspace_goals::initialize(&transaction)?;
    supervision::initialize(&transaction)?;
    completion_checks::initialize(&transaction)?;
    transaction.execute_batch("CREATE TRIGGER IF NOT EXISTS task_goal_workspace AFTER UPDATE ON project_workspace_bindings
        WHEN OLD.endpoint IS NOT NEW.endpoint
          OR json_extract(OLD.binding,'$.durable_id') IS NOT json_extract(NEW.binding,'$.durable_id')
          OR json_extract(OLD.binding,'$.cwd') IS NOT json_extract(NEW.binding,'$.cwd')
        BEGIN UPDATE connection_task_attempts SET goal_scope_current=0
          WHERE task_id IN (SELECT id FROM tasks WHERE project_id=NEW.project_id); END;")?;
    transaction.execute_batch("CREATE TRIGGER IF NOT EXISTS task_goal_checkpoint_source AFTER INSERT ON task_goal_attempts
        WHEN NOT NEW.imported AND (NEW.effect_checkpoint_json IS NOT NULL OR NEW.diagnostic_readback IS NOT NULL)
        BEGIN UPDATE task_goal_attempts SET checkpoint_source_json=(
            SELECT json_object('run',json_extract(a.worker_dispatch,'$.run'),'runtime',json_extract(a.worker_dispatch,'$.runtime.identity.id'),
                'owner',t.agent_id,'model',COALESCE(m.model,t.model),'root',json_extract(w.binding,'$.cwd'),
                'workspace',json_extract(w.binding,'$.durable_id'),'decision',a.source_decision_id,'choice',a.source_choice_id)
            FROM connection_task_attempts a JOIN tasks t ON a.task_id=t.id
            LEFT JOIN managed_agents m ON m.id=t.agent_id JOIN project_workspace_bindings w ON w.project_id=t.project_id
            WHERE a.task_id=NEW.task_id AND a.attempt_id=NEW.attempt_id)
            WHERE sequence=NEW.sequence; END;")?;
    crate::native_sources::database_policy(&transaction, version,
        &crate::native_sources::Authority::installation(), check_integrity, true)?;
    // Bindings capture the original workspace evidence before task configs are normalized.
    for (rowid, config) in legacy_configs {
        transaction.execute(
            "UPDATE tasks SET task_config_json=?1 WHERE rowid=?2",
            params![config, rowid],
        )?;
    }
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
    delete_project_if(path, id, None)
}

/// Recheck the completed source snapshot *in the deletion transaction*. An
/// executor reconciliation may have restored a workspace while its queue was
/// shutting down, or a previously empty seed may have acquired work.
pub(crate) fn retire_workspace(path: &Path, id: Uuid, endpoint: &str, allow_seed: bool) -> Result<Option<Uuid>, StoreError> {
    delete_project_if(path, id, Some((endpoint, allow_seed)))
}

fn delete_project_if(path: &Path, id: Uuid, authority: Option<(&str, bool)>) -> Result<Option<Uuid>, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let project = crate::project_binding::project_db(&transaction, id)?;
    completion_checks::require_removable_db(&transaction,id)?;
    if let Some((endpoint, allow_seed)) = authority {
        let binding = &project.workspace_binding;
        let absent = binding.status == crate::types::WorkspaceBindingStatus::Missing
            && binding.endpoint.as_deref() == Some(endpoint);
        if !absent && !(allow_seed && crate::project_binding::is_empty_seed_db(&transaction, id)?) {
            return Err(StoreError::ProjectConflict("Workspace membership changed before removal. Trackr kept the history.".into()));
        }
    }
    crate::todos::require_no_pending_db(&transaction, id)
        .map_err(|error| StoreError::ProjectConflict(error.to_string()))?;
    if project
        .workspace_binding
        .operation
        .as_ref()
        .is_some_and(|operation| matches!(operation.state.as_str(), "pending" | "uncertain"))
    {
        return Err(StoreError::ProjectConflict(
            "Resolve the pending workspace operation before deleting its history.".into(),
        ));
    }
    let retained: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM project_session_provenance WHERE project_id=?1 AND active=1) OR EXISTS(SELECT 1 FROM project_managed_runtimes WHERE project_id=?1)",
    [id.to_string()],|row|row.get(0))?;
    if retained {
        return Err(StoreError::ProjectConflict(
            "Session cleanup is incomplete. Trackr needs to keep the ownership records.".into(),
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
    "DELETE FROM project_import_archives WHERE project_id=?1".into(),
    "DELETE FROM imported_dialog_bindings WHERE project_id=?1".into(),
    "DELETE FROM presence_deferred_tasks WHERE task_id IN (SELECT id FROM tasks WHERE project_id=?1)".into(),
    "DELETE FROM afk_task_deletions WHERE project_id=?1".into(),
    "DELETE FROM native_task_prompts WHERE project_id=?1".into(),
    "DELETE FROM native_task_sessions WHERE project_id=?1".into(),
    "DELETE FROM native_agent_deletions WHERE project_id=?1".into(),
    "DELETE FROM task_goal_attempts WHERE task_id IN (SELECT id FROM tasks WHERE project_id=?1)".into(),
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

pub(crate) fn project_goals(path: &Path, id: Uuid) -> Result<ProjectGoals, StoreError> {
    connect(path)?
        .query_row("SELECT goals,goals_revision FROM projects WHERE id=?1", [id.to_string()], |row| {
            Ok(ProjectGoals { goals: row.get(0)?, revision: row.get(1)? })
        })
        .optional()?
        .ok_or(StoreError::ProjectNotFound)
}

pub(crate) fn set_project_goals(path: &Path, id: Uuid, input: UpdateProjectGoals) -> Result<ProjectGoals, StoreError> {
    workspace_goals::save(path, id, input, None)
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
        "SELECT EXISTS(SELECT 1 FROM connection_generations WHERE project_id=?1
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
            "This project already has {count} managed agents. Set the agent limit to at least {count}."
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

pub(crate) fn annotate_hierarchy(
    path: &Path,
    scope: Option<Uuid>,
    hierarchy: &mut crate::types::HerdrHierarchy,
) -> Result<(), StoreError> {
    let db = connect(path)?;
    for i in 0..hierarchy.agents.len() {
        let agent = &hierarchy.agents[i];
        let owner = match (agent.occupancy_id, agent.native_session_file.as_deref()) {
            (Some(occupancy), Some(file)) if agent.id == agent.pane_id => {
                let mut sources = hierarchy.workspaces.iter().filter(|s| s.id == agent.workspace_id);
                match sources.next().and_then(|s| Some((s, s.native_durable_id?))) {
                    Some((s, durable)) if sources.next().is_none()
                        && !hierarchy.workspaces.iter().any(|other| other.id != s.id && other.native_durable_id == Some(durable))
                        && !hierarchy.agents.iter().enumerate().any(|(j, other)| i != j
                            && (other.pane_id == agent.pane_id || other.occupancy_id == Some(occupancy)
                                || other.native_session_file.as_deref() == Some(file))) =>
                        registered_pane_owner(&db, scope, &s.endpoint, &s.server_incarnation,
                            durable, &s.id, &agent.pane_id, &agent.tab_id, file, occupancy)?,
                    _ => None,
                }
            }
            _ => None,
        };
        hierarchy.agents[i].managed_agent_id = owner;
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
    Ok(crate::executor::inspection::annotate_native_context(path, &db, scope, hierarchy)?)
}

/// A roster projection, not an editor grant. A live slot and its separately
/// retained registration must agree with one *current* native occupation.
/// Names, task state and a historical journal alone are never join keys.
pub(crate) fn registered_pane_owner(
    db: &Connection, scope: Option<Uuid>, endpoint: &str, incarnation: &str, durable: Uuid,
    workspace: &str, pane: &str, tab: &str, file: &str, occupancy: Uuid,
) -> Result<Option<Uuid>, StoreError> {
    if occupancy.is_nil() || durable.is_nil() || !Path::new(file).is_absolute() { return Ok(None); }
    let mut q = db.prepare_cached(
        "SELECT a.id,r.slot_key,json_extract(r.evidence,'$.root'),json_extract(r.evidence,'$.shell'),
                json_extract(r.evidence,'$.identity.boot')
         FROM project_managed_runtimes r JOIN project_managed_sessions s USING(project_id,slot_key)
         JOIN managed_agents a ON a.project_id=r.project_id AND a.deleted=0 AND
             (r.slot_key='agent:'||a.id OR r.slot_key GLOB 'agent:'||a.id||':task:*')
         JOIN project_workspace_bindings b ON b.project_id=r.project_id
         WHERE (?1 IS NULL OR a.project_id=?1)
         AND b.endpoint=?2 AND b.incarnation=?3 AND b.workspace_id=?4
         AND json_extract(b.binding,'$.durable_id')=?5 AND json_extract(b.binding,'$.status')='ready'
         AND json_extract(r.evidence,'$.phase')='running' AND json_extract(s.evidence,'$.phase')='running'
         AND json_extract(r.evidence,'$.identity')=json_extract(s.evidence,'$.identity')
         AND json_extract(r.evidence,'$.identity.project')=r.project_id
         AND json_extract(r.evidence,'$.identity.slot')=r.slot_key AND json_extract(r.evidence,'$.identity.id')=r.runtime_id
         AND json_extract(r.evidence,'$.identity.endpoint')=?2 AND json_extract(r.evidence,'$.identity.incarnation')=?3
         AND json_extract(r.evidence,'$.identity.workspace_durable_id')=?5 AND json_extract(r.evidence,'$.identity.occupancy_id')=?9
         AND json_extract(r.evidence,'$.workspace')=?4 AND json_extract(s.evidence,'$.workspace')=?4
         AND json_extract(r.evidence,'$.pane')=?6 AND json_extract(s.evidence,'$.pane')=?6
         AND json_extract(r.evidence,'$.tab')=?7 AND json_extract(s.evidence,'$.tab')=?7
         AND json_extract(r.evidence,'$.session_file')=?8 AND json_extract(s.evidence,'$.session_file')=?8
         AND json_extract(r.evidence,'$.session')=json_extract(s.evidence,'$.session') AND length(json_extract(r.evidence,'$.session'))>0
         AND json_extract(r.evidence,'$.shell')=json_extract(s.evidence,'$.shell')
         AND json_extract(r.evidence,'$.root')=json_extract(s.evidence,'$.root')
         AND EXISTS(SELECT 1 FROM json_each(r.processes) WHERE value=json_extract(r.evidence,'$.root'))
         AND NOT EXISTS(SELECT 1 FROM pending_native_exits x WHERE x.runtime_id=r.runtime_id)
         AND NOT EXISTS(SELECT 1 FROM project_managed_runtimes other WHERE other.runtime_id!=r.runtime_id AND
             json_extract(other.evidence,'$.identity.endpoint')=?2 AND json_extract(other.evidence,'$.identity.incarnation')=?3
             AND (json_extract(other.evidence,'$.pane')=?6 OR json_extract(other.evidence,'$.session_file')=?8
                  OR json_extract(other.evidence,'$.identity.occupancy_id')=?9
                  OR json_extract(other.evidence,'$.root')=json_extract(r.evidence,'$.root')))"
    )?;
    let mut rows = q.query(params![scope.map(|s| s.to_string()), endpoint, incarnation, workspace,
        durable.to_string(), pane, tab, file, occupancy.to_string()])?;
    let Some(row) = rows.next()? else { return Ok(None) };
    let Some(id) = row.get::<_, String>(0)?.parse::<Uuid>().ok().filter(|id| !id.is_nil()) else { return Ok(None) };
    let slot = row.get_ref(1)?.as_str().unwrap_or("");
    let local = slot.split_once(":task:").and_then(|(_,t)| t.parse::<Uuid>().ok()).filter(|t| !t.is_nil());
    if Task::slot_key(Some(id), None, local) != slot { return Ok(None); }
    let process = |column| -> rusqlite::Result<Option<crate::process::ProcessIdentity>> {
        Ok(row.get_ref(column)?.as_str().ok().and_then(|raw| serde_json::from_str(raw).ok()))
    };
    let (Some(root), Some(shell)) = (process(2)?, process(3)?) else { return Ok(None) };
    let boot = row.get::<_, Option<String>>(4)?;
    if rows.next()?.is_some() || root == shell || !shell.alive() || !root.alive()
        || !boot.is_some_and(|boot| fs::read_to_string("/proc/sys/kernel/random/boot_id").is_ok_and(|s| s.trim() == boot)) {
        return Ok(None);
    }
    Ok(Some(id))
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
    // Ownership protection also matches incomplete/provenance-only records.
    // Those do not authorize focus: require one exact running, nondeleted owner.
    let conflict = || StoreError::ProjectConflict(
        "Trackr can't safely focus this native agent because its current owner couldn't be verified.".into(),
    );
    let occupancy = witness.occupancy_id.ok_or_else(conflict)?;
    let file = witness.session_file();
    let (claims, named): (i64, Option<bool>) = db.query_row(
        "SELECT count(*), CASE WHEN count(*)=1 AND min(
            r.project_id=?1 AND json_extract(evidence,'$.workspace')=?4 AND json_extract(evidence,'$.pane')=?5
            AND json_extract(evidence,'$.tab')=?6 AND json_extract(evidence,'$.phase')='running'
            AND json_extract(evidence,'$.name')=?7 AND json_extract(evidence,'$.session_file')=?8
            AND json_extract(evidence,'$.identity.occupancy_id')=?9
            AND NOT EXISTS (SELECT 1 FROM pending_native_exits e WHERE e.project_id=r.project_id
                AND (r.slot_key=e.slot_key OR r.slot_key GLOB e.slot_key||':task:*'))
         ) THEN min(r.slot_key GLOB 'agent:*') END
         FROM project_managed_runtimes r WHERE json_extract(evidence,'$.identity.endpoint')=?2
         AND json_extract(evidence,'$.identity.incarnation')=?3
         AND (json_extract(evidence,'$.pane')=?5 OR json_extract(evidence,'$.session_file')=?8
              OR json_extract(evidence,'$.identity.occupancy_id')=?9)",
        params![project.to_string(), endpoint, incarnation, witness.workspace_id, witness.pane_id,
            witness.tab_id, witness.name, file, occupancy.to_string()], |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if claims == 0 && !native_agent_is_owned_db(&db, endpoint, incarnation, &witness.workspace_id,
        &witness.pane_id, &witness.tab_id, file)? {
        return Ok(()); // An independent, freshly witnessed live native occupation.
    }
    if named.ok_or_else(conflict)? && registered_pane_owner(
        &db, Some(project), endpoint, incarnation, witness.durable_id, &witness.workspace_id,
        &witness.pane_id, &witness.tab_id, file.ok_or_else(conflict)?, occupancy,
    )?.is_none() {
        return Err(conflict());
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
               OR json_extract(r.evidence,'$.session_file')=?6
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
            "You've reached the managed agent limit ({count}/{limit}). Raise the project agent limit to create another agent."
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
    insert_managed_agent(path, project_id, input, None)
}

pub(crate) fn insert_managed_agent(
    path: &Path, project_id: Uuid, input: CreateManagedAgent,
    native_binding: Option<&crate::types::WorkspaceBinding>,
) -> Result<ManagedAgent, StoreError> {
    let input = input.normalize()?;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_agent_capacity_db(&tx, project_id)?;
    if let Some(binding) = native_binding
        && crate::project_binding::require_ready_db(&tx, project_id)?.workspace_binding != *binding {
        return Err(StoreError::ProjectConflict("Native launch lost its captured project binding.".into()));
    }
    let agent = ManagedAgent {
        id: Uuid::new_v4(),
        project_id,
        name: input.name,
        model: input.model,
        color: input.color,
        paused: false,
    };
    tx.execute(
        "INSERT INTO managed_agents(id,project_id,name,model,color,paused,provision_pending) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![
            agent.id.to_string(),
            project_id.to_string(),
            agent.name,
            agent.model,
            agent.color,
            agent.paused,
            // A native launch has one live caller, not a durable instruction to
            // create another terminal after a crash or source incarnation change.
            native_binding.is_none(),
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
            "Trackr couldn't confirm the selected model for all of this agent's retained sessions.".into(),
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
    // native messages and attempt/history snapshots stay intact.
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
            "Wait for Trackr to clean up this managed agent's native session before deleting the agent.".into(),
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
            "Choose the same model as the task's assigned managed agent.",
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
        return Err(ValidationError::new("A context space already uses this name. Choose another name.").into());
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
                    "The context file is missing. Enter text to create a new file.",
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
        return Err(ValidationError::new("A context space already uses this name. Choose another name.").into());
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
                "The context file changed outside Trackr. To keep those changes, reload the file with text:null or save to a different location.".into(),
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
                "Assigned context {} ({}) changed outside Trackr. Reload or save it before starting the task.",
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
            "Select the context file itself, not a symbolic link to it."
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
    snapshot_in_at(path, project_id, None)
}

/// Sample open admission intervals only when projecting the board, never when
/// comparing or serializing durable task state for the scheduler.
pub(crate) fn snapshot_in_at(path: &Path, project_id: Uuid, sampled_at: Option<u64>) -> Result<TaskList, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let snapshot = snapshot_db_in(&transaction, project_id, sampled_at)?;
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
    crate::execution_support::now_ms().min(i64::MAX as u64) as i64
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
        let task = serde_json::from_str(&raw).map_err(crate::execution_support::ExecutionError::from)?;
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

fn snapshot_db_in(connection: &Connection, project_id: Uuid, sampled_at: Option<u64>) -> Result<TaskList, StoreError> {
    let ordering_version = ordering_version(connection, project_id)?;
    let mut tasks = {
        let mut statement = connection.prepare(&format!(
            "SELECT {COLUMNS} FROM tasks WHERE project_id=?1 ORDER BY ordering_position, rowid"
        ))?;
        statement
            .query_map([project_id.to_string()], |row| task_from_row_at(row, sampled_at))?
            .collect::<Result<Vec<_>, _>>()?
    };
    if tasks.iter().any(|task| !task.prerequisite_ids.is_empty()) {
        let done:HashSet<Uuid>=connection.prepare("SELECT id FROM satisfied_prerequisites WHERE project_id=?1")?
            .query_map([project_id.to_string()],|r|stored_uuid(row_text(r,0)?))?.collect::<rusqlite::Result<_>>()?;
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

/// Check the narrow ordering projection, not a boardful of task bodies/attachments.
/// The first pass allows no missing, duplicated or foreign identities. The second
/// compares the other *managed* IDs, since fixed native slots can lie between them.
fn validate_order_db(
    db: &Connection, project_id: Uuid, input: &ReorderTasks,
) -> Result<bool, StoreError> {
    if ordering_version(db, project_id)? != input.expected_version {
        return Err(StoreError::OrderingConflict);
    }
    let mut statement = db.prepare(
        "SELECT id,native_source_json IS NOT NULL FROM tasks WHERE project_id=?1 ORDER BY ordering_position,rowid",
    )?;
    let order = statement.query_map([project_id.to_string()], |row| {
        Ok((stored_uuid(row_text(row, 0)?)?, row.get::<_, bool>(1)?))
    })?.collect::<Result<Vec<_>, _>>()?;
    if order.iter().map(|(id, _)| id).eq(&input.task_ids) {
        return Ok(false);
    }
    let requested: HashSet<_> = input.task_ids.iter().copied().collect();
    if requested.len() != input.task_ids.len()
        || requested.len() != order.len()
        || order.iter().any(|(id, _)| !requested.contains(id))
    {
        return Err(ValidationError::new(
            "task_ids must contain every task in this project exactly once",
        )
        .into());
    }
    let slots = order.iter().zip(&input.task_ids);
    if slots.clone().any(|((id, native), next)| *native && id != next) {
        return Err(StoreError::Conflict(
            "Native observations must remain at their existing positions.".into(),
        ));
    }
    if let Some(mv) = &input.lane_move {
        let managed = slots.clone().filter(|((_, native), _)| !*native);
        if managed.clone().map(|((id, _), _)| id).filter(|id| **id != mv.task_id)
            .ne(managed.map(|(_, id)| id).filter(|id| **id != mv.task_id))
        {
            return Err(ValidationError::new(
                "lane_move may not reorder managed tasks other than task_id",
            ).into());
        }
    }
    Ok(true)
}

struct LaneSource {
    agent_id: Option<Uuid>,
    model: Option<String>,
    space_id: Option<String>,
    local: bool,
}

fn validate_lane_target(
    db: &Connection, project_id: Uuid, mv: &TaskLaneMove,
) -> Result<LaneSource, StoreError> {
    let (source, native, kind, active) = db.query_row(
        "SELECT agent_id,model,space_id,EXISTS(SELECT 1 FROM task_context_spaces WHERE task_id=t.id),
             native_source_json IS NOT NULL,task_kind,status='doing' OR execution_state='running'
         FROM tasks t WHERE project_id=?1 AND id=?2",
        params![project_id.to_string(), mv.task_id.to_string()],
        |row| {
            let source = LaneSource {
                agent_id: row.get_ref(0)?.as_str_or_null().map_err(|_| rusqlite::Error::InvalidQuery)?
                    .map(stored_uuid).transpose()?,
                model: row.get(1)?, space_id: row.get(2)?, local: row.get(3)?,
            };
            let kind = TaskKind::parse(row_text(row, 5)?).ok_or(rusqlite::Error::InvalidQuery)?;
            Ok((source, row.get::<_, bool>(4)?, kind, row.get::<_, bool>(6)?))
        },
    ).optional()?.ok_or(StoreError::NotFound)?;
    if native {
        return Err(StoreError::Conflict("Native prompt observations are read-only.".into()));
    }
    if !kind.owns_agent() {
        return Err(ValidationError::new("Human-only tasks cannot change agent lanes.").into());
    }
    if active {
        return Err(StoreError::RunningConflict);
    }
    if source.agent_id != mv.expected_agent_id {
        return Err(StoreError::Conflict("Task owner changed; refresh before moving.".into()));
    }
    if source.agent_id == Some(mv.agent_id) {
        return Err(ValidationError::new("lane_move requires a different named owner").into());
    }
    crate::types::validate_model(&mv.model)?;
    let model_matches: bool = db.query_row(
        "SELECT model=?3 FROM managed_agents WHERE project_id=?1 AND id=?2 AND deleted=0",
        params![project_id.to_string(), mv.agent_id.to_string(), mv.model], |row| row.get(0),
    ).optional()?.ok_or(StoreError::ManagedAgentNotFound)?;
    if !model_matches {
        return Err(StoreError::ManagedAgentConflict(
            "Destination model changed; refresh before moving.".into(),
        ));
    }
    crate::routing::protect_task_decisions_db(db, project_id, mv.task_id)?;
    Ok(source)
}

pub(crate) fn lane_move_scope_in(
    path: &Path, project_id: Uuid, input: &ReorderTasks, mv: &TaskLaneMove,
) -> Result<Project, StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction()?;
    validate_order_db(&tx, project_id, input)?;
    validate_lane_target(&tx, project_id, mv)?;
    Ok(crate::project_binding::require_ready_db(&tx, project_id)?)
}

/// A board move is not permission to close a conversation or to switch a running
/// model. Only release a task's corroborated reference, never the underlying slot.
fn detach_lane_session(
    tx: &rusqlite::Transaction<'_>, source: &LaneSource, mv: &TaskLaneMove, project: &Project,
) -> Result<(), StoreError> {
    let id = mv.task_id.to_string();
    let scope = project.id.to_string();
    let binding = &project.workspace_binding;
    if source.space_id != binding.workspace_id {
        return Err(StoreError::ProjectConflict("Task is not bound to the current workspace.".into()));
    }
    let local = source.local.then_some(mv.task_id);
    let old = Task::slot_key(source.agent_id, source.model.as_deref(), local);
    let root = format!("agent:{}", mv.agent_id);
    let child;
    let dest = if local.is_some() {
        child = Task::slot_key(Some(mv.agent_id), Some(&mv.model), local);
        &child
    } else {
        &root
    };
    let blocked: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM question_bindings WHERE task_id=?2)
         OR EXISTS(SELECT 1 FROM shared_questions WHERE task_id=?2 AND status='pending')
         OR EXISTS(SELECT 1 FROM pending_native_exits WHERE project_id=?1 AND
             (slot_key IN (?3,?4,?5) OR ?3=slot_key||':task:'||?2))
         OR EXISTS(SELECT 1 FROM project_session_provenance p
             LEFT JOIN project_managed_runtimes r ON r.project_id=p.project_id AND r.slot_key=p.slot_key
             WHERE p.project_id=?1 AND p.task_id=?2 AND p.active=1 AND (p.slot_key IS NOT ?3
                OR r.runtime_id IS NULL OR p.endpoint IS NOT ?6 OR p.incarnation IS NOT ?7
                OR p.workspace_id IS NOT ?8))
         OR EXISTS(SELECT 1 FROM project_managed_runtimes WHERE project_id=?1 AND slot_key IN (?3,?4,?5)
             AND (json_extract(evidence,'$.identity.project') IS NOT project_id
                OR json_extract(evidence,'$.identity.slot') IS NOT slot_key
                OR json_extract(evidence,'$.identity.id') IS NOT runtime_id
                OR json_extract(evidence,'$.identity.endpoint') IS NOT ?6
                OR json_extract(evidence,'$.identity.incarnation') IS NOT ?7
                OR json_extract(evidence,'$.workspace') IS NOT ?8
                OR json_extract(evidence,'$.identity.workspace_durable_id') IS NOT ?9
                OR json_extract(evidence,'$.phase') IS NOT 'running'
                OR (slot_key IN (?4,?5) AND json_extract(evidence,'$.model') IS NOT ?10)))",
        params![scope,id,old,root,dest,binding.endpoint,binding.server_incarnation,binding.workspace_id,
            binding.durable_id.map(|id| id.to_string()),mv.model], |row| row.get(0),
    )?;
    if blocked || (table_exists(tx, "managed_model_changes")? && tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM managed_model_changes m JOIN project_managed_runtimes r
         ON r.runtime_id=m.runtime_id WHERE r.project_id=?1 AND r.slot_key IN (?2,?3,?4) AND m.receipt IS NULL)",
        params![scope,old,root,dest], |row| row.get::<_, bool>(0),
    )?) {
        return Err(StoreError::Conflict(
            "Before moving this task, resolve any pending sessions and verify who owns the runtime.".into(),
        ));
    }
    let orphan: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_managed_runtimes WHERE project_id=?1 AND slot_key=?2)
         AND NOT EXISTS(SELECT 1 FROM managed_agents WHERE project_id=?1 AND deleted=0 AND 'agent:'||id=?2)
         AND (?3 OR NOT EXISTS(SELECT 1 FROM tasks t WHERE t.project_id=?1 AND t.id<>?4
             AND t.native_source_json IS NULL AND t.task_kind NOT IN ('ask_user','prompt_user_to_complete_task')
             AND t.agent_id IS ?5 AND (?5 IS NOT NULL OR t.model IS ?6) AND t.space_id IS ?7
             AND NOT EXISTS(SELECT 1 FROM task_context_spaces c WHERE c.task_id=t.id)))",
        params![scope,old,source.local,id,source.agent_id.map(|id| id.to_string()),source.model,source.space_id],
        |row| row.get(0),
    )?;
    if orphan {
        return Err(StoreError::Conflict(
            "This move requires releasing a private or last-use runtime. Use Edit to hand it off.".into(),
        ));
    }
    // A later claim replaces the task's provenance row. Keep the original
    // session witness for the read-only native observer, not for dispatch.
    tx.execute(
        "INSERT OR IGNORE INTO project_managed_prompt_sources(project_id,task_id,runtime_id,evidence)
         SELECT p.project_id,p.task_id,r.runtime_id,r.evidence FROM project_session_provenance p
         JOIN project_managed_runtimes r ON r.project_id=p.project_id AND r.slot_key=p.slot_key
         WHERE p.project_id=?1 AND p.task_id=?2
           AND p.endpoint=json_extract(r.evidence,'$.identity.endpoint')
           AND p.incarnation=json_extract(r.evidence,'$.identity.incarnation')
           AND p.workspace_id=json_extract(r.evidence,'$.workspace')",
        params![scope,id],
    )?;
    tx.execute("UPDATE project_session_provenance SET active=0,session_id=NULL,instance_id=NULL
        WHERE project_id=?1 AND task_id=?2", params![scope,id])?;
    Ok(())
}

pub(crate) fn reorder_in(
    path: &Path, project_id: Uuid, verified_binding_revision: Option<u64>, input: ReorderTasks,
) -> Result<TaskList, StoreError> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = validate_order_db(&transaction, project_id, &input)?;
    if let Some(mv) = &input.lane_move {
        crate::maintenance::require_available_db(&transaction)?;
        let project = crate::project_binding::require_ready_db(&transaction, project_id)?;
        if Some(project.workspace_binding.revision) != verified_binding_revision {
            return Err(StoreError::ProjectConflict("Workspace changed before lane move.".into()));
        }
        let task = validate_lane_target(&transaction, project_id, mv)?;
        detach_lane_session(&transaction, &task, mv, &project)?;
        transaction.execute(
            "UPDATE tasks SET agent_id=?3,model=?4 WHERE project_id=?1 AND id=?2",
            params![project_id.to_string(),mv.task_id.to_string(),mv.agent_id.to_string(),mv.model],
        )?;
        transaction.execute("DELETE FROM native_runtime_task_deletions WHERE task_id=?1",
            [mv.task_id.to_string()])?;
        if !changed {
            bump_ordering_version(&transaction, project_id)?;
        }
    }
    if changed {
        write_ordering_in(&transaction, project_id, input.task_ids)?;
        // Relative managed order changed by an operator, not by projection of a native prompt.
        transaction.execute("UPDATE projects SET supervision_epoch=supervision_epoch+1 WHERE id=?1",[project_id.to_string()])?;
    }
    let snapshot = snapshot_db_in(&transaction, project_id, Some(crate::execution_support::now_ms()))?;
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
                "This native observation has no saved prompt text or images to replay. Create a managed task and enter a prompt. Trackr can't use the title as the prompt.".into(),
            ));
        }
        if task
            .model
            .as_deref()
            .is_none_or(|model| model.trim().is_empty())
        {
            return Err(StoreError::Conflict(
                "This native observation has no saved model to replay. Create a managed task and select a model. Replay never uses a default model.".into(),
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
    task.elapsed_ms = None;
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
        elapsed_ms: None,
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
        "INSERT INTO tasks (id, title, description, model, space_id, space_name, task_kind, task_config_json, subtasks_json, status, execution_state, execution_error, execution_output, project_id, native_source_json, images_json, loop_progress_json, agent_id, prerequisite_ids_json, trigger_mode, subagents_json, elapsed_ms, ordering_position)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22,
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
            task.trigger_mode.as_str(), serde_json::to_string(&task.subagents).expect("child evidence serializes"), task.elapsed_ms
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

pub(crate) fn default_model_in(path: &Path, project_id: Uuid) -> Result<Option<String>, StoreError> {
    default_model_db(&connect(path)?, project_id)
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
    insert_prepared_db(&tx, tasks)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn insert_generated_in(path: &Path, project: Uuid, binding: u64, revision: u64, tasks: &[Task]) -> Result<(), StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = tx.query_row("SELECT EXISTS(SELECT 1 FROM projects p
        JOIN project_workspace_bindings w ON w.project_id=p.id WHERE p.id=?1
        AND json_extract(w.binding,'$.revision')=?2 AND p.goals_revision=?3 AND p.goals_reviewed_revision=?3
        AND p.goals_invalid_reason IS NULL)", params![project.to_string(), binding, revision], |row| row.get::<_, bool>(0))?;
    if !current || tasks.iter().any(|task| task.project_id != project) {
        return Err(StoreError::ProjectConflict("The workspace or goals changed. Trackr discarded the generated task list.".into()));
    }
    insert_prepared_db(&tx, tasks)?;
    tx.commit()?;
    Ok(())
}

fn insert_prepared_db(tx: &rusqlite::Transaction<'_>, tasks: &[Task]) -> Result<(), StoreError> {
    for task in tasks {
        require_managed_task(task)?;
        insert_task(tx, task)?;
    }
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
        task.elapsed_ms = None;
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
    let changed_lane = matches!(&input.agent_id, Patch::Value(id) if *id != current.agent_id);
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
             elapsed_ms=CASE WHEN task_kind=?7 THEN elapsed_ms END,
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
    if changed_lane {
        bump_ordering_version(&transaction, project_id)?;
    }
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
        "SELECT id FROM queue_current_tasks WHERE status='doing' AND native_source_json IS NULL AND project_id=?1 ORDER BY ordering_position,id",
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
    if supervision::planner_owned_db(db,project_id)? { return Err(StoreError::RunningConflict); }
    if !workspace_goals::admission_allowed(db, project_id)? {
        return Err(StoreError::ProjectConflict("Workspace goals require review before starting a task.".into()));
    }
    let project = crate::project_binding::require_ready_db(db, project_id)?;
    let mut selected = get_connection_in(db, project_id, id)?;
    supervision::require_current_task(db,id)?;
    require_managed_task(&selected)?;
    require_fifo_manual(&selected)?;
    require_managed_agent_permitted(&selected)?;
    require_prerequisites_db(db, &selected)?;
    require_dialog_rebound_db_in(db, project_id, id)?;
    selected.space_id = project.workspace_binding.workspace_id;
    selected.agent_binding = agent_binding_db(db, &selected)?;
    if exclusive_work_db(db, project_id)? || crate::routing::has_pending_db_in(db, project_id)? {
        return Err(StoreError::Conflict(
            "The queue is busy with exclusive project work or a pending Connection decision.".into(),
        ));
    }
    if crate::presence::get_db(db)?.mode == crate::types::UserMode::Afk {
        if !crate::routing::eligible_while_afk_db(db, project_id, id)?
            || (crate::presence::human_dependent(&selected)
                && !crate::presence::ordinary_human(&selected))
        {
            return Err(StoreError::Conflict(
                "This task needs human input. Switch from AFK to Active to start it.".into(),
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
            "Finish the earlier Connection source task before starting this task.".into(),
        ));
    }
    let mut statement = db.prepare(
        "SELECT id FROM queue_current_tasks WHERE project_id=?1 AND native_source_json IS NULL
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
    observed: Option<&crate::queue::ExecutionResult>,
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
    let interruption = "Switching tasks interrupted this run. Check what changed before starting again.";
    let held = doing.as_ref().filter(|previous| previous.supports_goal_report())
        .zip(expected_attempt);
    if let Some((previous, attempt)) = held {
        let report = observed.and_then(|result| result.goal_report.as_ref()).filter(|r|r.validate().is_ok());
        transaction.execute(
            "INSERT INTO task_goal_attempts(task_id,attempt_id,report_json,execution_output,disposition,execution_succeeded,execution_error,
                parent_attempt_id,effect_checkpoint_json,diagnostic_readback)
             SELECT ?1,?2,?3,?4,'waiting',0,?5,(SELECT g.attempt_id FROM task_goal_attempts g WHERE g.task_id=?1 AND g.replay_attempt_id=?2),
                effect_checkpoint_json,diagnostic_readback FROM connection_task_attempts WHERE task_id=?1 AND attempt_id=?2",
            params![previous.id.to_string(), attempt.to_string(), serde_json::to_string(&report).expect("goal report serializes"),
                observed.map(|r| r.output.as_str()).or(previous.execution_output.as_deref()).unwrap_or_default(),
                observed.and_then(|r| r.error.as_deref()).unwrap_or(interruption)],
        )?;
    }
    let held = held.is_some();
    let interrupted = doing.map(|task| task.id).filter(|previous| *previous != id);
    if let Some(previous) = interrupted {
        transaction.execute(
            "UPDATE tasks SET status='todo', execution_state=CASE WHEN ?4 THEN 'failed' ELSE 'idle' END,
                 execution_error=CASE WHEN ?4 THEN ?5 ELSE NULL END,
                 execution_output=CASE WHEN ?4 THEN ?6 ELSE NULL END,
                 subtasks_json=COALESCE(?3, subtasks_json)
             WHERE id=?1 AND project_id=?2",
            params![
                previous.to_string(),
                project_id.to_string(),
                observed.map(|r| serde_json::json!(r.subtasks).to_string()), held, interruption,
                observed.map(|r| r.output.as_str()).filter(|output| !output.is_empty()),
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
                "This task is waiting for someone to answer a Connection question.".into(),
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
    let task = claim_task_db_in(&transaction, project_id, id, true)?;
    transaction.commit()?;
    Ok(TaskStatusResult::Task(task))
}

fn claim_task_db_in(
    connection: &Connection,
    project_id: Uuid,
    id: Uuid,
    manual_start: bool,
) -> Result<Task, StoreError> {
    crate::maintenance::require_available_db(connection)?;
    let project = crate::project_binding::require_ready_db(connection, project_id)?;
    let selected = get_connection_in(connection, project_id, id)?;
    require_managed_task(&selected)?;
    if !queue_admission_permitted_db(connection, &selected, manual_start)? {
        return Err(StoreError::Conflict(
            "A Connection must select this task before it can start. Each selection can be used only once.".into(),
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
            "This task needs human input. Switch from AFK to Active to start it.".into(),
        ));
    }
    if connection.execute(
        "UPDATE tasks SET execution_state='running', execution_error=NULL, execution_output=NULL, loop_progress_json=NULL, subagents_json='[]',
            elapsed_ms=NULL, attempt_started_ms=CASE WHEN task_kind!='agentic_loop' THEN CAST(ROUND(unixepoch('subsec')*1000) AS INTEGER) END
         WHERE id=?1 AND project_id=?2 AND status='doing' AND execution_state IN ('idle', 'failed')",
        params![id.to_string(), project_id.to_string()],
    )? == 0
    {
        return Err(StoreError::RunningConflict);
    }
    // A continuation consumes the exact original traversal, never a new selection.
    let attempt = Uuid::new_v4();
    connection.execute(
        "INSERT INTO connection_task_attempts(task_id,attempt_id,source_decision_id,source_choice_id,worker_dispatch,goal_scope_current,goal_play_armed,goal_play_generation)
         SELECT ?1,?2,grant_row.decision_id,grant_row.choice_id,'null',1,
            EXISTS(SELECT 1 FROM project_playback_intent WHERE project_id=?3 AND playing),
            (SELECT generation FROM project_playback_intent WHERE project_id=?3 AND playing) FROM (SELECT 1)
         LEFT JOIN (SELECT a.decision_id,a.choice_id FROM connection_task_admissions a
             JOIN connection_decisions d ON d.id=a.decision_id
             JOIN connections c ON c.id=d.connection_id
             WHERE a.task_id=?1 AND c.project_id=?3 AND d.status='resolved'
               AND json_extract(d.snapshot,'$.choice')=a.choice_id) grant_row ON 1
         WHERE 1 ON CONFLICT(task_id) DO UPDATE SET attempt_id=excluded.attempt_id,
            source_decision_id=excluded.source_decision_id,source_choice_id=excluded.source_choice_id,
            worker_dispatch='null',worker_result=NULL,worker_cancelled=0,goal_scope_current=1,goal_play_armed=excluded.goal_play_armed,
            goal_detached_prerequisites_json='{}',
            goal_play_generation=excluded.goal_play_generation,
            worker_candidate=NULL,worker_cleanup_verified=0,worker_watch=NULL,worker_prior_turn=0,effect_checkpoint_json=NULL,diagnostic_readback=NULL",
        params![id.to_string(), attempt.to_string(), project_id.to_string()],
    )?;
    connection.execute(
        "DELETE FROM connection_task_admissions WHERE task_id=?1",
        [id.to_string()],
    )?;
    // Spending this grant and creating the new execution fence are one
    // commit. Neither a restart nor a stale completion can restore the grant.
    let consumed = connection.execute(
        "UPDATE task_goal_attempts SET replay_pending=0,replay_attempt_id=?2
         WHERE sequence=(SELECT MAX(sequence) FROM task_goal_attempts WHERE task_id=?1)
           AND replay_pending=1",
        params![id.to_string(), attempt.to_string()],
    )?;
    if consumed == 1 {
        connection.execute(
            "UPDATE task_worker_incidents SET retry_spent=1 WHERE task_id=?1 AND attempt_id=
                (SELECT attempt_id FROM task_goal_attempts WHERE task_id=?1 AND replay_attempt_id=?2)",
            params![id.to_string(), attempt.to_string()],
        )?;
    }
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
fn require_done_detachable_db(
    db: &Connection,
    project_id: Uuid,
    single: Option<Uuid>,
) -> Result<(), StoreError> {
    if let Some(held) = db.query_row(
        "SELECT t.id FROM tasks d,json_each(d.prerequisite_ids_json) p JOIN tasks t ON t.id=p.value
         WHERE d.project_id=?1 AND t.project_id=?1 AND t.status='done'
           AND (?2 IS NULL OR t.id=?2) AND (?2 IS NOT NULL OR d.status!='done')
           AND (NOT EXISTS(SELECT 1 FROM satisfied_prerequisites s WHERE s.id=t.id AND s.project_id=?1)
                OR EXISTS(SELECT 1 FROM unmet_goal_prerequisites w
                    WHERE w.task_id=d.id AND w.prerequisite_id=t.id)) LIMIT 1",
        params![project_id.to_string(), single.map(|id| id.to_string())], |r| r.get::<_, String>(0),
    ).optional()? {
        return Err(StoreError::Conflict(format!("You can't remove prerequisite {held} until it meets its goal.")));
    }
    Ok(())
}

pub(crate) fn require_done_detachable_in(path: &Path, task: &Task) -> Result<(), StoreError> {
    require_done_detachable_db(&connect(path)?, task.project_id, Some(task.id))
}

// A recorded recovery answer can still be waiting for its owner to apply it.
// Carry its fingerprint through this exact subtraction only if the old scope
// still matches. Never replace an expired permission or change the answer.
fn detach_recovery_prerequisites_db(db: &Connection, project_id: Uuid) -> Result<(), StoreError> {
    let permissions = db.prepare(
        "SELECT k.operation,k.task_id,k.scope,a.goal_detached_prerequisites_json
         FROM goal_recovery_permissions k JOIN connection_task_attempts a USING(task_id,attempt_id)
         JOIN tasks t ON t.id=k.task_id
         WHERE t.project_id=?1 AND k.applied_ms IS NULL AND a.goal_scope_current AND NOT a.worker_cancelled
           AND EXISTS(SELECT 1 FROM json_each(t.prerequisite_ids_json) p
               WHERE p.value IN (SELECT key FROM json_each(a.goal_detached_prerequisites_json)))",
    )?.query_map([project_id.to_string()], |r| Ok((
        r.get::<_, String>(0)?, stored_uuid(row_text(r, 1)?)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
    )))?.collect::<Result<Vec<_>, _>>()?;
    for (operation, id, original, facts) in permissions {
        let mut task = get_connection_in(db, project_id, id)?;
        if goal_recovery::fingerprint(&task)? != original {
            return Err(StoreError::Conflict("Recovery permission no longer matches the task scope.".into()));
        }
        let removed: HashMap<Uuid, u8> = serde_json::from_str(&facts)
            .map_err(crate::execution_support::ExecutionError::from)?;
        task.prerequisite_ids.retain(|id| !removed.contains_key(id));
        db.execute("UPDATE goal_recovery_permissions SET scope=?2 WHERE operation=?1",
            params![operation, goal_recovery::fingerprint(&task)?])?;
    }
    Ok(())
}

fn detach_done_prerequisites_db(db: &Connection, project_id: Uuid, single: Option<Uuid>) -> Result<(), StoreError> {
    require_done_detachable_db(db, project_id, single)?;
    // Record exactly the verified edges being removed, never a blanket trigger
    // exemption. Multiple cleanups can affect the same attempt. A new claim
    // discards the evidence; rollback discards it along with the graph change.
    db.execute(
        "UPDATE connection_task_attempts AS a
         SET goal_detached_prerequisites_json=json_patch(a.goal_detached_prerequisites_json,removed.facts)
         FROM (
             SELECT d.id,json_group_object(t.id,t.execution_state='succeeded') AS facts
             FROM tasks d,json_each(d.prerequisite_ids_json) p JOIN tasks t ON t.id=p.value
             WHERE d.project_id=?1 AND t.project_id=?1 AND t.status='done'
               AND (?2 IS NULL OR t.id=?2) AND (?2 IS NOT NULL OR d.status!='done')
             GROUP BY d.id
         ) removed WHERE a.task_id=removed.id AND a.goal_scope_current",
        params![project_id.to_string(), single.map(|id| id.to_string())],
    )?;
    detach_recovery_prerequisites_db(db, project_id)?;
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
        "DELETE FROM task_goal_attempts WHERE task_id=?1",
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
        return Err(StoreError::Conflict(format!("Done cleanup blocked. Verify who owns the runtime for task {task} before cleanup.")));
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
                return Err(StoreError::Conflict(format!("Done cleanup blocked. Trackr can't verify which workspace owns slot {key}.")));
            }
            let id = slot.runtime.as_deref().and_then(|id| id.parse().ok()).ok_or_else(|| {
                StoreError::Conflict(format!("Done cleanup blocked. The record of who owns the runtime in slot {key} is missing."))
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
    detach_done_prerequisites_db(&tx, project_id, None)?;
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
    let mut deleted = Vec::with_capacity(rows.len());
    for (id, raw, _) in rows {
        let source = raw.as_deref().map(serde_json::from_str).transpose().map_err(crate::execution_support::ExecutionError::from)?;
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
    let (position, start): (_, Option<u64>) = connection.query_row(
        "SELECT (SELECT COUNT(*) FROM tasks t WHERE t.project_id=task.project_id AND t.native_source_json IS NULL
            AND t.ordering_position<task.ordering_position),task.attempt_started_ms
         FROM tasks task WHERE task.id=?2 AND task.project_id=?1",
        params![task.project_id.to_string(), task.id.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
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
    if let Some(start) = start {
        task.elapsed_ms = (deleted_at_ms as u64).checked_sub(start);
    }
    prune_afk_deletions_db(connection, deleted_at_ms)?;
    connection.execute(
        "INSERT INTO afk_task_deletions(task_id,project_id,task_json,position,deleted_at_ms)
         VALUES(?1,?2,?3,?4,?5)",
        params![
            task.id.to_string(),
            task.project_id.to_string(),
            serde_json::to_string(&task).map_err(crate::execution_support::ExecutionError::from)?,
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

/// A paused named lane with an unspent automatic continuation does not occupy
/// the project's only slot. Check the whole lane: a second card on that same
/// paused owner must not hide other eligible owners behind it either.
fn owner_awaiting_goal_continuation(db: &Connection, project: Uuid, owner: Uuid) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks t JOIN task_goal_attempts g ON g.task_id=t.id
          WHERE t.project_id=?1 AND t.agent_id=?2 AND t.status!='done' AND NOT g.imported
            AND ((g.replay_pending AND g.disposition IN ('retry_scheduled','diagnostic_scheduled','repair_scheduled','prerequisite_wait'))
              OR (t.execution_state='failed' AND g.sequence=(SELECT MAX(sequence) FROM task_goal_attempts WHERE task_id=t.id)
                AND (g.effect_checkpoint_json IS NOT NULL OR EXISTS(SELECT 1 FROM task_goal_attempts prior
                  WHERE prior.task_id=t.id AND prior.attempt_id=g.parent_attempt_id AND prior.disposition='diagnostic_scheduled')))))",
        params![project.to_string(), owner.to_string()], |r| r.get(0),
    )?)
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
            "SELECT {COLUMNS} FROM queue_current_tasks WHERE status='todo' AND native_source_json IS NULL AND project_id=?1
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
            if !queue_admission_permitted_db(db, &task, false)? {
                continue;
            }
            if !crate::routing::eligible_before_barrier_db(db, project_id, task.id)? {
                // Eligibility is per candidate: a later prerequisite of the
                // blocking source can be runnable behind this protected card.
                continue;
            }
            if !unresolved_prerequisites_db(db, &task)?.is_empty() {
                continue;
            }
            if let Some(agent) = validated_managed_agent_db(db, &task)?.filter(|agent| agent.paused) {
                if owner_awaiting_goal_continuation(db, project_id, agent.id)? { continue; }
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
        "SELECT {COLUMNS} FROM queue_current_tasks WHERE status='todo' AND native_source_json IS NULL AND project_id=?1
         AND id NOT IN (SELECT task_id FROM connection_queue_skips)
         AND id NOT IN (SELECT task_id FROM presence_deferred_tasks WHERE reason='failure')
         ORDER BY CASE WHEN id IN (SELECT task_id FROM connection_task_admissions) THEN 0 ELSE 1 END, ordering_position,id"
    ))?;
    for task in statement.query_map([project_id.to_string()], task_from_row)? {
        let task = task?;
        if !queue_admission_permitted_db(db, &task, false)? {
            continue;
        }
        if !crate::routing::eligible_before_barrier_db(db, project_id, task.id)? {
            continue;
        }
        if !unresolved_prerequisites_db(db, &task)?.is_empty() {
            continue;
        }
        if let Some(agent) = validated_managed_agent_db(db, &task)?.filter(|agent| agent.paused) {
            if owner_awaiting_goal_continuation(db, project_id, agent.id)? { continue; }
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
             AND id NOT IN (SELECT task_id FROM workspace_supervision_retired)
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
                "SELECT id FROM queue_current_tasks WHERE project_id=?1 AND native_source_json IS NULL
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
            if !queue_admission_permitted_db(db, &task, false)? {
                continue;
            }
            if !crate::routing::eligible_before_barrier_db(db, project_id, id)? {
                continue;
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
            return Ok(Some(claim_task_db_in(db, project_id, id, false)?));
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
    if !workspace_goals::admission_allowed(&transaction, project_id)? { return Ok(None); }
    if supervision::blocks_claim(&transaction, project_id)? { return Ok(None); }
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
                && (!queue_admission_permitted_db(&transaction, task, false)?
                    || !task.blocked_by.is_empty()
                    || (task.assigned_agent.as_ref().is_some_and(|a| a.paused)
                        && owner_awaiting_goal_continuation(&transaction, project_id, task.assigned_agent.as_ref().expect("checked owner").id)?)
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
        break Some(claim_task_db_in(&transaction, project_id, task.id, false)?);
    };
    transaction.commit()?;
    Ok(task)
}

/// Observations of the existing admission ledger, not authority to launch work.
pub(crate) struct ExpectedWorker {
    pub task: Task,
    pub attempt: Uuid,
    /// SQL NULL predates the journal; JSON null proves no command was published.
    pub dispatch: Option<String>,
    pub result: Option<crate::queue::ExecutionResult>,
    pub cleanup_verified: bool,
    pub cancelled: bool,
}

pub(crate) fn expected_workers(path: &Path, project: Uuid) -> Result<Vec<ExpectedWorker>, StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction()?;
    let mut query = tx.prepare(
        "SELECT t.id,a.attempt_id,a.worker_dispatch,
            CASE WHEN json_extract(a.worker_result,'$.failure_kind')='WatchdogStopped'
                   AND a.worker_candidate IS NOT NULL AND json_extract(a.worker_candidate,'$.failure_kind')!='WatchdogStopped'
                 THEN CASE WHEN a.worker_cleanup_verified=1 THEN a.worker_candidate END
                 ELSE COALESCE(a.worker_result,CASE WHEN a.worker_cleanup_verified=1 THEN a.worker_candidate END) END,
            a.worker_cancelled,a.worker_cleanup_verified
         FROM tasks t JOIN connection_task_attempts a ON a.task_id=t.id
         WHERE t.project_id=?1 AND t.native_source_json IS NULL AND t.status='doing'
           AND t.execution_state='running' ORDER BY t.ordering_position,t.id",
    )?;
    let mut rows = query.query([project.to_string()])?;
    let mut expected = Vec::new();
    while let Some(row) = rows.next()? {
        let id = stored_uuid(row_text(row, 0)?)?;
        let result: Option<String> = row.get(3)?;
        expected.push(ExpectedWorker {
            task: get_connection_in(&tx, project, id)?,
            attempt: stored_uuid(row_text(row, 1)?)?,
            dispatch: row.get(2)?,
            result: result.as_deref().map(serde_json::from_str).transpose()
                .map_err(crate::execution_support::ExecutionError::from)?,
            cancelled: row.get(4)?,
            cleanup_verified: row.get(5)?,
        });
    }
    Ok(expected)
}

pub(crate) fn record_worker_dispatch(
    path: &Path, task: &Task, attempt: Uuid, slot: &str, runtime: Uuid, dispatch: &str,
) -> Result<bool, StoreError> {
    Ok(connect(path)?.execute(
        "UPDATE connection_task_attempts SET
             worker_prior_turn=worker_prior_turn OR (worker_dispatch!='null' AND worker_dispatch!=?4),
             effect_checkpoint_json=CASE WHEN worker_dispatch!='null' AND worker_dispatch!=?4 AND effect_checkpoint_json IS NOT NULL
                THEN '{\"class\":\"unknown_dispatch\"}' ELSE effect_checkpoint_json END,
             worker_watch=CASE WHEN worker_dispatch=?4 THEN worker_watch END,worker_dispatch=?4
         WHERE task_id=?2 AND attempt_id=?3 AND worker_dispatch IS NOT NULL
           AND worker_result IS NULL AND worker_candidate IS NULL AND NOT worker_cleanup_verified AND worker_cancelled=0
           AND (worker_watch IS NULL OR json_extract(worker_watch,'$.stop') IS NULL)
           AND (worker_dispatch=?4 OR json_extract(worker_dispatch,'$.run') IS NOT json_extract(?4,'$.run'))
           AND (worker_dispatch IN ('null',?4) OR NOT EXISTS(SELECT 1 FROM task_goal_attempts g WHERE g.task_id=?2
                AND g.replay_attempt_id=?3 AND g.disposition='diagnostic_scheduled'))
           AND (NOT EXISTS(SELECT 1 FROM task_goal_attempts g WHERE g.task_id=?2 AND g.replay_attempt_id=?3
                AND g.disposition IN ('diagnostic_scheduled','repair_scheduled','prerequisite_wait'))
             OR (goal_scope_current AND EXISTS(SELECT 1 FROM project_playback_intent WHERE project_id=?1 AND playing AND generation=goal_play_generation)
               AND NOT EXISTS(SELECT 1 FROM maintenance WHERE operation_id IS NOT NULL)
               AND NOT EXISTS(SELECT 1 FROM shared_questions WHERE task_id=?2 AND status='pending')
               AND NOT EXISTS(SELECT 1 FROM usage_guard u,json_each(u.windows_json) w WHERE u.enabled AND json_extract(w.value,'$.blocking'))
               AND NOT EXISTS(SELECT 1 FROM managed_agents WHERE project_id=?1 AND id=?7 AND (paused OR deleted))
               AND NOT EXISTS(SELECT 1 FROM tasks t,json_each(t.prerequisite_ids_json) p WHERE t.id=?2 AND NOT EXISTS(
                   SELECT 1 FROM satisfied_prerequisites s WHERE s.id=p.value AND s.project_id=?1))
               AND (source_decision_id IS NULL OR EXISTS(SELECT 1 FROM goal_retry_traversals v WHERE v.task_id=?2 AND v.attempt_id=?3))
               AND NOT EXISTS(SELECT 1 FROM task_goal_attempts g WHERE g.task_id=?2 AND g.replay_attempt_id=?3 AND
                   json_extract(g.checkpoint_source_json,'$.run')=json_extract(?4,'$.run'))))
           AND EXISTS(SELECT 1 FROM tasks WHERE id=?2 AND project_id=?1
             AND status='doing' AND execution_state='running' AND native_source_json IS NULL AND agent_id IS ?7)
           AND EXISTS(SELECT 1 FROM project_managed_runtimes
             WHERE project_id=?1 AND slot_key=?5 AND runtime_id=?6
               AND json_extract(evidence,'$.phase')='running')",
        params![task.project_id.to_string(), task.id.to_string(), attempt.to_string(),
            dispatch, slot, runtime.to_string(),task.agent_id.map(|id|id.to_string())],
    )? == 1)
}

pub(crate) fn record_worker_result(
    path: &Path, project: Uuid, task: Uuid, attempt: Uuid, result: &crate::queue::ExecutionResult,
) -> Result<bool, StoreError> {
    let encoded = serde_json::to_string(result).map_err(crate::execution_support::ExecutionError::from)?;
    Ok(connect(path)?.execute(
        "UPDATE connection_task_attempts SET worker_result=?4
         WHERE task_id=?2 AND attempt_id=?3 AND worker_cancelled=0
           AND (worker_result IS NULL OR worker_result=?4 OR
               (json_extract(worker_result,'$.failure_kind')='WatchdogStopped' AND json_extract(?4,'$.failure_kind')!='WatchdogStopped'))
           AND EXISTS(SELECT 1 FROM tasks WHERE id=?2 AND project_id=?1
             AND status='doing' AND execution_state='running' AND native_source_json IS NULL)",
        params![project.to_string(), task.to_string(), attempt.to_string(), encoded],
    )? == 1)
}

/// Preserve validated terminal evidence before cleanup can remove its private receipt.
pub(crate) fn record_worker_candidate(
    path: &Path, task: &Task, attempt: Uuid, runtime: Uuid, result: &crate::queue::ExecutionResult,
    observed_dispatch: Option<&str>,
) -> Result<bool, StoreError> {
    let encoded = serde_json::to_string(result).map_err(crate::execution_support::ExecutionError::from)?;
    Ok(connect(path)?.execute(
        "UPDATE connection_task_attempts SET worker_candidate=?5
         WHERE task_id=?2 AND attempt_id=?3 AND json_extract(worker_dispatch,'$.runtime.identity.id')=?4
           AND (?6 IS NULL OR (worker_dispatch=?6 AND NOT worker_cancelled AND NOT worker_cleanup_verified))
           AND (worker_candidate IS NULL OR worker_candidate=?5 OR
               (json_extract(worker_candidate,'$.failure_kind')='WatchdogStopped' AND json_extract(?5,'$.failure_kind')!='WatchdogStopped'))
           AND EXISTS(SELECT 1 FROM tasks WHERE id=?2 AND project_id=?1
             AND status='doing' AND execution_state='running' AND native_source_json IS NULL)",
        params![task.project_id.to_string(), task.id.to_string(), attempt.to_string(), runtime.to_string(), encoded, observed_dispatch],
    )? == 1)
}

/// Snapshot used across native readbacks. A second turn can share the same
/// runtime; neither its slot nor its runtime UUID alone identifies a command.
pub(crate) struct WorkerCleanupFence<'a> {
    pub dispatch: &'a str,
    pub evidence: &'a str,
    pub processes: &'a str,
}

pub(crate) fn worker_candidate(
    path: &Path, task: &Task, attempt: Uuid, fence: &WorkerCleanupFence<'_>,
) -> Result<Option<crate::queue::ExecutionResult>, StoreError> {
    let encoded: Option<String> = connect(path)?.query_row(
        "SELECT a.worker_candidate FROM connection_task_attempts a JOIN tasks t ON t.id=a.task_id
         JOIN project_managed_runtimes r ON r.project_id=t.project_id AND r.slot_key=?4
           AND r.runtime_id=json_extract(a.worker_dispatch,'$.runtime.identity.id')
         WHERE t.id=?1 AND t.project_id=?2 AND a.attempt_id=?3 AND t.status='doing'
           AND t.execution_state='running' AND t.native_source_json IS NULL AND t.agent_id IS ?5
           AND a.worker_dispatch=?6 AND NOT a.worker_cleanup_verified AND r.evidence=?7 AND r.processes=?8",
        params![task.id.to_string(), task.project_id.to_string(), attempt.to_string(), task.agent_slot(),
            task.agent_id.map(|id|id.to_string()), fence.dispatch, fence.evidence, fence.processes], |row| row.get(0),
    ).optional()?.ok_or(StoreError::RunningConflict)?;
    encoded.as_deref().map(serde_json::from_str).transpose().map_err(crate::execution_support::ExecutionError::from).map_err(Into::into)
}

/// The run and runtime are extracted from the *current persisted dispatch*,
/// never inferred from the task's slot or from a recovery incident.
struct WatchScope {
    clock: Option<WatchClock>,
    run: Uuid,
    runtime: Uuid,
    generation: u64,
    allowed: bool,
    spent: bool,
    prior_turn: bool,
}

fn watch_scope_db(db: &Connection, task: &Task, attempt: Uuid) -> Result<Option<WatchScope>, StoreError> {
    if !task.supports_goal_report() || task.execution_attempt.is_some_and(|id| id != attempt) {
        return Ok(None);
    }
    let scope = db.query_row(
        "SELECT a.worker_watch,json_extract(a.worker_dispatch,'$.run'),
            json_extract(a.worker_dispatch,'$.runtime.identity.id'),COALESCE(p.generation,0),
            COALESCE(p.playing,0)
              AND NOT EXISTS(SELECT 1 FROM managed_agents WHERE project_id=t.project_id AND id=t.agent_id AND (paused OR deleted))
              AND NOT EXISTS(SELECT 1 FROM shared_questions WHERE task_id=t.id AND status='pending')
              AND NOT EXISTS(SELECT 1 FROM presence_deferred_tasks WHERE task_id=t.id)
              AND NOT EXISTS(SELECT 1 FROM native_runtime_task_deletions WHERE task_id=t.id)
              AND NOT EXISTS(SELECT 1 FROM pending_native_exits WHERE project_id=t.project_id AND slot_key IN (?5,'agent:' || t.agent_id))
              AND NOT EXISTS(SELECT 1 FROM usage_guard u,json_each(u.windows_json) w
                  WHERE u.enabled AND json_extract(w.value,'$.blocking'))
              AND (a.worker_cleanup_verified OR NOT EXISTS(SELECT 1 FROM task_worker_incidents i WHERE i.task_id=t.id
                  AND i.attempt_id=a.attempt_id AND i.resolved_ms IS NULL
                  AND (i.cleanup_phase IS NOT NULL OR i.observation IN ('cleanup_incomplete','cleanup_readback'))))
              AND (a.source_decision_id IS NULL OR EXISTS(SELECT 1 FROM goal_retry_traversals v
                  WHERE v.task_id=t.id AND v.attempt_id=a.attempt_id)),
            EXISTS(SELECT 1 FROM task_goal_attempts WHERE task_id=t.id AND replay_attempt_id=a.attempt_id),
            a.worker_prior_turn
         FROM tasks t JOIN connection_task_attempts a ON a.task_id=t.id
         LEFT JOIN project_playback_intent p ON p.project_id=t.project_id
         WHERE t.id=?1 AND t.project_id=?2 AND a.attempt_id=?3 AND t.agent_id IS ?4
           AND t.status='doing' AND t.execution_state='running' AND t.native_source_json IS NULL
           AND t.task_kind='standard' AND (t.task_config_json IS NULL OR json_extract(t.task_config_json,'$.type')='subagents')
           AND a.worker_cancelled=0 AND json_valid(a.worker_dispatch) AND json_type(a.worker_dispatch,'$.run')='text'
           AND json_type(a.worker_dispatch,'$.runtime.identity.id')='text'
           AND json_extract(a.worker_dispatch,'$.runtime.identity.project')=?2
           AND json_extract(a.worker_dispatch,'$.runtime.identity.slot')=?5
           AND (a.worker_result IS NULL OR json_extract(a.worker_result,'$.failure_kind')='WatchdogStopped')
           AND (a.worker_candidate IS NULL OR json_extract(a.worker_candidate,'$.failure_kind')='WatchdogStopped')",
        params![task.id.to_string(), task.project_id.to_string(), attempt.to_string(),
            task.agent_id.map(|id| id.to_string()), task.agent_slot()], |r| Ok(WatchScope {
            clock: decode_clock(r.get::<_, Option<String>>(0)?.as_deref())?,
            run: stored_uuid(row_text(r, 1)?)?, runtime: stored_uuid(row_text(r, 2)?)?,
            generation: r.get(3)?, allowed: r.get(4)?, spent: r.get(5)?, prior_turn: r.get(6)?,
        }),
    ).optional()?;
    let Some(mut scope) = scope else { return Ok(None) };
    scope.allowed = scope.allowed && crate::maintenance::get_db(db)?.operation_id.is_none()
        && !exclusive_work_db(db, task.project_id)?
        && !crate::routing::has_pending_db_in(db, task.project_id)?
        && unresolved_prerequisites_db(db, task)?.is_empty();
    Ok(Some(scope))
}

fn decode_clock(encoded: Option<&str>) -> rusqlite::Result<Option<WatchClock>> {
    encoded.map(serde_json::from_str).transpose().map_err(|err|
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err)))
}

pub(crate) fn sample_watchdog(path: &Path, task: &Task, attempt: Uuid, sample: &WatchSample,
    now: u64) -> Result<WatchDecision, StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(scope) = watch_scope_db(&tx, task, attempt)? else { return Ok(WatchDecision::Observe) };
    if sample.run != scope.run || sample.runtime != scope.runtime { return Ok(WatchDecision::Observe); }
    let mut clock = scope.clock.unwrap_or_else(|| WatchClock::new(sample, scope.generation, now, scope.prior_turn));
    let decision = clock.observe(sample, scope.generation, scope.allowed, scope.spent, now);
    save_watch_db(&tx, task, attempt, &clock, scope.spent)?;
    tx.commit()?;
    Ok(decision)
}

fn save_watch_db(db: &Connection, task: &Task, attempt: Uuid, clock: &WatchClock, spent: bool) -> Result<(), StoreError> {
    let json = serde_json::to_string(clock).map_err(crate::execution_support::ExecutionError::from)?;
    let (id, attempt) = (task.id.to_string(), attempt.to_string());
    db.execute("UPDATE connection_task_attempts SET worker_watch=?3 WHERE task_id=?1 AND attempt_id=?2",
        params![id, attempt, json])?;
    // Healthy activity never opens an incident. Once a candidate qualifies,
    // the same incident survives confirmations, reconnect and later proof.
    let (observation, detail) = match clock.stop {
        Some(StopState::Requested) => ("watch_stop_requested", "One guarded stop requested; acknowledgement and authoritative readback are outstanding."),
        Some(StopState::Unconfirmed) => ("watch_stop_unconfirmed", "Guarded stop not confirmed. Do not send it again; read the original acknowledgement and custody."),
        Some(StopState::Confirmed) => ("watch_stop_confirmed", "Guarded stop acknowledged and read back. Verify original terminal result and cleanup before settling."),
        None if clock.confirm_ms.is_some() && spent => ("watch_budget_spent", "The original retry budget was spent; no further automatic stop or replay."),
        None if clock.confirm_ms.is_some() => ("watch_confirm", "Active command remained affirmatively stranded. Waiting for a separate corroborating readback."),
        None => ("watch_observing", "No qualified stranded command. Recheck on progress, release of a hold, or the next five-minute observation."),
    };
    let deadline = clock.requested_ms.or(clock.confirm_ms).map(|t| t.saturating_add(CONFIRM_MS))
        .or_else(|| clock.since_ms.map(|t| t.saturating_add(crate::watchdog::GRACE_MS)))
        .unwrap_or_else(|| clock.last_ms.saturating_add(CONFIRM_MS));
    let progress = format!("Native sequence {}; last observed progress {} Unix ms", clock.sample.sequence, clock.progress_ms);
    if clock.confirm_ms.is_some() || clock.stop.is_some() {
        db.execute(
            "INSERT OR IGNORE INTO task_worker_incidents(task_id,attempt_id,first_ms,last_ms,deadline_ms,
                first_failure,observation,detail,runtime_id,progress,play_generation,retry_spent,watch_json)
             VALUES(?1,?2,?3,?4,?5,'Original active command remained affirmatively stranded.',?6,?7,?8,?9,?10,?11,?12)",
            params![id, attempt, clock.since_ms.unwrap_or(clock.first_ms), clock.last_ms, deadline,
                observation, detail, clock.sample.runtime.to_string(), progress, clock.generation, spent, json],
        )?;
    }
    // A diagnostic from native cleanup/transport must not disappear under
    // two identical ticks. Merge typed evidence, not synthetic prose, into it.
    db.execute(
        "UPDATE task_worker_incidents SET watch_json=?3,last_ms=MAX(last_ms,?4),
            detail=CASE WHEN observation GLOB 'watch_*' THEN ?5 ELSE detail END,
            deadline_ms=CASE WHEN observation GLOB 'watch_*' THEN ?6 ELSE deadline_ms END,
            progress=CASE WHEN observation GLOB 'watch_*' THEN ?7 ELSE progress END,
            escalated_ms=COALESCE(escalated_ms,CASE WHEN ?8 THEN ?4 END),
            observation=CASE WHEN observation GLOB 'watch_*' THEN ?9 ELSE observation END
         WHERE task_id=?1 AND attempt_id=?2 AND resolved_ms IS NULL",
        params![id, attempt, json, clock.last_ms, detail, deadline, progress,
            clock.stop == Some(StopState::Unconfirmed) || (spent && clock.confirm_ms.is_some()), observation],
    )?;
    Ok(())
}

/// A gap is not evidence that a command remained stuck. Do not clear a
/// committed stop request: it may already have reached the native owner.
pub(crate) fn interrupt_watch(path: &Path, task: &Task, attempt: Uuid) -> Result<(), StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(scope) = watch_scope_db(&tx, task, attempt)? else { return Ok(()) };
    if let Some(mut clock) = scope.clock && clock.stop.is_none() && clock.since_ms.take().is_some() {
        clock.confirm_ms = None;
        save_watch_db(&tx, task, attempt, &clock, scope.spent)?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn requested_watch_stop(path: &Path, task: &Task, attempt: Uuid) -> Result<Option<WatchSample>, StoreError> {
    Ok(watch_scope_db(&connect(path)?, task, attempt)?.and_then(|scope| {
        let clock = scope.clock?;
        (clock.stop.is_some() && clock.sample.runtime == scope.runtime && clock.sample.run == scope.run).then_some(clock.sample)
    }))
}

pub(crate) enum WorkerCleanupAction { Stop, Close }

/// Fence a task-local cooperative stop or spend the first guarded pane close.
/// The phase and decision must survive a crash together. A stop marker is
/// create-only; a closing_pane reservation is always readback-only afterwards.
pub(crate) fn reserve_worker_cleanup(
    path: &Path, task: &Task, attempt: Uuid, runtime: Uuid, terminal: &str,
    fence: &WorkerCleanupFence<'_>, action: WorkerCleanupAction,
) -> Result<bool, StoreError> {
    let stop = matches!(action, WorkerCleanupAction::Stop);
    let local = task.isolated_agent || !task.context_spaces.is_empty();
    if !local && (stop || !task.supports_goal_report()) { return Ok(false); }
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if crate::maintenance::get_db(&tx)?.operation_id.is_some() {
        return Ok(false);
    }
    let project = crate::project_binding::require_ready_db(&tx, task.project_id)?;
    let binding = &project.workspace_binding;
    let changed = tx.execute("UPDATE project_managed_runtimes SET evidence=json_set(evidence,'$.phase',?12)
        WHERE project_id=?1 AND slot_key=?2 AND runtime_id=?3
          AND evidence=?13 AND processes=?14 AND json_extract(evidence,'$.terminal')=?6
          AND (json_extract(evidence,'$.phase')='stopping' OR (?15 AND json_extract(evidence,'$.phase')='running'))
          AND json_extract(evidence,'$.identity.endpoint')=?7 AND json_extract(evidence,'$.identity.incarnation')=?8
          AND json_extract(evidence,'$.identity.workspace_durable_id')=?9 AND json_extract(evidence,'$.workspace')=?10
          AND json_extract(evidence,'$.cwd')=?11
          AND (EXISTS(SELECT 1 FROM worker_runtime_cleanup WHERE project_id=?1 AND runtime_id=?3 AND decision='stop_requested')
            OR (?15 AND NOT EXISTS(SELECT 1 FROM worker_runtime_cleanup WHERE runtime_id=?3)))
          AND EXISTS(SELECT 1 FROM tasks t JOIN connection_task_attempts a ON a.task_id=t.id
            LEFT JOIN task_worker_incidents i ON i.task_id=t.id AND i.attempt_id=a.attempt_id
            JOIN project_playback_intent p ON p.project_id=t.project_id
            WHERE t.project_id=?1 AND t.id=?4 AND a.attempt_id=?5 AND t.status='doing'
              AND t.execution_state='running' AND t.native_source_json IS NULL AND a.worker_cancelled=0
              AND t.agent_id IS ?16 AND a.worker_dispatch=?17 AND NOT a.worker_cleanup_verified
              AND p.playing AND i.resolved_ms IS NULL
              AND (p.generation=i.play_generation OR (?15 AND i.task_id IS NULL AND p.generation=a.goal_play_generation))
              AND (NOT ?18 OR p.generation=a.goal_play_generation)
              AND (i.escalated_ms IS NULL OR EXISTS(SELECT 1 FROM recovery_owner_turns o WHERE o.task_id=t.id
                AND o.attempt_id=a.attempt_id AND o.play_generation=p.generation AND o.inspected AND o.requested))
              AND a.worker_candidate IS NOT NULL AND json_extract(a.worker_dispatch,'$.runtime.identity.id')=?3
              AND json_extract(a.worker_dispatch,'$.runtime.identity.project')=?1
              AND json_extract(a.worker_dispatch,'$.runtime.identity.slot')=?2
              AND json_extract(a.worker_dispatch,'$.runtime.terminal')=?6
              AND NOT EXISTS(SELECT 1 FROM managed_agents WHERE project_id=t.project_id AND id=t.agent_id AND (deleted OR paused))
              AND NOT EXISTS(SELECT 1 FROM shared_questions WHERE task_id=t.id AND status='pending')
              AND NOT EXISTS(SELECT 1 FROM pending_native_exits WHERE project_id=?1 AND slot_key IN (?2,'agent:'||t.agent_id))
              AND NOT EXISTS(SELECT 1 FROM native_runtime_task_deletions WHERE task_id=t.id))
          AND NOT EXISTS(SELECT 1 FROM usage_guard u,json_each(u.windows_json) w
              WHERE u.enabled AND json_extract(w.value,'$.blocking'))",
        params![task.project_id.to_string(),task.agent_slot(),runtime.to_string(),task.id.to_string(),attempt.to_string(),terminal,
            binding.endpoint,binding.server_incarnation,binding.durable_id.map(|id| id.to_string()),binding.workspace_id,binding.cwd,
            if stop { "stopping" } else { "closing_pane" }, fence.evidence, fence.processes, stop,
            task.agent_id.map(|id|id.to_string()),fence.dispatch,local])?;
    if changed == 0 { return Ok(false); }
    let now = crate::execution_support::now_ms();
    if stop {
        tx.execute("INSERT INTO worker_runtime_cleanup(runtime_id,project_id,stop_requested_ms,last_ms,decision,detail)
            VALUES(?1,?2,?3,?3,'stop_requested','Recovering the verified task-local return; awaiting exact worker exit.')
            ON CONFLICT(runtime_id) DO NOTHING", params![runtime.to_string(),task.project_id.to_string(),now])?;
    } else {
        tx.execute("UPDATE worker_runtime_cleanup SET last_ms=?2,decision='close_requested',
            detail='Recovery reserved the original guarded close after verified return and idle-shell readback.'
            WHERE runtime_id=?1", params![runtime.to_string(),now])?;
    }
    tx.commit()?;
    Ok(true)
}

/// Additional fence immediately before the one authorized sender acts.
/// A positive response is NOT permission to reissue a persisted request.
pub(crate) fn watch_stop_permitted(path: &Path, task: &Task, attempt: Uuid, sample: &WatchSample) -> Result<bool, StoreError> {
    Ok(watch_scope_db(&connect(path)?, task, attempt)?.is_some_and(|s|
        s.allowed && !s.spent && s.run == sample.run && s.runtime == sample.runtime &&
        s.clock.is_some_and(|c| !c.inhibited && c.stop == Some(StopState::Requested) && c.generation == s.generation && c.matches_request(sample))))
}

pub(crate) fn watch_stop_readback(path: &Path, task: &Task, attempt: Uuid, sample: &WatchSample,
    confirmed: bool, now: u64) -> Result<bool, StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(scope) = watch_scope_db(&tx, task, attempt)? else { return Ok(false) };
    let Some(mut clock) = scope.clock else { return Ok(false) };
    if scope.runtime != sample.runtime || scope.run != sample.run || !clock.matches_request(sample) { return Ok(false); }
    if clock.stop == Some(StopState::Confirmed) { return Ok(true); }
    clock.stop = Some(if confirmed { StopState::Confirmed } else { StopState::Unconfirmed });
    clock.last_ms = clock.last_ms.max(now);
    save_watch_db(&tx, task, attempt, &clock, scope.spent)?;
    tx.commit()?;
    Ok(confirmed)
}

fn stopped_report_db(db: &Connection, task: &Task, attempt: Uuid) -> Result<Option<GoalReport>, StoreError> {
    let Some(scope) = watch_scope_db(db, task, attempt)? else { return Ok(None) };
    let Some(clock) = scope.clock else { return Ok(None) };
    if clock.stop != Some(StopState::Confirmed) || clock.sample.runtime != scope.runtime || clock.sample.run != scope.run {
        return Ok(None);
    }
    let safe = !clock.effects_possible && !scope.prior_turn && scope.allowed && !clock.inhibited && clock.generation == scope.generation;
    let reason = if clock.effects_possible || scope.prior_turn {
        "Original command stopped; prior tool effects are unknown. Do not repeat external work."
    } else if !safe {
        "Original command stopped; intent changed or a gate inhibits automatic continuation."
    } else {
        "Original command stopped before effect-capable tools; no verified goal completion."
    };
    let actions = clock.sample.actions.iter().map(|a| a.label()).collect::<Vec<_>>().join(", ");
    let evidence = format!("Attempt {attempt}, runtime {}, run {}; elapsed {} ms since first observation. Original command stranded: native seat idle without a terminal receipt. Native sequence {}; recent actions [{}]. {}",
        scope.runtime, scope.run, clock.elapsed_ms(), clock.sample.sequence, actions, if safe {
            "Check existing changes and completed effects before doing any work. Continue only the unfinished work within the existing scope."
        } else { "Read the original receipt and custody. Do not infer success or replay without authorization." });
    Ok(Some(GoalReport { outcome: if safe { GoalOutcome::Partial } else { GoalOutcome::NeedsInput },
        replay_safe: safe, reason: reason.into(), evidence }))
}

pub(crate) fn watch_stop_report(path: &Path, task: &Task, attempt: Uuid) -> Result<Option<GoalReport>, StoreError> {
    stopped_report_db(&connect(path)?, task, attempt)
}

pub(crate) const WORKER_RECOVERY_DEADLINE_MS: u64 = 15 * 60 * 1000;

#[derive(Clone, Copy)]
pub(crate) enum WorkerIssue {
    CleanupIncomplete,
    CleanupReadback,
    ObservationUnknown,
    Persistence,
}

impl WorkerIssue {
    fn as_str(self) -> &'static str {
        match self {
            Self::CleanupIncomplete => "cleanup_incomplete",
            Self::CleanupReadback => "cleanup_readback",
            Self::ObservationUnknown => "unknown",
            Self::Persistence => "write_failure",
        }
    }
}

/// A repeated observation cannot create another incident, restart the deadline,
/// replace the first failure or grant dispatch authority.
pub(crate) fn record_worker_incident(
    path: &Path, task: &Task, attempt: Uuid, observation: WorkerIssue, detail: &str,
    cleanup: Option<(Uuid, &str)>, now: u64,
) -> Result<Option<String>, StoreError> {
    let detail: String = detail.chars().filter(|c| !c.is_control()).take(600).collect();
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (project, id, attempt) = (task.project_id.to_string(), task.id.to_string(), attempt.to_string());
    let (runtime, phase) = cleanup.map_or((None, None), |(runtime, phase)| (Some(runtime.to_string()), Some(phase)));
    let progress = format!("{} recorded subtasks; {} observed child agents", task.subtasks.len(), task.subagents.len());
    let recorded = tx.execute(
        "INSERT INTO task_worker_incidents
            (task_id,attempt_id,first_ms,last_ms,deadline_ms,first_failure,observation,detail,runtime_id,cleanup_phase,
             progress,play_generation,retry_spent,watch_json,first_cleanup_failure)
         SELECT t.id,a.attempt_id,?4,?4,?5,?6,?7,?6,?8,?9,?10,
            COALESCE((SELECT generation FROM project_playback_intent WHERE project_id=?1),0),
            EXISTS(SELECT 1 FROM task_goal_attempts WHERE task_id=?2 AND replay_attempt_id=?3),a.worker_watch,
            CASE WHEN ?7 IN ('cleanup_incomplete','cleanup_readback') THEN ?6 END
         FROM tasks t JOIN connection_task_attempts a ON a.task_id=t.id
         WHERE t.project_id=?1 AND t.id=?2 AND a.attempt_id=?3 AND t.status='doing'
           AND t.execution_state='running' AND t.native_source_json IS NULL
           AND (?8 IS NULL OR json_extract(a.worker_dispatch,'$.runtime.identity.id') IS NULL
             OR json_extract(a.worker_dispatch,'$.runtime.identity.id')=?8)
         ON CONFLICT(task_id,attempt_id) DO UPDATE SET
            last_ms=MAX(last_ms,excluded.last_ms), observation=excluded.observation, detail=excluded.detail,
            first_cleanup_failure=COALESCE(first_cleanup_failure,excluded.first_cleanup_failure),
            watch_json=COALESCE(excluded.watch_json,watch_json),
            runtime_id=COALESCE(excluded.runtime_id,runtime_id), cleanup_phase=COALESCE(excluded.cleanup_phase,cleanup_phase),
            progress=excluded.progress, escalated_ms=COALESCE(escalated_ms,
               CASE WHEN excluded.last_ms>=deadline_ms THEN excluded.last_ms END)
         WHERE resolved_ms IS NULL",
        params![project, id, attempt, now, now.saturating_add(WORKER_RECOVERY_DEADLINE_MS),
            detail, observation.as_str(), runtime, phase, progress],
    )?;
    if recorded == 0 {
        return Ok(None);
    }
    let (first, phase, runtime, progress, deadline, escalated, spent, cleanup_error):
        (String, Option<String>, Option<String>, String, u64, Option<u64>, bool, Option<String>) = tx.query_row(
        "SELECT first_failure,cleanup_phase,runtime_id,progress,deadline_ms,escalated_ms,retry_spent,first_cleanup_failure
         FROM task_worker_incidents WHERE task_id=?1 AND attempt_id=?2",
        params![id, attempt], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
    )?;
    let state = if escalated.is_some() { "Needs attention" } else { "Recovering" };
    let mut message = format!("{state} · Task {id}, attempt {attempt}: {detail}");
    if let Some(phase) = phase {
        message.push_str(&format!(" [runtime {}, cleanup {phase}]", runtime.as_deref().unwrap_or("unverified")));
    }
    if first != detail {
        message.push_str(&format!(". First observation: {first}"));
    }
    if let Some(cleanup_error) = cleanup_error.filter(|e| e != &first && e != &detail) {
        message.push_str(&format!(". First cleanup error: {cleanup_error}"));
    }
    message.push_str(&format!(". {progress}. Automatic retry: {}.", if spent { "already used" } else { "not authorized by this check" }));
    if escalated.is_some() {
        message.push_str(" Check the original runtime and receipt, or leave the task on hold. Trackr must verify cleanup and the final result before completing this attempt. Don't close a pane you haven't verified.");
    } else {
        message.push_str(&format!(" Waiting for a verified status or receipt. This attempt will need attention at {deadline} Unix ms."));
    }
    tx.execute("UPDATE tasks SET execution_error=?2 WHERE id=?1 AND execution_error IS NOT ?2", params![id, message])?;
    tx.commit()?;
    Ok(Some(message))
}

pub(crate) fn worker_recoveries(path: &Path, project: Uuid, task: Uuid) -> Result<Vec<crate::types::WorkerRecovery>, StoreError> {
    let db = connect(path)?;
    let mut query = db.prepare(
        "SELECT i.attempt_id,first_ms,last_ms,deadline_ms,first_failure,observation,detail,
                runtime_id,cleanup_phase,progress,i.play_generation,retry_spent,escalated_ms,resolved_ms,disposition,watch_json,first_cleanup_failure,
                o.state,o.inspected,o.requested,o.verified,o.diagnostic
         FROM task_worker_incidents i JOIN tasks t ON t.id=i.task_id LEFT JOIN recovery_owner_turns o
           ON o.task_id=i.task_id AND o.attempt_id=i.attempt_id
         WHERE t.project_id=?1 AND t.id=?2 ORDER BY first_ms,i.attempt_id",
    )?;
    Ok(query.query_map(params![project.to_string(), task.to_string()], |r| {
        let runtime: Option<String> = r.get(7)?;
        let clock = decode_clock(r.get::<_, Option<String>>(15)?.as_deref())?;
        let stop = clock.as_ref().and_then(|c| c.stop);
        let resolved_ms: Option<u64> = r.get(13)?;
        let phase: Option<String> = r.get(8)?;
        let mut capabilities = vec!["read_attempt_history".into()];
        let next_readback = if resolved_ms.is_some() {
            "Read the committed disposition and downstream admission; this incident is historical."
        } else if r.get_ref(5)?.as_str()? == "routing_projection" {
            capabilities.push("repair_terminal_decision_index".into());
            "Compare the current connection revision, source attempt, latest terminal event and unconsumed grant. Never rerun the evaluator."
        } else if r.get_ref(5)?.as_str()? == "goal_decision" {
            capabilities.push("request_bound_goal_permission".into());
            "Read the immutable goal report and the bound recovery question. Only a committed, current answer authorizes the listed action."
        } else {
            capabilities.push("read_scoped_terminal_receipt".into());
            capabilities.push("read_native_custody".into());
            match stop {
                Some(StopState::Requested | StopState::Unconfirmed) =>
                    "Read the original guarded response and current command custody. A missing response is not permission to issue another stop.",
                Some(StopState::Confirmed) =>
                    "Check for a late original terminal receipt, verified cleanup, and any prior effect-capable tool before settlement.",
                None if phase.is_some() =>
                    "Read the original root and descendant identities, exact pane custody and terminal receipt. A surviving shell is not a worker.",
                None => "Read the exact command's progress, scoped terminal receipt, and native occupancy without closing or redispatching.",
            }
        };
        let first_failure: String = r.get(4)?;
        let mut detail: String = r.get(6)?;
        if let Some(cleanup) = r.get::<_, Option<String>>(16)?.filter(|e| e != &first_failure && e != &detail) {
            detail.push_str(&format!(". First cleanup error: {cleanup}"));
        }
        let mut recent_actions: Vec<String> = clock.as_ref().map(|c| c.sample.actions.iter().map(|a| a.label().to_owned()).collect()).unwrap_or_default();
        if let Some(state) = r.get::<_, Option<String>>(17)? {
            detail.push_str(&format!(". Trackr Orchestrator: {state}"));
            if let Some(reason) = r.get::<_, Option<String>>(21)? { detail.push_str(&format!(" ({reason})")); }
            for (col, label) in [(18,"owner_inspected"),(19,"owner_requested_reconciliation"),(20,"owner_verified_settlement")] {
                if r.get::<_,bool>(col)? { recent_actions.push(label.into()); }
            }
            recent_actions.drain(..recent_actions.len().saturating_sub(8));
            if state == "active" { capabilities.push("owner_inspect_reconcile_verify".into()); }
        }
        Ok(crate::types::WorkerRecovery {
            attempt_id: stored_uuid(row_text(r, 0)?)?, first_ms: r.get(1)?, last_ms: r.get(2)?,
            deadline_ms: r.get(3)?, first_failure, observation: r.get(5)?,
            detail, runtime_id: runtime.as_deref().map(stored_uuid).transpose()?.or_else(|| clock.as_ref().map(|c| c.sample.runtime)),
            cleanup_phase: phase, progress: r.get(9)?, play_generation: r.get(10)?,
            retry_spent: r.get(11)?, escalated_ms: r.get(12)?, resolved_ms, disposition: r.get(14)?,
            run_id: clock.as_ref().map(|c| c.sample.run),
            elapsed_ms: clock.as_ref().map_or(r.get::<_, u64>(2)?.saturating_sub(r.get(1)?), WatchClock::elapsed_ms),
            recent_actions,
            stop_state: stop.map(|s| match s { StopState::Requested => "requested", StopState::Unconfirmed => "unconfirmed",
                StopState::Confirmed => "confirmed" }.into()),
            capabilities, next_readback: next_readback.into(),
        })
    })?.collect::<Result<Vec<_>, _>>()?)
}

fn resolve_worker_incident_db(db: &Connection, id: &str, attempt: &str, disposition: &str) -> Result<(), StoreError> {
    db.execute(
        "UPDATE task_worker_incidents SET resolved_ms=?3, disposition=?4
         WHERE task_id=?1 AND attempt_id=?2 AND resolved_ms IS NULL",
        params![id, attempt, crate::execution_support::now_ms(), disposition],
    )?;
    Ok(())
}

pub(crate) fn request_worker_cancel(path: &Path, task: &Task, attempt: Uuid) -> Result<(), StoreError> {
    if connect(path)?.execute(
        "UPDATE connection_task_attempts SET worker_cancelled=1
         WHERE task_id=?2 AND attempt_id=?3
           AND EXISTS(SELECT 1 FROM tasks WHERE id=?2 AND project_id=?1
             AND status='doing' AND execution_state='running' AND native_source_json IS NULL)",
        params![task.project_id.to_string(), task.id.to_string(), attempt.to_string()],
    )? != 1 {
        return Err(StoreError::RunningConflict);
    }
    Ok(())
}

pub(crate) fn playback_intent(path: &Path, project: Uuid) -> Result<bool, StoreError> {
    Ok(connect(path)?.query_row(
        "SELECT COALESCE((SELECT playing FROM project_playback_intent WHERE project_id=?1),0)",
        [project.to_string()], |row| row.get(0),
    )?)
}

pub(crate) fn set_playback_intent(path: &Path, project: Uuid, playing: bool) -> Result<(), StoreError> {
    let mut db=connect(path)?;
    let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    set_playback_intent_db(&tx,project,playing)?;
    tx.commit()?;
    Ok(())
}

fn set_playback_intent_db(db: &Connection, project: Uuid, playing: bool) -> Result<(), StoreError> {
    if playing && let Some(reason) = db.query_row(
        "SELECT goals_invalid_reason FROM projects WHERE id=?1", [project.to_string()], |row| row.get::<_, Option<String>>(0),
    )? {
        return Err(workspace_goals::decision_conflict(&reason));
    }
    let changed = db.execute(
        "INSERT INTO project_playback_intent(project_id,playing,generation) VALUES(?1,?2,1)
         ON CONFLICT(project_id) DO UPDATE SET playing=excluded.playing,generation=generation+1
         WHERE playing<>excluded.playing",
        params![project.to_string(), playing],
    )?;
    if playing && changed != 0 {
        goal_recovery::rearm_unreserved(db,project)?;
    }
    Ok(())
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
        .map_err(crate::execution_support::ExecutionError::from)?;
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
/// Missing tasks must not create execution authority.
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

// Test fixtures also construct legacy rows predating goal reports. Do not
// expose a bare success flag as a production managed completion API.
#[cfg(test)]
pub(crate) fn finish_execution(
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

/// Returns immutable settlement evidence in admission order, not execution authority.
pub fn goal_attempts_in(path: &Path, project_id: Uuid, id: Uuid) -> Result<Vec<GoalAttempt>, StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction()?;
    if !tx.prepare("SELECT 1 FROM tasks WHERE project_id=?1 AND id=?2")?
        .exists(params![project_id.to_string(), id.to_string()])?
    {
        return Err(StoreError::NotFound);
    }
    let mut statement = tx.prepare(
        "SELECT attempt_id,report_json,disposition,execution_succeeded,execution_error,wait_prerequisite_ids_json,
            parent_attempt_id,json_quote(json_extract(effect_checkpoint_json,'$.class')),diagnostic_readback FROM task_goal_attempts
         WHERE task_id=?1 ORDER BY sequence"
    )?;
    let attempts = statement.query_map([id.to_string()], |row| {
        Ok(GoalAttempt {
            attempt_id: stored_uuid(row_text(row, 0)?)?,
            report: serde_json::from_str(row_text(row, 1)?).map_err(|e|
                rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e)))?,
            disposition: row.get(2)?,
            execution_succeeded: row.get(3)?,
            execution_error: row.get(4)?,
            wait_prerequisite_ids: serde_json::from_str(row_text(row,5)?).map_err(|e|
                rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e)))?,
            parent_attempt_id: row.get::<_,Option<String>>(6)?.as_deref().map(stored_uuid).transpose()?,
            checkpoint: serde_json::from_str(row_text(row,7)?).map_err(|e|
                rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e)))?,
            diagnostic_readback: row.get(8)?,
        })
    })?.collect::<Result<Vec<_>, _>>()?;
    Ok(attempts)
}

/// Only the live claim can read its linked continuation. No transcript scanning
/// or "last N" query can cross an operator's fresh admission boundary.
pub fn goal_retry_summary(path: &Path, task: &Task) -> Result<Option<String>, StoreError> {
    let Some(attempt) = task.execution_attempt else { return Ok(None) };
    let db = connect(path)?;
    let plan = db.query_row(
        "SELECT g.report_json, g.disposition, a.goal_scope_current AND NOT a.worker_cancelled AND
            (a.source_decision_id IS NULL OR EXISTS(SELECT 1 FROM goal_retry_traversals v
                WHERE v.task_id=a.task_id AND v.attempt_id=a.attempt_id)), g.attempt_id,
            prior.attempt_id,prior.report_json,
            json_extract(prior.report_json,'$.evidence') IS json_extract(g.report_json,'$.evidence'),
            origin.attempt_id,origin.report_json,g.wait_prerequisite_ids_json
         FROM tasks t JOIN connection_task_attempts a ON a.task_id=t.id
         JOIN task_goal_attempts g ON g.task_id=t.id AND g.replay_attempt_id=a.attempt_id
         LEFT JOIN task_goal_attempts prior ON g.disposition IN ('repair_scheduled','prerequisite_wait') AND prior.task_id=t.id
            AND prior.replay_attempt_id=g.attempt_id
         LEFT JOIN task_goal_attempts origin ON g.disposition='prerequisite_wait' AND origin.task_id=t.id
            AND origin.replay_attempt_id=prior.attempt_id
         WHERE t.id=?1 AND t.project_id=?2 AND a.attempt_id=?3 AND t.status='doing' AND t.execution_state='running'",
        params![task.id.to_string(), task.project_id.to_string(), attempt.to_string()], |r| {
            let summary = if row_text(r,1)? == "diagnostic_scheduled" {
                format!("Read-only diagnostic of attempt {}. Inspect its native checkpoint and the original goal; do not run or repeat its operation.",row_text(r,3)?)
            } else if row_text(r,1)? == "repair_scheduled" {
                format!("Changed-approach diagnostic/repair for this same goal and owner. {}\n\
                    Prior attempt {}: {}\nMost recent attempt {}: {}. Reconcile existing effects; do not repeat completed work.",
                    goal_recovery::repair_step(r.get(6)?),row_text(r,4)?,row_text(r,5)?,row_text(r,3)?,row_text(r,0)?)
            } else if row_text(r,1)? == "prerequisite_wait" {
                format!("Final conditional diagnostic/repair. Prerequisite success verified for {}. Read the new prerequisite outputs first and compare them with the three prior reports. Use a different fix only if those facts support it. Do not repeat a prior external effect. No more automatic attempts are available.\nOriginal attempt {}: {}\nSecond attempt {}: {}\nRepair attempt {}: {}",
                    row_text(r,9)?,row_text(r,7)?,row_text(r,8)?,row_text(r,4)?,row_text(r,5)?,row_text(r,3)?,row_text(r,0)?)
            } else { r.get(0)? };
            Ok((r.get::<_,bool>(2)?,summary))
        },
    ).optional()?;
    match plan {
        Some((false,_)) => Err(StoreError::Conflict("Continuation scope changed before dispatch; no replay authorized.".into())),
        Some((true,prompt)) => Ok(Some(prompt)),
        None => Ok(None),
    }
}

#[cfg(test)]
pub(crate) fn finish_execution_in(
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
        path, project_id, id, expected_attempt, success, output, error, subtasks, advance, false, None,
    )
}

#[cfg(test)]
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
    goal: Option<&GoalReport>,
) -> Result<Option<Task>, StoreError> {
    settle_worker_in(path, project_id, id, expected_attempt, success, output, error,
        subtasks, advance, defer_failure, goal.map_or(AttemptGoal::NotRequested, |report| AttemptGoal::Required(Some(report))), WorkerSettlement::Returned).map(|r|r.map(|(task,_)|task))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerSettlement {
    Returned,
    Recovered,
    LostBeforeDispatch,
    WatchdogStopped,
    GoneWithUnknownEffects,
    Cancelled,
}

pub(crate) enum AttemptGoal<'a> {
    NotRequested,
    Required(Option<&'a GoalReport>),
}

pub(crate) fn settle_worker_in(
    path: &Path, project_id: Uuid, id: Uuid, expected_attempt: Uuid, success: bool,
    output: &str, error: Option<&str>, subtasks: &[String], advance: bool, defer_failure: bool,
    goal: AttemptGoal<'_>, settlement: WorkerSettlement,
) -> Result<Option<(Task,bool)>, StoreError> {
    let subtasks_json = serde_json::json!(subtasks).to_string();
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    reject_native_id(&transaction, project_id, id)?;
    let task_id = id;
    let id = task_id.to_string();
    let execution_succeeded = success;
    let goal_required = matches!(goal, AttemptGoal::Required(_));
    let goal = match goal { AttemptGoal::Required(report) => report, AttemptGoal::NotRequested => None };
    let attempt = expected_attempt.to_string();
    let lost = settlement == WorkerSettlement::LostBeforeDispatch;
    let stopped = settlement == WorkerSettlement::WatchdogStopped;
    if stopped && success { return Ok(None); }
    let accepted = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks t JOIN connection_task_attempts a ON a.task_id=t.id
         WHERE t.id=?1 AND t.project_id=?2 AND t.native_source_json IS NULL
           AND t.status='doing' AND t.execution_state='running' AND a.attempt_id=?3
           AND (?4 OR a.worker_cancelled=?5)
           AND (NOT ?8 OR a.worker_cleanup_verified OR a.worker_dispatch IS NULL OR a.worker_dispatch='null'
             OR (t.recovery_origin_attempt IS NULL AND NOT EXISTS(SELECT 1 FROM task_context_spaces WHERE task_id=t.id)))
           AND (NOT ?6 OR (a.worker_dispatch='null' AND NOT a.worker_prior_turn AND a.worker_candidate IS NULL AND a.worker_result IS NULL))
           AND (NOT ?7 OR (a.worker_result IS NULL AND a.worker_candidate IS NULL
             AND json_extract(a.worker_watch,'$.stop') IS NULL)))",
        params![id, project_id.to_string(), attempt, settlement == WorkerSettlement::Returned,
            settlement == WorkerSettlement::Cancelled, lost,
            settlement == WorkerSettlement::GoneWithUnknownEffects, settlement == WorkerSettlement::Recovered],
        |row| row.get::<_, bool>(0),
    )?;
    if !accepted {
        return Ok(None);
    }
    let (parent, scoped, repair_available, repeated_evidence, parent_disposition, source_class, checkpoint_json,
        diagnostic_readback, enrolled, play_armed, published) = transaction.query_row(
        "SELECT g.attempt_id, a.goal_scope_current AND NOT a.worker_cancelled AND
            (a.source_decision_id IS NULL OR EXISTS(SELECT 1 FROM goal_retry_traversals v
                WHERE v.task_id=a.task_id AND v.attempt_id=a.attempt_id)) AND
            NOT EXISTS(SELECT 1 FROM connection_task_admissions s WHERE s.task_id=a.task_id AND
                (s.decision_id IS NOT a.source_decision_id OR s.choice_id IS NOT a.source_choice_id)),
            g.disposition IS 'retry_scheduled' AND g.execution_succeeded AND NOT g.imported
                AND json_extract(g.report_json,'$.replay_safe')=1
                AND (a.goal_play_armed OR EXISTS(SELECT 1 FROM project_playback_intent WHERE project_id=?3 AND playing)),
            json_extract(g.report_json,'$.evidence') IS ?4, g.disposition,json_extract(g.effect_checkpoint_json,'$.class'),
            CASE WHEN a.worker_dispatch='null' AND NOT a.worker_prior_turn AND NOT a.worker_cancelled AND a.worker_candidate IS NULL
              AND json_type(a.worker_result,'$.undispatched_goal')='true' AND json_type(a.worker_result,'$.success')='false'
              AND t.task_kind='standard' AND (t.task_config_json IS NULL OR json_extract(t.task_config_json,'$.type')='subagents')
              THEN '{\"class\":\"pre_send\"}' ELSE a.effect_checkpoint_json END,a.diagnostic_readback,
            (COALESCE(a.worker_dispatch!='null',0) OR a.worker_result IS NOT NULL) AND t.task_kind='standard'
              AND (t.task_config_json IS NULL OR json_extract(t.task_config_json,'$.type')='subagents'),
            (a.goal_play_armed OR EXISTS(SELECT 1 FROM project_playback_intent WHERE project_id=?3 AND playing)),
            CASE WHEN json_valid(a.worker_dispatch) THEN json_type(a.worker_dispatch,'$.runtime.identity.id') IS 'text'
                AND json_type(a.worker_dispatch,'$.run') IS 'text' AND json_extract(a.worker_dispatch,'$.runtime.identity.project') IS ?3 ELSE 0 END
         FROM connection_task_attempts a LEFT JOIN task_goal_attempts g
            ON g.task_id=a.task_id AND g.replay_attempt_id=a.attempt_id AND NOT g.imported
            JOIN tasks t ON t.id=a.task_id WHERE a.task_id=?1 AND a.attempt_id=?2",
        params![id, attempt,project_id.to_string(),goal.map(|r|r.evidence.as_str())],
        |r| Ok((r.get::<_,Option<String>>(0)?,r.get::<_,bool>(1)?,r.get::<_,bool>(2)?,r.get::<_,bool>(3)?,
            r.get::<_,Option<String>>(4)?,r.get::<_,Option<String>>(5)?,r.get::<_,Option<String>>(6)?,
            r.get::<_,Option<bool>>(7)?,r.get::<_,bool>(8)?,r.get::<_,bool>(9)?,r.get::<_,bool>(10)?)),
    )?;
    let retry = parent.is_some();
    let diagnostic_attempt = parent_disposition.as_deref()==Some("diagnostic_scheduled");
    let changed_approach_attempt = parent_disposition.as_deref()==Some("repair_scheduled");
    // The store's pre-publication fence is positive evidence: no managed prompt was published.
    let checkpoint_json = if lost { Some(r#"{"class":"pre_send"}"#.to_owned()) } else { checkpoint_json };
    let checkpoint:Option<EffectCheckpoint> = checkpoint_json.as_deref().map(serde_json::from_str).transpose()
        .map_err(crate::execution_support::ExecutionError::from)?;
    // Never accept caller-provided replay safety or an earlier readback of
    // Play intent. The result and admission decision share this transaction.
    let stopped_report;
    let goal = if stopped {
        let task = get_connection_in(&transaction, project_id, task_id)?;
        let Some(report) = stopped_report_db(&transaction, &task, expected_attempt)? else { return Ok(None) };
        stopped_report = report;
        Some(&stopped_report)
    } else { goal };
    let had_report = goal.is_some();
    let goal = goal.filter(|r| !lost && r.validate().is_ok());
    // Bare success cannot satisfy a required goal. An operational failure without
    // enrollment, checkpoint or prior grant is not a missing provider outcome.
    let needs_report = (goal_required && success) || had_report || enrolled || lost || retry || checkpoint.is_some();
    // Only an actual missing authored fact can justify a final conditional
    // turn. Snapshot the UUIDs before releasing the worker, in this same
    // settlement; neither Pause, elapsed time nor a new goal report guesses one.
    let clean = success && matches!(settlement, WorkerSettlement::Returned | WorkerSettlement::Recovered);
    let budget=if retry {goal_recovery::progress_budget(&transaction,&id,&attempt,checkpoint.as_ref())?} else {Default::default()};
    let required: std::borrow::Cow<'_,str> = if changed_approach_attempt && scoped && clean
        && goal.is_some_and(|r| r.replay_safe && matches!(r.outcome,GoalOutcome::Partial|GoalOutcome::Failed)) {
        transaction.query_row("SELECT json_group_array(req.value) FROM tasks t,json_each(t.prerequisite_ids_json) req
            JOIN tasks b ON b.id=req.value AND b.project_id=t.project_id AND b.native_source_json IS NULL
            WHERE t.id=?1 AND NOT EXISTS(SELECT 1 FROM satisfied_prerequisites s WHERE s.id=b.id)",
            [&id],|row|row.get::<_,String>(0))?.into()
    } else { "[]".into() };
    let new_progress = changed_approach_attempt && scoped && clean && play_armed && required=="[]" && budget.novel_target_state;
    let disposition = goal.map(|report| match report.outcome {
        _ if !success && !lost && !stopped => "waiting",
        _ if !scoped => "waiting",
        _ if checkpoint.as_ref().is_some_and(|c|c.class==EffectClass::ConfirmedFailure) => "waiting",
        _ if diagnostic_attempt && (!clean || diagnostic_readback!=Some(true) || !matches!(source_class.as_deref(),
            Some("committed_action"|"pre_send"))) => "waiting",
        GoalOutcome::Succeeded if diagnostic_attempt && source_class.as_deref()!=Some("committed_action") => "waiting",
        GoalOutcome::Succeeded => "achieved",
        GoalOutcome::NeedsInput => "waiting",
        GoalOutcome::Failed | GoalOutcome::Partial if !report.replay_safe => "waiting",
        GoalOutcome::Failed | GoalOutcome::Partial if diagnostic_attempt && source_class.as_deref()!=Some("pre_send") => "waiting",
        GoalOutcome::Failed | GoalOutcome::Partial if !retry => "retry_scheduled",
        GoalOutcome::Failed | GoalOutcome::Partial if budget.repairs<3 && (repair_available || diagnostic_attempt && play_armed || new_progress) && clean => "repair_scheduled",
        GoalOutcome::Failed | GoalOutcome::Partial if new_progress => "diagnostic_scheduled",
        GoalOutcome::Failed | GoalOutcome::Partial if required != "[]" => "prerequisite_wait",
        GoalOutcome::Failed | GoalOutcome::Partial => "escalated",
    }).or_else(||needs_report.then_some(if checkpoint.is_some() && scoped && play_armed && !diagnostic_attempt && !budget.missing_probed
        && matches!(settlement, WorkerSettlement::Returned|WorkerSettlement::Recovered|WorkerSettlement::LostBeforeDispatch|WorkerSettlement::GoneWithUnknownEffects) {
        "diagnostic_scheduled"
    } else {"waiting"}));
    // Submission is not replay authority. Preserve the native result and any
    // restricted diagnostic; that diagnostic cannot mint a later mutating repair.
    let candidate_hold = matches!(disposition, Some("retry_scheduled" | "repair_scheduled" | "prerequisite_wait"))
        && completion_checks::possible_contributor(&transaction,&id,&attempt,if diagnostic_attempt {parent.as_deref()} else {None})?;
    let disposition = if candidate_hold {Some("waiting")} else {disposition};
    let success = disposition.map_or(success, |d| d == "achieved");
    let replay = matches!(disposition, Some("retry_scheduled" | "diagnostic_scheduled" | "repair_scheduled" | "prerequisite_wait"));
    // A clean native return with an unmet goal holds that task's admission
    // and success-dependent work. It is not an operator Pause of other lanes.
    if !success && !replay && checkpoint.is_none() && !diagnostic_attempt && !(execution_succeeded && disposition.is_some())
        && !(published && enrolled && goal.is_none())
        && !defer_failure && !stopped && settlement != WorkerSettlement::GoneWithUnknownEffects {
        set_playback_intent_db(&transaction, project_id, false)?;
    }
    let diagnostic = disposition.filter(|d| *d != "achieved").map(|d| {
        let mut message = format!("Goal {d}: {}", goal.map_or("No verified structured goal report.",|report|report.reason.as_str()));
        if candidate_hold {
            message.push_str(". A completion candidate was submitted during this attempt or the attempt being diagnosed. Keep the receipt and verify the candidate independently. No automatic retry is authorized.");
        } else if d=="diagnostic_scheduled" {
            message.push_str(" Only a new read-only check of this task by the same owner is authorized. Check what changed before continuing.");
        } else if diagnostic_attempt && d=="waiting" {
            message.push_str(" Check the original target and any external receipts. Don't mark the task successful or repeat the work if evidence is missing, inconsistent or unclear.");
        } else if d == "repair_scheduled" {
            message.push_str(". Next action: ");
            message.push_str(goal_recovery::repair_step(repeated_evidence));
        } else if d == "prerequisite_wait" {
            message.push_str(". Waiting for these prerequisites to succeed: ");
            message.push_str(&required);
            message.push_str(". Once Trackr verifies all of them, the original owner may use their new results to try one fix. Play won't skip this wait.");
        } else if !scoped {
            message.push_str(". Check the task's scope, owner, cancellation status and selected Connection before starting again. The previous attempt can't continue.");
        } else if d == "escalated" {
            message.push_str(". No automatic attempts remain. Review the evidence and choose Leave held or Close as failed. Only a decision for this attempt or a manual start of this task can change the hold. Play won't release it.");
        } else if d == "waiting" && goal.is_some_and(|report|report.outcome == GoalOutcome::NeedsInput) {
            message.push_str(". Provide or verify the missing input listed in the report before authorizing another attempt. If it's unavailable, leave the task on hold. Play won't answer the question.");
        } else if d == "waiting" {
            message.push_str(". Don't repeat the work. Check the target against any external receipts. Keep the task on hold until an operator verifies the result and explicitly authorizes the next action.");
        }
        if let Some(error) = error {
            message.push_str(" Native execution: ");
            message.push_str(error);
        }
        message
    });
    let updated = transaction.execute(
        "UPDATE tasks SET status=CASE WHEN ?2 THEN 'done' WHEN ?8 THEN 'todo' ELSE status END,
             execution_state=CASE WHEN ?2 THEN 'succeeded' WHEN ?9 THEN 'idle' ELSE 'failed' END,
             execution_output=?3, execution_error=CASE WHEN ?2 THEN NULL ELSE COALESCE(?4, 'Task execution failed') END,
             subtasks_json=?5
         WHERE id=?1 AND project_id=?6 AND native_source_json IS NULL AND status='doing' AND execution_state='running'
           AND EXISTS(SELECT 1 FROM connection_task_attempts WHERE task_id=tasks.id AND attempt_id=?7)",
        params![id, success, output, diagnostic.as_deref().or(error), subtasks_json,
            project_id.to_string(), attempt, defer_failure || disposition.is_some(), replay],
    )?;
    if updated == 0 {
        transaction.commit()?;
        return Ok(None);
    }
    if stopped && !replay {
        transaction.execute(
            "UPDATE task_worker_incidents SET escalated_ms=COALESCE(escalated_ms,last_ms),
                disposition=?3, detail=?4 WHERE task_id=?1 AND attempt_id=?2 AND resolved_ms IS NULL",
            params![id, attempt, disposition, goal.expect("watchdog settlement has a scoped report").reason],
        )?;
    } else {
        resolve_worker_incident_db(&transaction, &id, &attempt,
            disposition.unwrap_or(if success { "completed" } else { "unresolved_effects" }))?;
    }
    if let Some(disposition) = disposition {
        transaction.execute(
            "INSERT INTO task_goal_attempts(task_id,attempt_id,report_json,execution_output,disposition,replay_pending,execution_succeeded,execution_error,wait_prerequisite_ids_json,
                parent_attempt_id,effect_checkpoint_json,diagnostic_readback)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![id, attempt, serde_json::to_string(&goal).expect("goal report serializes"), output, disposition,
                replay, execution_succeeded, error,if disposition=="prerequisite_wait" {required.as_ref()} else {"[]"},parent,checkpoint_json,diagnostic_readback],
        )?;
        if execution_succeeded && goal.is_some() && matches!(disposition,"waiting"|"escalated") {
            goal_recovery::record(&transaction,&id,&attempt,project_id,diagnostic.as_deref().expect("held attempt has a diagnostic"),
                &goal.expect("validated above").reason)?;
        }
    }
    if replay {
        // Continue the exact traversal only while its selected receipt and
        // configuration still match. No resolution, traversal count, branch
        // selection or downstream routing is performed here.
        transaction.execute(
            "INSERT INTO connection_task_admissions(task_id,decision_id,choice_id)
             SELECT task_id,decision_id,choice_id FROM goal_retry_traversals WHERE task_id=?1 AND attempt_id=?2
             ON CONFLICT(task_id) DO NOTHING",
            params![id, attempt],
        )?;
    }
    if !success && defer_failure && disposition.is_none() {
        transaction.execute(
            "INSERT INTO presence_deferred_tasks(task_id,reason) VALUES(?1,'failure')
             ON CONFLICT(task_id) DO UPDATE SET reason='failure'",
            [&id],
        )?;
    }
    let task = get_connection_in(&transaction, project_id, task_id)?;
    crate::questions::finish_human_db(&transaction, task_id)?;
    let routing = success
        && crate::routing::task_completed_in(&transaction, project_id, &task, expected_attempt)?;
    if success && advance && !routing {
        promote_next_db(&transaction, project_id, RetryAuthority::None)?;
    }
    let playing=transaction.query_row("SELECT EXISTS(SELECT 1 FROM project_playback_intent WHERE project_id=?1 AND playing)",
        [project_id.to_string()],|r|r.get(0))?;
    transaction.commit()?;
    Ok(Some((task,playing)))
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
    interrupt_running_scope(path, None, error)
}

pub fn interrupt_running_in(path: &Path, project_id: Uuid, error: &str) -> Result<(), StoreError> {
    interrupt_running_scope(path, Some(project_id), error)
}

fn interrupt_running_scope(path: &Path, project: Option<Uuid>, error: &str) -> Result<(), StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let project = project.map(|id| id.to_string());
    // A crash after a real ordinary admission has unknown side effects. Do
    // not manufacture an attempt identity for legacy rows or imported tasks.
    tx.execute(
        "INSERT INTO task_goal_attempts(task_id,attempt_id,report_json,execution_output,disposition,execution_succeeded,execution_error,
            parent_attempt_id,effect_checkpoint_json,diagnostic_readback)
         SELECT t.id,a.attempt_id,'null',COALESCE(t.execution_output,''),'waiting',0,?2,parent.attempt_id,a.effect_checkpoint_json,a.diagnostic_readback
         FROM tasks t JOIN connection_task_attempts a ON a.task_id=t.id
         LEFT JOIN task_goal_attempts parent ON parent.task_id=t.id AND parent.replay_attempt_id=a.attempt_id
         WHERE t.execution_state='running' AND t.native_source_json IS NULL
           AND t.task_kind='standard'
           AND (t.task_config_json IS NULL OR json_extract(t.task_config_json,'$.type')='subagents')
           AND (?1 IS NULL OR t.project_id=?1)
         ON CONFLICT(task_id,attempt_id) DO NOTHING",
        params![project, error],
    )?;
    tx.execute(
        "UPDATE tasks SET execution_state='failed',execution_error=?1
         WHERE (?2 IS NULL OR project_id=?2) AND execution_state='running' AND native_source_json IS NULL",
        params![error, project],
    )?;
    tx.commit()?;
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
    get_connection_in_at(connection, project_id, id, None)
}

pub(crate) fn get_connection_in_at(
    connection: &Connection, project_id: Uuid, id: Uuid, sampled_at: Option<u64>,
) -> Result<Task, StoreError> {
    let mut task = connection
        .query_row(
            &format!("SELECT {COLUMNS} FROM tasks WHERE id=?1 AND project_id=?2"),
            params![id.to_string(), project_id.to_string()],
            |row| task_from_row_at(row, sampled_at),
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
            "This imported Ask User task needs a new target. Select the external tab and agent, then save the task before selecting Play.".into(),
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
    task_from_row_at(row, None)
}

fn task_from_row_at(row: &rusqlite::Row<'_>, sampled_at: Option<u64>) -> rusqlite::Result<Task> {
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
        isolated_agent: row.get(21)?,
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
        elapsed_ms: match (sampled_at, row.get::<_, Option<u64>>(23)?) {
            (Some(now), Some(start)) if status == "doing" && execution_state == "running" => now.checked_sub(start),
            _ => row.get(22)?,
        },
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
            occupancy_id: None,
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
        elapsed_ms: None,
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

    #[test]
    fn simultaneous_goals_writers_cannot_overwrite_or_leak_across_projects() {
        let root = tempdir().unwrap();
        let db = root.path().join("goals.db");
        test_initialize(&db).unwrap();
        let project = test_create_project(&db, "Other".into()).unwrap().id;
        let barrier = Barrier::new(2);
        let write = |goals: &str| {
            barrier.wait();
            set_project_goals(&db, project, UpdateProjectGoals { goals: goals.into(), expected_revision: 0 })
        };
        thread::scope(|scope| {
            let first = scope.spawn(|| write("first"));
            let second = write("second");
            let (winner, loser) = match (first.join().unwrap(), second) {
                (Ok(winner), Err(loser)) | (Err(loser), Ok(winner)) => (winner, loser),
                _ => panic!("exactly one write must commit"),
            };
            assert!(matches!(loser, StoreError::ProjectConflict(_)));
            assert_eq!(winner.revision, 1);
            assert_eq!(project_goals(&db, project).unwrap(), winner);
        });
        delete_project(&db, project).unwrap();
        assert!(matches!(project_goals(&db, project), Err(StoreError::ProjectNotFound)));
        assert_eq!(project_goals(&db, DEFAULT_PROJECT_ID).unwrap(), ProjectGoals {
            goals: String::new(), revision: 0,
        });
    }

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

    fn manual_start(path: &Path, task: &Task, predecessor: Option<Uuid>) -> Task {
        let TaskStatusResult::Task(task) = start_task_in(
            path, task.project_id, task.id, predecessor, None, None,
        ).unwrap() else { panic!("expected a managed task admission") };
        task
    }

    fn interruption(subtask: &str) -> crate::queue::ExecutionResult {
        crate::queue::ExecutionResult::failure("interrupted").with_subtasks(vec![subtask.into()])
    }

    fn reported(path: &Path, task: &Task, report: &GoalReport, error: Option<&str>) -> Option<Task> {
        finish_queue_execution_in(path, task.project_id, task.id, task.execution_attempt.unwrap(),
            error.is_none(), "unaltered native output", error, &[], false, false, Some(report)).unwrap()
    }

    #[test]
    fn paused_goal_continuation_frees_serial_capacity_but_not_its_owner_or_grant() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("paused-repair.sqlite");
        test_initialize(&path).unwrap();
        let create_owner = |name: &str| create_managed_agent_in(&path, DEFAULT_PROJECT_ID,
            serde_json::from_value(serde_json::json!({"name":name, "color":"#123abc", "model":"provider/model"})).unwrap(),
        ).unwrap().id;
        let a = create_owner("Recovering");
        let b = create_owner("Independent");
        let card = |title: &str, owner| create(&path, CreateTask { agent_id: Some(owner), ..input(title) }).unwrap();
        let original = card("Unfinished goal", a);
        card("Same owner, not eligible", a);
        let other = card("Independent work", b);
        set_playback_intent(&path, DEFAULT_PROJECT_ID, true).unwrap();
        let first = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(first.id, original.id);
        reported(&path, &first, &goal(GoalOutcome::Partial, true), None).unwrap();
        control_managed_agent_in(&path, DEFAULT_PROJECT_ID, a, ControlManagedAgent { playing: false }).unwrap();
        let admitted = claim_task(&path, false).unwrap().unwrap();
        assert_eq!((admitted.id, admitted.agent_id), (other.id, Some(b)));
        let history = goal_attempts_in(&path, DEFAULT_PROJECT_ID, original.id).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].attempt_id, first.execution_attempt.unwrap());
        reported(&path, &admitted, &goal(GoalOutcome::Succeeded, false), None).unwrap();
        assert!(claim_task(&path, false).unwrap().is_none());
        control_managed_agent_in(&path, DEFAULT_PROJECT_ID, a, ControlManagedAgent { playing: true }).unwrap();
        let resumed = claim_task(&path, false).unwrap().unwrap();
        assert_eq!((resumed.id, resumed.agent_id), (original.id, Some(a)));
        assert_ne!(resumed.execution_attempt, first.execution_attempt);
        assert!(goal_retry_summary(&path, &resumed).unwrap().is_some());
    }

    fn watchdog_fixture(path: &Path) -> (Task, Uuid, WatchSample) {
        test_initialize(path).unwrap();
        create(path, input("Watch this command")).unwrap();
        let task = claim_task(path, false).unwrap().unwrap();
        let attempt = task.execution_attempt.unwrap();
        set_playback_intent(path, task.project_id, true).unwrap();
        let sample = WatchSample {
            runtime: Uuid::new_v4(), run: Uuid::new_v4(), sequence: 42,
            phase: crate::watchdog::WatchPhase::Stranded, tool_seen: false,
            actions: vec![crate::watchdog::WatchAction::Started, crate::watchdog::WatchAction::ModelFinished],
        };
        enroll_command(path,&task,sample.runtime,sample.run);
        (task, attempt, sample)
    }

    // Only the native dispatch identity is synthetic; policy, transactions,
    // durable receipts, readback and admission use the production store.
    fn enroll_command(path:&Path, task:&Task, runtime:Uuid, run:Uuid) {
        let attempt=task.execution_attempt.unwrap();
        let dispatch = serde_json::json!({"run":run, "runtime":{"identity":{
            "id":runtime, "project":task.project_id, "slot":task.agent_slot()}}});
        connect(path).unwrap().execute(
            "UPDATE connection_task_attempts SET worker_dispatch=?3 WHERE task_id=?1 AND attempt_id=?2 AND worker_dispatch='null'",
            params![task.id.to_string(), attempt.to_string(), dispatch.to_string()],
        ).unwrap();
    }

    fn request_stop_fixture(path: &Path, task: &Task, attempt: Uuid, sample: &WatchSample) {
        use crate::watchdog::GRACE_MS;
        for now in [0, GRACE_MS - 1, GRACE_MS, GRACE_MS, GRACE_MS + CONFIRM_MS - 1] {
            assert_eq!(sample_watchdog(path, task, attempt, sample, now).unwrap(), WatchDecision::Observe);
        }
        assert_eq!(sample_watchdog(path, task, attempt, sample, GRACE_MS + CONFIRM_MS).unwrap(), WatchDecision::Stop);
    }

    #[test]
    fn watchdog_holds_tools_waits_and_generations_before_distinct_confirmation() {
        use crate::watchdog::{GRACE_MS as G, WatchPhase};
        let dir = tempdir().unwrap();
        let path = dir.path().join("watch.sqlite");
        let (task, attempt, mut sample) = watchdog_fixture(&path);
        let sample_at = |s: &WatchSample, now| sample_watchdog(&path, &task, attempt, s, now).unwrap();
        // A healthy long-running model/tool need not advance its sequence.
        for phase in [WatchPhase::Model, WatchPhase::Tool, WatchPhase::Wait, WatchPhase::Paused] {
            sample.phase = phase;
            assert_eq!(sample_at(&sample, G * 20), WatchDecision::Observe);
            assert_eq!(sample_at(&sample, G * 21), WatchDecision::Observe);
        }
        assert!(worker_recoveries(&path, task.project_id, task.id).unwrap().is_empty());
        sample.phase = WatchPhase::Stranded;
        let t = G * 22;
        assert_eq!(sample_at(&sample, t), WatchDecision::Observe);
        assert_eq!(sample_at(&sample, t + G), WatchDecision::Observe);
        let op = Uuid::new_v4();
        crate::maintenance::set(&path, op, true).unwrap();
        crate::maintenance::set(&path, op, false).unwrap(); // No intervening watchdog tick.
        assert_eq!(sample_at(&sample, t + G + CONFIRM_MS), WatchDecision::Observe);
        assert_eq!(sample_at(&sample, t + 3*G), WatchDecision::Observe);
        interrupt_watch(&path, &task, attempt).unwrap(); // Disconnected, no fresh sample.
        assert_eq!(sample_at(&sample, t + 4*G), WatchDecision::Observe);
        assert_eq!(sample_at(&sample, t + 5*G), WatchDecision::Observe);
        set_playback_intent(&path, task.project_id, false).unwrap();
        set_playback_intent(&path, task.project_id, true).unwrap();
        assert_eq!(sample_at(&sample, t + 6*G), WatchDecision::Observe);
        sample.sequence += 1;
        assert_eq!(sample_at(&sample, t + 7*G), WatchDecision::Observe);
        assert_eq!(sample_at(&sample, t + 8*G), WatchDecision::Observe);
        assert_eq!(sample_at(&sample, t + 8*G + CONFIRM_MS), WatchDecision::Stop);
        assert_eq!(sample_at(&sample, t + 9*G), WatchDecision::Observe);
        assert_eq!(worker_recoveries(&path, task.project_id, task.id).unwrap().len(), 1);
    }

    #[test]
    fn watchdog_restart_without_stop_response_escalates_on_readback_not_another_send() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("lost-caller.sqlite");
        let (task, attempt, sample) = watchdog_fixture(&path);
        request_stop_fixture(&path, &task, attempt, &sample);
        initialize(&path).unwrap();
        let deadline = worker_recoveries(&path, task.project_id, task.id).unwrap()[0].deadline_ms;
        for now in [deadline - 1, deadline, deadline + CONFIRM_MS] {
            assert_eq!(sample_watchdog(&path, &task, attempt, &sample, now).unwrap(), WatchDecision::Observe);
            let history = worker_recoveries(&path, task.project_id, task.id).unwrap();
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].escalated_ms, (now >= deadline).then_some(deadline));
        }
        assert!(!watch_stop_permitted(&path, &task, attempt, &sample).unwrap());
        assert!(watch_stop_report(&path, &task, attempt).unwrap().is_none());
        assert_eq!(expected_workers(&path, task.project_id).unwrap()[0].attempt, attempt);
    }

    #[test]
    fn watchdog_lost_response_never_reissues_and_matching_late_ack_is_idempotent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("request.sqlite");
        let (task, attempt, sample) = watchdog_fixture(&path);
        request_stop_fixture(&path, &task, attempt, &sample);
        assert!(watch_stop_permitted(&path, &task, attempt, &sample).unwrap());
        let other = WatchSample { run: Uuid::new_v4(), ..sample.clone() };
        assert!(!watch_stop_readback(&path, &task, attempt, &other, true, 1_210_000).unwrap());
        assert!(!watch_stop_readback(&path, &task, Uuid::new_v4(), &sample, true, 1_210_000).unwrap());
        assert!(!watch_stop_readback(&path, &task, attempt, &sample, false, 1_210_000).unwrap());
        initialize(&path).unwrap();
        assert_eq!(requested_watch_stop(&path, &task, attempt).unwrap(), Some(sample.clone()));
        assert!(!watch_stop_permitted(&path, &task, attempt, &sample).unwrap());
        assert!(watch_stop_report(&path, &task, attempt).unwrap().is_none());
        assert_eq!(sample_watchdog(&path, &task, attempt, &sample, 9_000_000).unwrap(), WatchDecision::Observe);
        assert!(settle_worker_in(&path, task.project_id, task.id, attempt, false, "", None, &[], false,
            false, AttemptGoal::Required(None), WorkerSettlement::GoneWithUnknownEffects).unwrap().is_none());
        for _ in 0..2 {
            assert!(watch_stop_readback(&path, &task, attempt, &sample, true, 9_000_001).unwrap());
        }
        let history = worker_recoveries(&path, task.project_id, task.id).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].stop_state.as_deref(), Some("confirmed"));
        assert!(history[0].escalated_ms.is_some());
    }

    #[test]
    fn watchdog_settlement_rechecks_tools_pause_and_shares_one_replay_receipt() {
        for (ever_used_tool, pause) in [(false, false), (true, false), (false, true)] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("replay.sqlite");
            let (task, attempt, mut sample) = watchdog_fixture(&path);
            if ever_used_tool {
                let tool = WatchSample { phase: crate::watchdog::WatchPhase::Tool, sequence: 41,
                    actions: vec![crate::watchdog::WatchAction::ToolStarted], ..sample.clone() };
                assert_eq!(sample_watchdog(&path, &task, attempt, &tool, 0).unwrap(), WatchDecision::Observe);
            }
            // No free-text log history can be copied into the retry prompt.
            sample.actions = vec![crate::watchdog::WatchAction::ModelFinished; 100];
            request_stop_fixture(&path, &task, attempt, &sample);
            assert!(watch_stop_readback(&path, &task, attempt, &sample, true, 1_201_000).unwrap());
            let old_report = watch_stop_report(&path, &task, attempt).unwrap().unwrap();
            assert_eq!(old_report.replay_safe, !ever_used_tool);
            if pause { set_playback_intent(&path, task.project_id, false).unwrap(); }
            let (finished,playing) = settle_worker_in(&path, task.project_id, task.id, attempt, false, "", Some("Confirmed cooperative stop"),
                &[], true, false, AttemptGoal::Required(Some(&old_report)), WorkerSettlement::WatchdogStopped).unwrap().unwrap();
            let eligible = !ever_used_tool && !pause;
            assert_eq!(finished.execution_state, if eligible { ExecutionState::Idle } else { ExecutionState::Failed });
            assert_eq!(playing,!pause);
            assert_eq!(playback_intent(&path, task.project_id).unwrap(), !pause);
            let attempts = goal_attempts_in(&path, task.project_id, task.id).unwrap();
            assert_eq!(attempts.len(), 1);
            assert!(!attempts[0].execution_succeeded);
            assert_eq!(attempts[0].report.as_ref().unwrap().replay_safe, eligible);
            let incident = worker_recoveries(&path, task.project_id, task.id).unwrap().pop().unwrap();
            assert_eq!(incident.recent_actions.len(), 8);
            assert_eq!(incident.resolved_ms.is_some(), eligible);
            if eligible {
                let retry = claim_task(&path, false).unwrap().unwrap();
                assert_ne!(retry.execution_attempt, Some(attempt));
                let summary = goal_retry_summary(&path, &retry).unwrap().unwrap();
                assert_eq!(incident.elapsed_ms, 1_201_000);
                assert_eq!(serde_json::from_str::<GoalReport>(&summary).unwrap(), *attempts[0].report.as_ref().unwrap());
                assert!(worker_recoveries(&path, task.project_id, task.id).unwrap()[0].retry_spent);
                reported(&path, &retry, &goal(GoalOutcome::Partial, true), None).unwrap();
            }
            assert!(claim_task(&path, true).unwrap().is_none());
        }
    }

    #[test]
    fn watchdog_late_original_candidate_beats_stop_marker_and_requires_cleanup() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("late.sqlite");
        let (task, attempt, sample) = watchdog_fixture(&path);
        request_stop_fixture(&path, &task, attempt, &sample);
        assert!(watch_stop_readback(&path, &task, attempt, &sample, true, 1_205_000).unwrap());
        let mut stopped = crate::queue::ExecutionResult::operational_failure("cooperative stop");
        stopped.failure_kind = crate::queue::FailureKind::WatchdogStopped;
        let original = crate::queue::ExecutionResult::verified_fixture("late original receipt");
        assert!(record_worker_result(&path, task.project_id, task.id, attempt, &stopped).unwrap());
        assert!(record_worker_candidate(&path, &task, attempt, sample.runtime, &original, None).unwrap());
        assert!(watch_stop_report(&path, &task, attempt).unwrap().is_none());
        assert!(expected_workers(&path, task.project_id).unwrap().pop().unwrap().result.is_none());
        assert!(settle_worker_in(&path, task.project_id, task.id, attempt, false, "", None, &[], false,
            false, AttemptGoal::Required(None), WorkerSettlement::WatchdogStopped).unwrap().is_none());
        connect(&path).unwrap().execute("UPDATE connection_task_attempts SET worker_cleanup_verified=1 WHERE attempt_id=?1",
            [attempt.to_string()]).unwrap();
        assert_eq!(expected_workers(&path, task.project_id).unwrap().pop().unwrap().result, Some(original.clone()));
        assert!(record_worker_result(&path, task.project_id, task.id, attempt, &original).unwrap());
        assert!(!record_worker_result(&path, task.project_id, task.id, attempt, &stopped).unwrap());
        assert_eq!(settle_worker_in(&path, task.project_id, task.id, attempt, true, &original.output, None, &[], false,
            false, AttemptGoal::Required(original.goal_report.as_ref()), WorkerSettlement::Recovered).unwrap().unwrap().0.status, Status::Done);
    }

    #[test]
    fn watchdog_retained_cleanup_keeps_first_error_through_ticks_and_restart() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("custody.sqlite");
        let (task, attempt, sample) = watchdog_fixture(&path);
        record_worker_incident(&path, &task, attempt, WorkerIssue::ObservationUnknown, "Native read disconnected.", None, 0).unwrap();
        let first = "The exact pane close acknowledgement was lost.";
        record_worker_incident(&path, &task, attempt, WorkerIssue::CleanupIncomplete, first,
            Some((sample.runtime, "closing_pane")), 1).unwrap();
        for now in [300_001, 900_001, 1_200_001] {
            assert_eq!(sample_watchdog(&path, &task, attempt, &sample, now).unwrap(), WatchDecision::Observe);
            record_worker_incident(&path, &task, attempt, WorkerIssue::CleanupReadback, "No new custody proof.",
                Some((sample.runtime, "closing_pane")), now).unwrap();
        }
        initialize(&path).unwrap();
        let rows = worker_recoveries(&path, task.project_id, task.id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].first_failure, "Native read disconnected.");
        assert!(rows[0].detail.contains(first));
        assert_eq!(rows[0].escalated_ms, Some(900_001));
        assert!(rows[0].stop_state.is_none() && rows[0].resolved_ms.is_none());
        assert!(goal_attempts_in(&path, task.project_id, task.id).unwrap().is_empty());
    }

    fn goal(outcome: GoalOutcome, safe: bool) -> GoalReport {
        GoalReport { outcome, reason: "Checked the target".into(), evidence: "Two checks passed; one remained".into(), replay_safe: safe }
    }

    fn file_checkpoint(target:&str, state:u8)->EffectCheckpoint {
        EffectCheckpoint{class:EffectClass::CommittedAction,target:Some(target.into()),sha256:Some(format!("{state:064x}")),changed:true}
    }

    #[test]
    fn failed_diagnostic_only_appends_a_readback_and_preserves_the_blocked_graph() {
        let dir=tempdir().unwrap();
        let path=dir.path().join("reconciliation.sqlite");
        let (task,attempt,sample)=watchdog_fixture(&path);
        let p=task.project_id;
        set_project_goals(&path,p,UpdateProjectGoals{goals:"Verify the archive".into(),expected_revision:0}).unwrap();
        let stamp=workspace_goals::snapshot(&path,p).unwrap().stamp;
        workspace_goals::finish(&path,p,stamp,&crate::queue::WorkspaceGoalOutcome::Valid).unwrap();
        let mut blocked=input("Review after verified generation");
        blocked.prerequisite_ids=vec![task.id];
        let dependent=create_in(&path,p,blocked).unwrap();
        let checkpoint=EffectCheckpoint{class:EffectClass::UnknownDispatch,target:None,sha256:None,changed:false};
        assert!(goal_recovery::record_checkpoint(&path,&task,attempt,sample.runtime,sample.run,&checkpoint).unwrap());
        settle_worker_in(&path,p,task.id,attempt,false,"",Some("provider stopped"),&[],false,false,
            AttemptGoal::Required(None),WorkerSettlement::Returned).unwrap().unwrap();
        let diag=claim_task(&path,false).unwrap().unwrap();
        let run=Uuid::new_v4();
        enroll_command(&path,&diag,sample.runtime,run);
        assert!(goal_recovery::confirm_diagnostic(&path,&diag,diag.execution_attempt.unwrap(),attempt,sample.runtime,run,false).unwrap());
        reported(&path,&diag,&goal(GoalOutcome::NeedsInput,false),Some("unverified")).unwrap();
        assert!(claim_task(&path,false).unwrap().is_none());
        let history=goal_attempts_in(&path,p,task.id).unwrap();
        let wait=idle::observe(&path,p).unwrap().unwrap();
        assert_eq!(wait.stage,"needs_attention");
        connect(&path).unwrap().execute("UPDATE queue_idle_observations SET since_ms=0",[]).unwrap();
        let next=||supervision::candidate(&path,p,None,crate::execution_support::now_ms()).unwrap().unwrap().0;
        let first=next();
        assert!(supervision::finish(&path,&first,"held","unknown dispatch").unwrap());
        let review=next();
        assert!(supervision::begin_reassessment(&path,&review,crate::execution_support::now_ms()).unwrap());
        let reservation=supervision::reserve(&path,&review,"Reconcile the local manifest only").unwrap().unwrap();
        let mut inspection=input("Read existing manifest");
        inspection.model=Some("provider/model".into());
        let check=prepare_task_in(&path,p,inspection).unwrap();
        assert!(supervision::resolve_plan(&path,&review,reservation,std::slice::from_ref(&check),"Independent readback").unwrap());
        assert!(supervision::readback_task(&path,&check).unwrap());
        assert!(!supervision::readback_task(&path,&task).unwrap());
        assert_eq!(get_in(&path,p,dependent.id).unwrap().blocked_by,vec![task.id]);
        assert_eq!(goal_attempts_in(&path,p,task.id).unwrap(),history);
        assert_eq!(claim_task(&path,false).unwrap().unwrap().id,check.id);
    }

    #[test]
    fn missing_report_requires_a_fresh_scoped_diagnostic_not_a_claim_of_success() {
        for (class,readback,outcome,wanted) in [
            (EffectClass::CommittedAction,Some(true),GoalOutcome::Succeeded,"achieved"),
            (EffectClass::CommittedAction,Some(false),GoalOutcome::Succeeded,"waiting"),
            (EffectClass::CommittedAction,None,GoalOutcome::Succeeded,"waiting"),
            (EffectClass::UnknownDispatch,Some(true),GoalOutcome::Partial,"waiting"),
            (EffectClass::PreSend,Some(true),GoalOutcome::Succeeded,"waiting"),
            (EffectClass::ConfirmedFailure,Some(true),GoalOutcome::Partial,"waiting"),
            (EffectClass::CommittedAction,Some(true),GoalOutcome::Partial,"waiting"),
            (EffectClass::PreSend,Some(true),GoalOutcome::Partial,"repair_scheduled"),
        ] {
            let dir=tempdir().unwrap();
            let path=dir.path().join("checkpoint.sqlite");
            let (task,attempt,sample)=watchdog_fixture(&path);
            let cp=if class==EffectClass::CommittedAction {file_checkpoint("work/target",1)}
                else {EffectCheckpoint{class,target:None,sha256:None,changed:false}};
            assert!(!goal_recovery::record_checkpoint(&path,&task,attempt,sample.runtime,Uuid::new_v4(),&cp).unwrap());
            assert!(goal_recovery::record_checkpoint(&path,&task,attempt,sample.runtime,sample.run,&cp).unwrap());
            settle_worker_in(&path,task.project_id,task.id,attempt,false,"",Some("provider stopped"),&[],false,false,AttemptGoal::Required(None),WorkerSettlement::Returned).unwrap().unwrap();
            let first=goal_attempts_in(&path,task.project_id,task.id).unwrap().remove(0);
            assert_eq!((first.report,first.disposition.as_str(),first.checkpoint),(None,"diagnostic_scheduled",Some(class)));
            set_playback_intent(&path,task.project_id,false).unwrap();
            test_initialize(&path).unwrap();
            assert!(claim_task(&path,true).unwrap().is_none());
            set_playback_intent(&path,task.project_id,true).unwrap();
            let fresh=claim_task(&path,false).unwrap().unwrap();
            let id=fresh.execution_attempt.unwrap();
            assert_ne!(id,attempt);
            assert_eq!(goal_recovery::diagnostic_checkpoint(&path,&fresh).unwrap(),Some((attempt,cp)));
            let run=Uuid::new_v4();
            enroll_command(&path,&fresh,sample.runtime,run);
            assert!(!goal_recovery::confirm_diagnostic(&path,&fresh,id,attempt,sample.runtime,sample.run,true).unwrap());
            if let Some(matched)=readback {
                assert!(goal_recovery::confirm_diagnostic(&path,&fresh,id,attempt,sample.runtime,run,matched).unwrap());
                assert!(!goal_recovery::confirm_diagnostic(&path,&fresh,id,attempt,sample.runtime,run,!matched).unwrap());
            }
            assert!(reported(&path,&task,&goal(GoalOutcome::Succeeded,false),None).is_none());
            reported(&path,&fresh,&goal(outcome,true),None).unwrap();
            let history=goal_attempts_in(&path,task.project_id,task.id).unwrap();
            assert_eq!((history[1].parent_attempt_id,history[1].disposition.as_str(),history[1].diagnostic_readback),
                (Some(attempt),wanted,readback));
            assert!(playback_intent(&path,task.project_id).unwrap());
        }
    }

    #[test]
    fn missing_or_denied_effect_authority_holds_only_the_original_objective() {
        for denied in [false,true] {
            let dir=tempdir().unwrap();
            let path=dir.path().join("held.sqlite");
            let (task,attempt,sample)=watchdog_fixture(&path);
            let dependent=create(&path,CreateTask{prerequisite_ids:vec![task.id],..input("Needs actual success")}).unwrap();
            let other=create(&path,input("Independent")).unwrap();
            if denied {
                let cp=EffectCheckpoint{class:EffectClass::ConfirmedFailure,target:None,sha256:None,changed:false};
                assert!(goal_recovery::record_checkpoint(&path,&task,attempt,sample.runtime,sample.run,&cp).unwrap());
                reported(&path,&task,&goal(GoalOutcome::Partial,true),None).unwrap();
            } else {
                // A published worker with no reliable boundary cannot establish either
                // no-effect or a target to inspect. Lack of evidence does not revoke Play.
                settle_worker_in(&path,task.project_id,task.id,attempt,false,"",Some("terminal journal unavailable"),
                    &[],false,false,AttemptGoal::Required(None),WorkerSettlement::GoneWithUnknownEffects).unwrap().unwrap();
            }
            let original=goal_attempts_in(&path,task.project_id,task.id).unwrap().remove(0);
            assert_eq!(original.disposition,"waiting");
            assert_eq!(original.report.is_some(),denied);
            assert!(playback_intent(&path,task.project_id).unwrap());
            assert_eq!(get(&path,dependent.id).unwrap().blocked_by,[task.id]);
            assert_eq!(claim_task(&path,true).unwrap().unwrap().id,other.id);
        }
    }

    #[test]
    fn sustained_repair_requires_fresh_same_target_state_and_ends_with_read_only_reconciliation() {
        for (last_target,last_state,changed,wanted) in [("goal",4,true,"diagnostic_scheduled"),("goal",1,true,"escalated"),
            ("scratch",4,true,"escalated"),("goal",4,false,"escalated")] {
            let dir=tempdir().unwrap();
            let path=dir.path().join("continued.sqlite");
            let (task,attempt,sample)=watchdog_fixture(&path);
            assert!(goal_recovery::record_checkpoint(&path,&task,attempt,sample.runtime,sample.run,&file_checkpoint("goal",1)).unwrap());
            let partial=goal(GoalOutcome::Partial,true);
            reported(&path,&task,&partial,None).unwrap();
            let retry=claim_task(&path,false).unwrap().unwrap();
            reported(&path,&retry,&partial,None).unwrap();
            for (target,state,changed) in [("goal",2,true),("goal",3,true),(last_target,last_state,changed)] {
                let repair=claim_task(&path,false).unwrap().unwrap();
                let run=Uuid::new_v4();
                enroll_command(&path,&repair,sample.runtime,run);
                let cp=EffectCheckpoint{changed,..file_checkpoint(target,state)};
                assert!(goal_recovery::record_checkpoint(&path,&repair,repair.execution_attempt.unwrap(),sample.runtime,run,&cp).unwrap());
                reported(&path,&repair,&partial,None).unwrap();
            }
            let history=goal_attempts_in(&path,task.project_id,task.id).unwrap();
            assert_eq!(history.iter().map(|r|r.disposition.as_str()).collect::<Vec<_>>(),
                ["retry_scheduled","repair_scheduled","repair_scheduled","repair_scheduled",wanted]);
            assert!(history.windows(2).all(|r|r[1].parent_attempt_id==Some(r[0].attempt_id)));
            if wanted=="diagnostic_scheduled" {
                let inspect=claim_task(&path,false).unwrap().unwrap();
                let run=Uuid::new_v4();
                enroll_command(&path,&inspect,sample.runtime,run);
                assert!(goal_recovery::confirm_diagnostic(&path,&inspect,inspect.execution_attempt.unwrap(),history[4].attempt_id,sample.runtime,run,true).unwrap());
                reported(&path,&inspect,&partial,None).unwrap();
            }
            assert!(claim_task(&path,true).unwrap().is_none());
        }
    }

    #[test]
    fn goal_replay_survives_restart_once_and_late_claim_cannot_replace_first_report() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bounded.sqlite");
        test_initialize(&path).unwrap();
        let root = create(&path, input("Produce")).unwrap();
        let mut dependent = input("Consume");
        dependent.prerequisite_ids = vec![root.id];
        let dependent = create(&path, dependent).unwrap();
        let first = claim_task(&path, false).unwrap().unwrap();
        let partial = goal(GoalOutcome::Partial, true);
        let success = goal(GoalOutcome::Succeeded, false);
        let queued = reported(&path, &first, &partial, None).unwrap();
        assert_eq!((queued.status, queued.execution_state), (Status::Todo, ExecutionState::Idle));
        assert_eq!(queued.execution_output.as_deref(), Some("unaltered native output"));
        assert!(reported(&path, &first, &success, None).is_none());
        assert_eq!(get(&path, dependent.id).unwrap().blocked_by, [root.id]);
        initialize(&path).unwrap();
        interrupt_all_running(&path, "Restart").unwrap();
        assert!(matches!(claim_task(&path, false), Err(StoreError::ProjectConflict(_))));
        crate::project_binding::test_authorize(&path, root.project_id).unwrap();
        let retry = claim_task(&path, false).unwrap().unwrap();
        assert_ne!(retry.execution_attempt, first.execution_attempt);
        let summary = goal_retry_summary(&path, &retry).unwrap().unwrap();
        assert_eq!(serde_json::from_str::<GoalReport>(&summary).unwrap(), partial);
        assert!(goal_retry_summary(&path, &first).unwrap().is_none());
        assert!(goal_retry_summary(&path, &get(&path, root.id).unwrap()).unwrap().is_none());
        assert!(reported(&path, &first, &success, None).is_none());
        assert_eq!(reported(&path, &retry, &success, None).unwrap().status, Status::Done);
        let attempts = goal_attempts_in(&path, root.project_id, root.id).unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].report.as_ref(), Some(&partial));
        assert_eq!(attempts[0].disposition, "retry_scheduled");
        assert_eq!(attempts[1].report.as_ref(), Some(&success));
        assert_eq!(attempts[1].disposition, "achieved");
        assert!(attempts.iter().all(|a| a.execution_succeeded && a.execution_error.is_none()));
        assert!(matches!(goal_attempts_in(&path, Uuid::new_v4(), root.id), Err(StoreError::NotFound)));
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, dependent.id);
    }

    #[test]
    fn repeated_goal_failure_gets_one_changed_approach_then_waits_for_individual_start() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("escalated.sqlite");
        test_initialize(&path).unwrap();
        let root = create(&path, input("Goal")).unwrap();
        set_playback_intent(&path,root.project_id,true).unwrap();
        let mut consumer = input("Consumer");
        consumer.prerequisite_ids = vec![root.id];
        let consumer = create(&path, consumer).unwrap();
        let failed = goal(GoalOutcome::Failed, true);
        for _ in 0..2 {
            let admitted = claim_task(&path, false).unwrap().unwrap();
            assert_eq!(admitted.id, root.id);
            reported(&path, &admitted, &failed, None).unwrap();
        }
        let queued=goal_attempts_in(&path, root.project_id, root.id).unwrap();
        assert_eq!(queued[1].disposition,"repair_scheduled");
        assert!(get(&path, root.id).unwrap().execution_error.unwrap().contains("same evidence"));
        let repair=claim_task(&path,false).unwrap().unwrap();
        let plan=goal_retry_summary(&path,&repair).unwrap().unwrap();
        assert!(plan.contains("Read the target through an independent source"));
        for receipt in &queued {
            assert!(plan.contains(&receipt.attempt_id.to_string()));
        }
        reported(&path,&repair,&failed,None).unwrap();
        assert_eq!(goal_attempts_in(&path, root.project_id, root.id).unwrap()[2].disposition,"escalated");
        assert!(claim_task(&path, true).unwrap().is_none());
        let held = idle::observe(&path,root.project_id).unwrap().unwrap();
        assert_eq!((held.task_id,held.stage.as_str()),(root.id,"recovering"));
        assert_eq!(idle::observe(&path,root.project_id).unwrap().unwrap(),held);
        crate::presence::set(&path, crate::types::UserPresence { mode: crate::types::UserMode::Afk }).unwrap();
        assert!(claim_task(&path, true).unwrap().is_none());
        set_status(&path, root.id, Status::Done).unwrap();
        assert_eq!(get(&path, consumer.id).unwrap().blocked_by, [root.id]);
        assert_eq!(snapshot_in(&path,root.project_id).unwrap().tasks.iter().find(|t|t.id==consumer.id).unwrap().blocked_by,[root.id]);
        let wait = idle::observe(&path,root.project_id).unwrap().unwrap();
        assert_eq!((wait.task_id,wait.stage.as_str()),(consumer.id,"awaiting_success"));
        assert!(wait.next_readback.contains(&root.id.to_string()));
        assert!(matches!(delete(&path, root.id), Err(StoreError::Conflict(_))));
        assert!(matches!(cleanup_completed_in(&path, root.project_id, std::iter::empty(), None), Err(StoreError::Conflict(_))));
        let fresh = manual_start(&path, &root, None);
        assert!(goal_retry_summary(&path, &fresh).unwrap().is_none());
        reported(&path, &fresh, &goal(GoalOutcome::Succeeded, false), None).unwrap();
        assert_eq!(claim_task(&path, false).unwrap().unwrap().id, consumer.id);
    }

    #[test]
    fn changed_evidence_repair_waits_for_actual_prerequisite_across_rearm_and_restart() {
        let dir=tempdir().unwrap();
        let path=dir.path().join("prerequisite.sqlite");
        test_initialize(&path).unwrap();
        let source=create(&path,input("Prepare")).unwrap();
        let task=create(&path,CreateTask{prerequisite_ids:vec![source.id],..input("Original goal")}).unwrap();
        let success=goal(GoalOutcome::Succeeded,false);
        set_playback_intent(&path,task.project_id,true).unwrap();
        let initial=claim_task(&path,false).unwrap().unwrap();
        assert_eq!(initial.id,source.id);
        reported(&path,&initial,&success,None).unwrap();
        let first=claim_task(&path,false).unwrap().unwrap();
        let original=goal(GoalOutcome::Partial,true);
        reported(&path,&first,&original,None).unwrap();
        let second=claim_task(&path,false).unwrap().unwrap();
        let updated=GoalReport{evidence:"Independent read showed a different mismatch".into(),..original.clone()};
        set_playback_intent(&path,task.project_id,false).unwrap();
        let pending=reported(&path,&second,&updated,None).unwrap();
        assert!(pending.execution_error.unwrap().contains("Compare both recorded results"));
        assert!(claim_task(&path,true).unwrap().is_none());

        // Reopening the prerequisite and recording a clean but unsafe partial
        // makes its success objectively unavailable, not just a timed delay.
        reported(&path,&manual_start(&path,&source,None),&goal(GoalOutcome::Partial,false),None).unwrap();
        test_initialize(&path).unwrap();
        set_playback_intent(&path,task.project_id,true).unwrap();
        for _ in 0..2 {
            assert!(claim_task(&path,true).unwrap().is_none());
            assert_eq!(get(&path,task.id).unwrap().blocked_by,[source.id]);
            assert_eq!(goal_attempts_in(&path,task.project_id,task.id).unwrap().len(),2);
        }
        reported(&path,&manual_start(&path,&source,None),&success,None).unwrap();
        let repair=claim_task(&path,false).unwrap().unwrap();
        assert_eq!((repair.id,repair.agent_id),(task.id,task.agent_id));
        let plan=goal_retry_summary(&path,&repair).unwrap().unwrap();
        assert!(plan.contains(&original.evidence) && plan.contains(&updated.evidence));
        assert!(plan.contains("Compare both recorded results"));
        assert!(reported(&path,&second,&success,None).is_none());
        reported(&path,&repair,&success,None).unwrap();
        assert!(claim_task(&path,true).unwrap().is_none());
        let history=goal_attempts_in(&path,task.project_id,task.id).unwrap();
        assert_eq!(history.iter().map(|a|a.disposition.as_str()).collect::<Vec<_>>(),
            ["retry_scheduled","repair_scheduled","achieved"]);
    }

    fn claim_after_prerequisites(path: &Path) -> Task {
        test_initialize(path).unwrap();
        let first = create(path, input("First fact")).unwrap();
        let second = create(path, input("Second fact")).unwrap();
        let third = create(path, input("Third fact")).unwrap();
        let task = create(path, CreateTask {
            prerequisite_ids: vec![third.id, first.id, second.id], ..input("Use facts")
        }).unwrap();
        set_playback_intent(path, task.project_id, true).unwrap();
        for fact in [first, second, third] {
            let claim = claim_task(path, false).unwrap().unwrap();
            assert_eq!(claim.id, fact.id);
            reported(path, &claim, &goal(GoalOutcome::Succeeded, false), None).unwrap();
        }
        let claim = claim_task(path, false).unwrap().unwrap();
        assert_eq!(claim.id, task.id);
        claim
    }

    #[test]
    fn prerequisite_cleanup_preserves_running_and_pending_attempts_across_upgrade() {
        for bulk in [false, true] {
            for pending in [false, true] {
                let dir = tempdir().unwrap();
                let path = dir.path().join("upgrade.sqlite");
                let original = claim_after_prerequisites(&path);
                let project = original.project_id;
                let partial = goal(GoalOutcome::Partial, true);
                if pending {
                    reported(&path, &original, &partial, None).unwrap();
                }
                // The installed trigger on the old schema revoked every dependency edit.
                connect(&path).unwrap().execute_batch(
                    "DROP VIEW unmet_goal_prerequisites;
                     DROP TRIGGER task_goal_scope_edit;
                     ALTER TABLE connection_task_attempts DROP COLUMN goal_detached_prerequisites_json;
                     CREATE TRIGGER task_goal_scope_edit AFTER UPDATE OF prerequisite_ids_json ON tasks
                     WHEN OLD.prerequisite_ids_json IS NOT NEW.prerequisite_ids_json
                     BEGIN UPDATE connection_task_attempts SET goal_scope_current=0 WHERE task_id=NEW.id; END;",
                ).unwrap();
                test_initialize(&path).unwrap();
                let ids = &original.prerequisite_ids;
                if bulk {
                    let CompletedCleanup::Deleted(deleted) = cleanup_completed_in(
                        &path, project, std::iter::empty(), None,
                    ).unwrap() else { panic!("unexpected runtime release") };
                    assert_eq!(deleted, [ids[1], ids[2], ids[0]]);
                    assert!(get(&path, original.id).unwrap().prerequisite_ids.is_empty());
                } else {
                    delete(&path, ids[1]).unwrap();
                    assert_eq!(get(&path, original.id).unwrap().prerequisite_ids, [ids[0], ids[2]]);
                }
                let current = if pending {
                    test_initialize(&path).unwrap();
                    let retry = claim_task(&path, false).unwrap().unwrap();
                    assert_eq!(retry.id, original.id);
                    assert_ne!(retry.execution_attempt, original.execution_attempt);
                    let summary = goal_retry_summary(&path, &retry).unwrap().unwrap();
                    assert_eq!(serde_json::from_str::<GoalReport>(&summary).unwrap(), partial);
                    retry
                } else { original };
                let done = reported(&path, &current, &goal(GoalOutcome::Succeeded, false), None).unwrap();
                assert_eq!((done.status, done.execution_state), (Status::Done, ExecutionState::Succeeded));
                let history = goal_attempts_in(&path, project, done.id).unwrap();
                assert_eq!(history.len(), if pending { 2 } else { 1 });
                assert_eq!(history.last().unwrap().disposition, "achieved");
                assert!(claim_task(&path, true).unwrap().is_none());
            }
        }
    }

    #[test]
    fn prerequisite_cleanup_preserves_one_recorded_human_retry_before_and_after_application() {
        use crate::questions::{self, AskResult, QuestionAnswer};
        let dir = tempdir().unwrap();
        let path = dir.path().join("decision.sqlite");
        let task = claim_after_prerequisites(&path);
        let attempt = task.execution_attempt.unwrap();
        let operation = Uuid::new_v4();
        reported(&path, &task, &goal(GoalOutcome::Partial, false), None).unwrap();
        let db = connect(&path).unwrap();
        db.execute(
            "INSERT INTO recovery_owner_turns(operation,task_id,attempt_id,play_generation,state)
             SELECT ?1,task_id,attempt_id,play_generation,'active' FROM task_worker_incidents
             WHERE task_id=?2 AND attempt_id=?3",
            params![operation.to_string(), task.id.to_string(), attempt.to_string()],
        ).unwrap();
        let act = || goal_recovery::act(&db, task.project_id, task.id, attempt, operation).unwrap();
        assert!(matches!(act(), goal_recovery::Action::Waiting));
        let question = db.query_row("SELECT question_id FROM goal_recovery_permissions WHERE operation=?1",
            [operation.to_string()], |r| stored_uuid(row_text(r, 0)?)).unwrap();
        questions::reserve(&path, question, &QuestionAnswer::Submit {
            results: vec![AskResult {
                id: "decision".into(), selected_options: vec!["Authorize one retry".into()],
                custom_input: None, note: None, timed_out: None,
            }],
        }).unwrap();
        delete(&path, task.prerequisite_ids[0]).unwrap();
        assert!(matches!(act(), goal_recovery::Action::Applied));
        assert!(matches!(cleanup_completed_in(&path, task.project_id, std::iter::empty(), None),
            Ok(CompletedCleanup::Deleted(ids)) if ids.len() == 2));
        assert!(matches!(act(), goal_recovery::Action::NotGoal));
        let retry = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(retry.id, task.id);
        assert!(goal_retry_summary(&path, &retry).unwrap().is_some());
        reported(&path, &retry, &goal(GoalOutcome::Succeeded, false), None).unwrap();
        assert!(claim_task(&path, true).unwrap().is_none());
    }

    #[test]
    fn prerequisite_cleanup_never_excuses_an_authored_edit_or_restores_revoked_authority() {
        for running in [false, true] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("edited.sqlite");
            let task = claim_after_prerequisites(&path);
            let ids = &task.prerequisite_ids;
            if !running {
                reported(&path, &task, &goal(GoalOutcome::Partial, true), None).unwrap();
            }
            delete(&path, ids[1]).unwrap();
            // Removing a still-present, successful prerequisite is an authored
            // edit even though the resulting list looks just like housekeeping.
            for prerequisites in [vec![ids[0]], vec![ids[0], ids[2]]] {
                if running {
                    connect(&path).unwrap().execute("UPDATE tasks SET prerequisite_ids_json=?2 WHERE id=?1",
                        params![task.id.to_string(), serde_json::to_string(&prerequisites).unwrap()]).unwrap();
                } else {
                    let patch = serde_json::from_value(serde_json::json!({
                        "title":task.title, "prerequisite_ids":prerequisites
                    })).unwrap();
                    update(&path, task.id, patch).unwrap();
                }
            }
            delete(&path, ids[2]).unwrap();
            if running {
                reported(&path, &task, &goal(GoalOutcome::Succeeded, false), None).unwrap();
                assert_eq!(goal_attempts_in(&path, task.project_id, task.id).unwrap()[0].disposition, "waiting");
            }
            assert_eq!(get(&path, task.id).unwrap().execution_state, ExecutionState::Failed);
            assert!(claim_task(&path, true).unwrap().is_none());
        }
    }

    #[test]
    fn prerequisite_cleanup_cannot_launder_an_unmet_goal_through_done() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("unmet.sqlite");
        let task = claim_after_prerequisites(&path);
        reported(&path, &task, &goal(GoalOutcome::Partial, true), None).unwrap();
        let fact = get(&path, task.prerequisite_ids[0]).unwrap();
        reported(&path, &manual_start(&path, &fact, None), &goal(GoalOutcome::Partial, false), None).unwrap();
        assert!(matches!(delete(&path, fact.id), Err(StoreError::Conflict(_))));
        set_status(&path, fact.id, Status::Done).unwrap();
        for _ in 0..2 {
            let before = snapshot_in(&path, task.project_id).unwrap();
            assert!(matches!(delete(&path, fact.id), Err(StoreError::Conflict(_))));
            assert!(matches!(cleanup_completed_in(&path, task.project_id, std::iter::empty(), None),
                Err(StoreError::Conflict(_))));
            assert_eq!(snapshot_in(&path, task.project_id).unwrap(), before);
            assert!(claim_task(&path, true).unwrap().is_none());
            // Resetting the failed execution state cannot erase its unachieved report.
            set_status(&path, fact.id, Status::Todo).unwrap();
            set_status(&path, fact.id, Status::Done).unwrap();
        }
    }

    #[test]
    fn exhausted_repair_requires_success_from_every_captured_prerequisite_and_wakes_once() {
        check_conditional_repair(false);
    }

    #[test]
    fn prerequisite_cleanup_keeps_conditional_repair_evidence_but_rejects_manual_done() {
        check_conditional_repair(true);
    }

    fn check_conditional_repair(cleanup: bool) {
        let dir=tempdir().unwrap();
        let path=dir.path().join("conditional-wake.sqlite");
        test_initialize(&path).unwrap();
        let a=create(&path,input("First fact")).unwrap();
        let b=create(&path,input("Second fact")).unwrap();
        let task=create(&path,CreateTask{prerequisite_ids:vec![a.id,b.id],..input("Original goal")}).unwrap();
        let success=goal(GoalOutcome::Succeeded,false);
        let partial=goal(GoalOutcome::Partial,true);
        set_playback_intent(&path,task.project_id,true).unwrap();
        for pre in [&a,&b] {
            let claim=claim_task(&path,false).unwrap().unwrap();
            assert_eq!(claim.id,pre.id);
            reported(&path,&claim,&success,None).unwrap();
        }
        for _ in 0..2 {
            let claim=claim_task(&path,false).unwrap().unwrap();
            assert_eq!(claim.id,task.id);
            reported(&path,&claim,&partial,None).unwrap();
        }
        let repair=claim_task(&path,false).unwrap().unwrap();
        // Objective unchanged; existing inputs ceased being successful while
        // the repair was in flight. No newly authored edge or timer grants work.
        for pre in [&a,&b] {set_status(&path,pre.id,Status::Todo).unwrap();}
        reported(&path,&repair,&partial,None).unwrap();
        let history=goal_attempts_in(&path,task.project_id,task.id).unwrap();
        assert_eq!(history.len(),3);
        assert_eq!(history[2].disposition,"prerequisite_wait");
        assert_eq!(history[2].wait_prerequisite_ids,task.prerequisite_ids);
        assert!(goal_recovery::candidates(&path,task.project_id).unwrap().is_empty());
        set_playback_intent(&path,task.project_id,false).unwrap();
        test_initialize(&path).unwrap();
        for pre in [&a,&b] {set_status(&path,pre.id,Status::Done).unwrap();}
        set_playback_intent(&path,task.project_id,true).unwrap();
        assert!(claim_task(&path,true).unwrap().is_none(),"manual Done is not a verified input");
        if cleanup {
            assert!(matches!(delete(&path, a.id), Err(StoreError::Conflict(_))));
            assert!(matches!(cleanup_completed_in(&path, task.project_id, std::iter::empty(), None),
                Err(StoreError::Conflict(_))));
        }
        reported(&path,&manual_start(&path,&a,None),&success,None).unwrap();
        assert!(claim_task(&path,true).unwrap().is_none(),"one verified input is insufficient");
        if cleanup {
            delete(&path, a.id).unwrap();
            test_initialize(&path).unwrap();
            assert!(claim_task(&path, true).unwrap().is_none());
            let wait = idle::observe(&path, task.project_id).unwrap().unwrap();
            assert!(wait.next_readback.contains(&b.id.to_string()));
        }
        reported(&path,&manual_start(&path,&b,None),&success,None).unwrap();
        if cleanup {
            assert!(matches!(cleanup_completed_in(&path, task.project_id, std::iter::empty(), None),
                Ok(CompletedCleanup::Deleted(ids)) if ids == [b.id]));
            test_initialize(&path).unwrap();
            assert_eq!(goal_attempts_in(&path, task.project_id, task.id).unwrap(), history);
        }
        let last=claim_task(&path,false).unwrap().unwrap();
        let plan=goal_retry_summary(&path,&last).unwrap().unwrap();
        assert_eq!(last.id,task.id);
        for receipt in &history {assert!(plan.contains(&receipt.attempt_id.to_string()));}
        assert!(plan.contains(&a.id.to_string()) && plan.contains(&b.id.to_string()));
        if !cleanup { set_status(&path,a.id,Status::Todo).unwrap(); }
        reported(&path,&last,&partial,None).unwrap();
        assert_eq!(goal_attempts_in(&path,task.project_id,task.id).unwrap()[3].disposition,"escalated");
        if !cleanup { set_status(&path,a.id,Status::Done).unwrap(); }
        assert!(claim_task(&path,true).unwrap().is_none());
    }

    #[test]
    fn neither_restoring_edited_scope_nor_rearming_reauthorizes_its_attempt() {
        let dir=tempdir().unwrap();
        let path=dir.path().join("stale-scope.sqlite");
        test_initialize(&path).unwrap();
        let task=create(&path,input("Goal")).unwrap();
        set_playback_intent(&path,task.project_id,true).unwrap();
        let first=claim_task(&path,false).unwrap().unwrap();
        reported(&path,&first,&goal(GoalOutcome::Failed,true),None).unwrap();
        let second=claim_task(&path,false).unwrap().unwrap();
        let db=connect(&path).unwrap();
        for title in ["Substituted goal",task.title.as_str()] {
            db.execute("UPDATE tasks SET title=?2 WHERE id=?1",params![task.id.to_string(),title]).unwrap();
        }
        reported(&path,&second,&goal(GoalOutcome::Partial,true),None).unwrap();
        for playing in [false,true] {set_playback_intent(&path,task.project_id,playing).unwrap();}
        assert!(claim_task(&path,true).unwrap().is_none());
        assert!(goal_recovery::candidates(&path,task.project_id).unwrap().is_empty());
        assert_eq!(goal_attempts_in(&path,task.project_id,task.id).unwrap()[1].disposition,"waiting");
    }

    #[test]
    fn pre_repair_ledger_migration_preserves_settlements_but_not_unproven_authority() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("previous.sqlite");
        test_initialize(&path).unwrap();
        let done = create(&path, input("Previously completed")).unwrap();
        let held = create(&path, input("Previously scheduled")).unwrap();
        let partial = goal(GoalOutcome::Partial, true);
        let first = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(first.id, done.id);
        reported(&path, &first, &partial, None).unwrap();
        let retry = claim_task(&path, false).unwrap().unwrap();
        reported(&path, &retry, &goal(GoalOutcome::Succeeded, false), None).unwrap();
        let pending = claim_task(&path, false).unwrap().unwrap();
        assert_eq!(pending.id, held.id);
        reported(&path, &pending, &partial, None).unwrap();
        let succeeded = goal_attempts_in(&path, done.project_id, done.id).unwrap();
        let scheduled = goal_attempts_in(&path, held.project_id, held.id).unwrap();

        // Restore the prior constrained ledger and remove the new admission
        // fields. Exercise migration with actual spent and pending receipts.
        let db = connect(&path).unwrap();
        db.execute_batch("BEGIN IMMEDIATE;
            DROP VIEW unmet_goal_prerequisites;
            CREATE TEMP TABLE receipts AS SELECT sequence,task_id,attempt_id,report_json,execution_output,
                execution_succeeded,execution_error,disposition,replay_pending,imported,replay_attempt_id FROM task_goal_attempts;
            DROP TABLE task_goal_attempts;
            CREATE TABLE task_goal_attempts (
                sequence INTEGER PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                attempt_id TEXT NOT NULL, report_json TEXT NOT NULL, execution_output TEXT NOT NULL,
                execution_succeeded INTEGER NOT NULL CHECK(execution_succeeded IN (0,1)), execution_error TEXT,
                disposition TEXT NOT NULL CHECK(disposition IN ('achieved','retry_scheduled','waiting','escalated')),
                replay_pending INTEGER NOT NULL DEFAULT 0 CHECK(replay_pending IN (0,1)),
                imported INTEGER NOT NULL DEFAULT 0 CHECK(imported IN (0,1)), replay_attempt_id TEXT, UNIQUE(task_id,attempt_id)
            );
            INSERT INTO task_goal_attempts SELECT * FROM receipts;
            DROP TABLE receipts;
            DROP TRIGGER task_goal_scope_edit; DROP TRIGGER task_goal_context_attach; DROP TRIGGER task_goal_context_detach;
            DROP TRIGGER task_goal_context_revision; DROP TRIGGER task_goal_owner_model; DROP TRIGGER task_goal_revoke_scope; DROP TRIGGER task_goal_workspace;
            ALTER TABLE connection_task_attempts DROP COLUMN goal_scope_current;
            ALTER TABLE connection_task_attempts DROP COLUMN goal_play_armed; COMMIT;").unwrap();
        drop(db);

        test_initialize(&path).unwrap();
        assert_eq!(goal_attempts_in(&path, done.project_id, done.id).unwrap(), succeeded);
        assert_eq!(get(&path, done.id).unwrap().execution_state, ExecutionState::Succeeded);
        assert_eq!(goal_attempts_in(&path, held.project_id, held.id).unwrap(), scheduled);
        assert!(get(&path, held.id).unwrap().execution_error.unwrap().contains("Pre-upgrade"));
        let db = connect(&path).unwrap();
        let spent: String = db.query_row("SELECT replay_attempt_id FROM task_goal_attempts WHERE attempt_id=?1",
            [first.execution_attempt.unwrap().to_string()], |r| r.get(0)).unwrap();
        assert_eq!(spent, retry.execution_attempt.unwrap().to_string());
        set_playback_intent(&path, held.project_id, true).unwrap();
        assert!(claim_task(&path, true).unwrap().is_none());
    }

    #[test]
    fn unsafe_needs_input_invalid_and_uncorroborated_goal_success_wait() {
        for (report, error) in [
            (goal(GoalOutcome::NeedsInput, true), None),
            (goal(GoalOutcome::Partial, false), None),
            (GoalReport { reason: " ".into(), ..goal(GoalOutcome::Succeeded, false) }, None),
            (goal(GoalOutcome::Succeeded, true), Some("child verification failed")),
        ] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("wait.sqlite");
            test_initialize(&path).unwrap();
            let root = create(&path, input("Goal")).unwrap();
            let first = claim_task(&path, false).unwrap().unwrap();
            let held = reported(&path, &first, &report, error).unwrap();
            assert_eq!(held.execution_state, ExecutionState::Failed);
            let history = goal_attempts_in(&path, root.project_id, root.id).unwrap();
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].disposition, "waiting");
            assert_eq!(history[0].execution_succeeded, error.is_none());
            assert_eq!(history[0].execution_error.as_deref(), error);
            if report.validate().is_ok() {
                assert_eq!(history[0].report.as_ref(), Some(&report));
            } else {
                assert!(history[0].report.is_none());
            }
            if let Some(error) = error {
                assert!(held.execution_error.unwrap().contains(error));
            }
            assert!(claim_task(&path, true).unwrap().is_none());
        }
    }

    #[test]
    fn restart_after_spending_goal_retry_never_grants_a_third_attempt() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("spent.sqlite");
        test_initialize(&path).unwrap();
        let root = create(&path, input("Goal")).unwrap();
        let first = claim_task(&path, false).unwrap().unwrap();
        reported(&path, &first, &goal(GoalOutcome::Partial, true), None).unwrap();
        let retry = claim_task(&path, false).unwrap().unwrap();
        interrupt_all_running(&path, "Restart during retry").unwrap();
        interrupt_all_running(&path, "Another restart").unwrap();
        assert!(claim_task(&path, true).unwrap().is_none());
        let history = goal_attempts_in(&path, root.project_id, root.id).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].attempt_id, retry.execution_attempt.unwrap());
        assert!(history[1].report.is_none());
        assert_eq!(history[1].disposition, "waiting");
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
                "DROP TRIGGER task_goal_scope_edit;
                DROP TRIGGER supervision_task_evidence;
                ALTER TABLE tasks ADD COLUMN legacy_trigger_mode TEXT NOT NULL DEFAULT 'fifo'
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
        // A manual board move does not convert a known execution failure to
        // achievement. A fresh, successful admission is required.
        set_status(&path, root.id, Status::Done).unwrap();
        assert_eq!(get(&path, dependent.id).unwrap().blocked_by, vec![root.id]);
        assert!(claim_task(&path, true).unwrap().is_none());
        let retried = manual_start(&path, &root, None);
        reported(&path, &retried, &goal(GoalOutcome::Succeeded, false), None).unwrap();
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
                Some(&interruption("Do not replace evidence"))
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
        let db = connect(&path).unwrap();
        let endpoint = "/isolated/herdr.sock";
        let (durable, occupancy, runtime) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let file = "/private/test-owner.jsonl";
        let project = DEFAULT_PROJECT_ID.to_string();
        let slot = Task::slot_key(Some(owner.id), None, None);
        let root = crate::process::ProcessIdentity::read(std::process::id()).unwrap();
        let shell = crate::process::ProcessIdentity::read(std::os::unix::process::parent_id()).unwrap();
        let evidence = serde_json::json!({
            "phase":"running","workspace":"workspace","pane":"pane","tab":"tab","name":"Owner",
            "identity":{"endpoint":endpoint,"incarnation":"original","id":runtime,"project":project,"slot":slot,
                "workspace_durable_id":durable,"occupancy_id":occupancy,"boot":fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap().trim()},
            "session":"s","session_file":file,"root":root,"shell":shell
        });
        db.execute("UPDATE project_workspace_bindings SET endpoint=?2,incarnation='original',workspace_id='workspace',
            binding=json_set(binding,'$.status','ready','$.durable_id',?3) WHERE project_id=?1",
            params![project,endpoint,durable.to_string()]).unwrap();
        db.execute("INSERT INTO project_managed_runtimes VALUES(?1,?2,?3,?4,?5)",
            params![project,slot,runtime.to_string(),evidence.to_string(),serde_json::json!([root]).to_string()]).unwrap();
        let mut exact: crate::types::HerdrHierarchy = serde_json::from_value(serde_json::json!({
            "workspaces":[{"id":"workspace","name":"Workspace","endpoint":endpoint,"server_incarnation":"original"}],
            "tabs":[{"id":"tab","name":"Tab","workspace_id":"workspace"}],
            "panes":[{"id":"pane","name":"Pane","workspace_id":"workspace","tab_id":"tab"}],
            "agents":[{"id":"pane","pane_id":"pane","tab_id":"tab","workspace_id":"workspace","name":"Renamed","occupancy_id":occupancy}]
        })).unwrap();
        exact.workspaces[0].native_durable_id = Some(durable);
        exact.agents[0].native_session_file = Some(file.into());
        let check = |h: &mut crate::types::HerdrHierarchy, scope| {
            annotate_hierarchy(&path, scope, h).unwrap();
            h.agents[0].managed_agent_id
        };
        assert_eq!(check(&mut exact, None), None, "a running row alone is not a registration");
        db.execute("INSERT INTO project_managed_sessions VALUES(?1,?2,?3)", params![project,slot,evidence.to_string()]).unwrap();
        assert_eq!(check(&mut exact, None), Some(owner.id));
        assert!(native_agent_is_owned_db(&db, endpoint, "original", "workspace", "moved", "other-tab", Some(file)).unwrap(),
            "even a taskless registered journal cannot be modified as an unrelated native root");
        assert!(!serde_json::to_string(&exact).unwrap().contains(file));
        assert_eq!(check(&mut exact, Some(Uuid::new_v4())), None);
        let changes: &[fn(&mut crate::types::HerdrHierarchy)] = &[
            |h| h.workspaces[0].server_incarnation.push('x'),
            |h| h.workspaces[0].native_durable_id = Some(Uuid::new_v4()),
            |h| h.agents[0].occupancy_id = None,
            |h| h.agents[0].occupancy_id = Some(Uuid::new_v4()),
            |h| h.agents[0].native_session_file = Some("/replacement.jsonl".into()),
            |h| h.agents.push(h.agents[0].clone()),
        ];
        for change in changes {
            let mut stale = exact.clone();
            change(&mut stale);
            assert_eq!(check(&mut stale, None), None);
        }
        for change in [
            "UPDATE project_managed_runtimes SET evidence=json_set(evidence,'$.session','replacement')",
            "UPDATE project_managed_runtimes SET processes='[]'",
            "UPDATE project_managed_sessions SET evidence=json_remove(evidence,'$.identity.occupancy_id')",
            "UPDATE project_managed_runtimes SET evidence=json_set(evidence,'$.root.start','0')",
            "UPDATE project_workspace_bindings SET binding=json_set(binding,'$.status','disconnected')",
            "INSERT INTO project_managed_runtimes SELECT project_id,'collision','other',evidence,processes FROM project_managed_runtimes",
        ] {
            db.execute_batch(change).unwrap();
            assert_eq!(check(&mut exact, None), None, "{change}");
            db.execute("DELETE FROM project_managed_runtimes WHERE runtime_id='other'", []).unwrap();
            db.execute("UPDATE project_managed_runtimes SET evidence=?1,processes=?2",
                params![evidence.to_string(),serde_json::json!([root]).to_string()]).unwrap();
            db.execute("UPDATE project_managed_sessions SET evidence=?1", [evidence.to_string()]).unwrap();
            db.execute("UPDATE project_workspace_bindings SET binding=json_set(binding,'$.status','ready')", []).unwrap();
        }
        let mut unrelated = exact;
        unrelated.agents[0].name = owner.name;
        unrelated.agents[0].pane_id = "other-pane".into();
        annotate_hierarchy(&path, None, &mut unrelated).unwrap();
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
        annotate_hierarchy(&path, None, &mut moved).unwrap();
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
                Some(&interruption("Must not replace evidence")),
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
            Some(&interruption("Captured interruption")),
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
    fn admission_clock_freezes_on_exit_and_never_replays_an_unobserved_interval() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("clock.sqlite3");
        test_initialize(&path).unwrap();
        let task = create(&path, input("Timed")).unwrap();
        let sample = || snapshot_in_at(&path, task.project_id, Some(crate::execution_support::now_ms()))
            .unwrap().tasks.into_iter().find(|t| t.id == task.id).unwrap().elapsed_ms;
        assert_eq!(sample(), None);
        let first = manual_start(&path, &task, None);
        assert!(sample().is_some());
        connect(&path).unwrap().execute(
            "UPDATE tasks SET attempt_started_ms=attempt_started_ms-42000 WHERE id=?1",
            [task.id.to_string()],
        ).unwrap();
        assert!(sample().unwrap() >= 42_000);
        let exit = retry_execution(&path, task.id, first.execution_attempt.unwrap(), "Stopped").unwrap();
        assert!(exit.elapsed_ms.unwrap() >= 42_000);
        assert_eq!(sample(), exit.elapsed_ms);
        test_initialize(&path).unwrap();
        assert_eq!(get(&path, task.id).unwrap().elapsed_ms, exit.elapsed_ms);
        let next = manual_start(&path, &task, None);
        assert_eq!(next.elapsed_ms, None);
        assert!(sample().is_some());
        initialize(&path).unwrap();
        let interrupted = get(&path, task.id).unwrap();
        assert_eq!(interrupted.elapsed_ms, None);
        assert_eq!(sample(), None);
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
            iteration_elapsed_ms: Some(12_000),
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
            iteration_elapsed_ms: Some(1_000),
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
            iteration_elapsed_ms: Some(2_000),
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
            iteration_elapsed_ms: Some(2_000),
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
                None,
                ReorderTasks {
                    expected_version: second.ordering_version - 1,
                    task_ids: second.tasks.iter().map(|task| task.id).collect(),
                    lane_move: None,
                }
            ),
            Err(StoreError::OrderingConflict)
        ));
        let reordered = reorder_in(
            &path,
            DEFAULT_PROJECT_ID,
            None,
            ReorderTasks {
                expected_version: second.ordering_version,
                task_ids: vec![done.id, native, steer, later.id, pending.id],
                lane_move: None,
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
        let admitted = manual_start(&path, &managed, Some(managed.id));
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
        // The explicit per-task start moved the managed task to the front.
        // Both native observations retain their full state and relative order.
        let after = list(&path).unwrap();
        assert_eq!(after.iter().map(|row| row.id).collect::<Vec<_>>(),
            [managed.id, native[0].id, native[1].id, next.id]);
        assert_eq!(after[1..3], native);
        initialize(&path).unwrap();
        assert_eq!(list(&path).unwrap(), after);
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
            None,
            ReorderTasks {
                expected_version: before.ordering_version,
                task_ids: vec![native[0].id, native[1].id, b.id, a.id],
                lane_move: None,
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
                    None,
                    ReorderTasks {
                        expected_version: reordered.ordering_version,
                        task_ids,
                        lane_move: None,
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
        mark_native_observations_offline(&path, None, &[], "Native source disconnected", &[]).unwrap();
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
            None,
            ReorderTasks {
                expected_version: snapshot.ordering_version,
                task_ids: vec![second.id, first.id],
                lane_move: None,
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
                None,
                ReorderTasks {
                    expected_version: snapshot.ordering_version,
                    task_ids: vec![copied.id, saved.id],
                    lane_move: None,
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
        assert!(deleted.task.elapsed_ms.is_some(), "the receipt freezes the observed admission");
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
            Some(&interruption("Captured before interruption")),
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
            ExecutionState::Failed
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
        let admitted = manual_start(&path, &selected, Some(selected.id));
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
        let admitted = manual_start(&path, &previous, Some(earlier.id));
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
    fn lane_move_changes_only_assignment_and_its_managed_slot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("lane-move.sqlite");
        test_initialize(&path).unwrap();
        let p = DEFAULT_PROJECT_ID;
        let agent = roster_agent(&path, p, "Destination");
        let first = assigned_task(&path, "First", agent.id);
        set_status(&path, first.id, Status::Done).unwrap();
        let second = assigned_task(&path, "Second", agent.id);
        let source = create(&path, serde_json::from_value(serde_json::json!({
            "title":"Drag this plan","model":"provider/source","prerequisite_ids":[first.id],
            "trigger_mode":"connection_only","task_config":{"type":"todo_list","phases":[{
                "id":Uuid::new_v4(),"title":"Phase","items":[{
                    "id":Uuid::new_v4(),"content":"Child","execution":{
                        "model":"specialist/unchanged","instructions":"Review","agent":"reviewer"
                    }
                }]
            }]}
        })).unwrap()).unwrap();
        let observed = test_native_observation(&path, p, "session", "prompt", true);
        upsert_native_observations(&path, p, &[observed]).unwrap();
        let before = snapshot_in(&path, p).unwrap();
        let native = before.tasks[1].id;
        let request = ReorderTasks {
            expected_version: before.ordering_version,
            task_ids: vec![source.id, native, first.id, second.id],
            lane_move: Some(TaskLaneMove {
                task_id: source.id, expected_agent_id: None, agent_id: agent.id, model: agent.model.clone(),
            }),
        };
        // This content edit races the drag but does not change its ordering fence.
        let mut expected = update(&path, source.id, serde_json::from_value(serde_json::json!({
            "title":"Concurrent edit","description":"New body",
            "images":[{"type":"image","data":"AQID","mimeType":"image/png"}]
        })).unwrap()).unwrap();
        expected.model = Some(agent.model.clone());
        expected.agent_id = Some(agent.id);
        expected.assigned_agent = Some(agent.clone());
        let current = snapshot_in(&path, p).unwrap();
        assert_eq!(current.ordering_version, before.ordering_version);
        for mutate in 0..9 {
            let mut rejected = request.clone();
            let mv = rejected.lane_move.as_mut().unwrap();
            match mutate {
                0 => rejected.expected_version -= 1,
                1 => mv.expected_agent_id = Some(agent.id),
                2 => mv.agent_id = Uuid::new_v4(),
                3 => mv.model = "provider/stale".into(),
                4 => mv.task_id = native,
                5 => rejected.task_ids.swap(2, 3), // swap unrelated managed tasks
                6 => rejected.task_ids.swap(0, 1), // move native observation
                7 => rejected.task_ids[2] = rejected.task_ids[0],
                _ => { mv.task_id = first.id; mv.expected_agent_id = Some(agent.id); }
            }
            assert!(reorder_in(&path, p, Some(1), rejected).is_err(), "case {mutate}");
            assert_eq!(snapshot_in(&path, p).unwrap(), current);
        }
        for revision in [None, Some(2)] {
            assert!(matches!(reorder_in(&path, p, revision, request.clone()), Err(StoreError::ProjectConflict(_))));
        }
        let db = connect(&path).unwrap();
        db.execute_batch("CREATE TRIGGER refuse_slot BEFORE UPDATE OF ordering_position ON tasks
            BEGIN SELECT RAISE(ABORT,'slot write failed'); END;").unwrap();
        assert!(matches!(reorder_in(&path, p, Some(1), request.clone()), Err(StoreError::Sql(_))));
        assert_eq!(snapshot_in(&path, p).unwrap(), current);
        db.execute_batch("DROP TRIGGER refuse_slot").unwrap();
        let result = reorder_in(&path, p, Some(1), request.clone()).unwrap();
        assert_eq!(result.ordering_version, current.ordering_version + 1);
        assert_eq!(result.tasks, vec![expected, current.tasks[1].clone(), current.tasks[0].clone(), current.tasks[2].clone()]);
        assert_eq!(db.query_row("SELECT model FROM tasks WHERE id=?1", [source.id.to_string()],
            |row| row.get::<_, String>(0)).unwrap(), agent.model);
        assert_eq!(snapshot_in(&path, p).unwrap(), result);
        assert!(matches!(reorder_in(&path, p, Some(1), request), Err(StoreError::OrderingConflict)));
    }

    #[test]
    fn lane_move_retires_only_confirmed_task_authority_and_fences_empty_lane_moves() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("lane-session.sqlite");
        test_initialize(&path).unwrap();
        let p = DEFAULT_PROJECT_ID;
        let owner = roster_agent(&path, p, "Original");
        let dest = roster_agent(&path, p, "Empty");
        let source = assigned_task(&path, "Move", owner.id);
        let project = crate::project_binding::require_ready(&path, p).unwrap();
        let b = &project.workspace_binding;
        let db = connect(&path).unwrap();
        let runtime = Uuid::new_v4();
        let slot = source.agent_slot();
        crate::project_binding::record_session(&path, &project, &source).unwrap();
        let before = snapshot_in(&path, p).unwrap();
        let request = ReorderTasks {
            expected_version: before.ordering_version, task_ids: vec![source.id],
            lane_move: Some(TaskLaneMove {
                task_id: source.id, expected_agent_id: Some(owner.id), agent_id: dest.id, model: dest.model.clone(),
            }),
        };
        // Missing proof: rollback rather than clearing uncertain ownership.
        assert!(matches!(reorder_in(&path, p, Some(b.revision), request.clone()), Err(StoreError::Conflict(_))));
        assert!(crate::project_binding::session_source(&path, p, Some(source.id), None).unwrap().is_some());
        let evidence = serde_json::json!({
            "identity":{"id":runtime,"project":p,"slot":slot,"endpoint":b.endpoint,
                "incarnation":b.server_incarnation,"workspace_durable_id":b.durable_id},
            "workspace":b.workspace_id,"phase":"running","model":owner.model,"name":owner.name,"pane":"p1","tab":"t1"
        }).to_string();
        db.execute("INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes)
            VALUES(?1,?2,?3,?4,'[]')", params![p.to_string(),slot,runtime.to_string(),evidence]).unwrap();
        let result = reorder_in(&path, p, Some(b.revision), request).unwrap();
        assert_eq!(result.tasks[0].id, source.id);
        assert_eq!(result.tasks[0].assigned_agent.as_ref(), Some(&dest));
        assert_eq!(result.ordering_version, before.ordering_version + 1);
        assert!(crate::project_binding::session_source(&path, p, Some(source.id), None).unwrap().is_none());
        assert_eq!(db.query_row("SELECT evidence FROM project_managed_runtimes WHERE slot_key=?1",
            [&slot], |r| r.get::<_, String>(0)).unwrap(), evidence);
        assert_eq!(db.query_row("SELECT evidence FROM project_managed_prompt_sources WHERE task_id=?1 AND runtime_id=?2",
            params![source.id.to_string(),runtime.to_string()], |r| r.get::<_, String>(0)).unwrap(), evidence);
    }

    #[test]
    fn lane_move_never_releases_a_last_use_runtime_or_overrides_admission_guards() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("lane-ownership.sqlite");
        test_initialize(&path).unwrap();
        let p = DEFAULT_PROJECT_ID;
        let dest = roster_agent(&path, p, "Destination");
        let mut input = input("Shared model task");
        input.model = Some("provider/shared".into());
        let source = create(&path, input.clone()).unwrap();
        let project = crate::project_binding::require_ready(&path, p).unwrap();
        let b = &project.workspace_binding;
        let db = connect(&path).unwrap();
        let runtime = Uuid::new_v4();
        let old = source.agent_slot();
        let evidence = serde_json::json!({
            "identity":{"id":runtime,"project":p,"slot":old,"endpoint":b.endpoint,
                "incarnation":b.server_incarnation,"workspace_durable_id":b.durable_id},
            "workspace":b.workspace_id,"phase":"running","model":source.model,"name":"Shared","pane":"p1","tab":"t1"
        });
        db.execute("INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes)
            VALUES(?1,?2,?3,?4,'[]')", params![p.to_string(),old,runtime.to_string(),evidence.to_string()]).unwrap();
        let request = |snapshot: &TaskList| ReorderTasks {
            expected_version: snapshot.ordering_version, task_ids: snapshot.tasks.iter().map(|t| t.id).collect(),
            lane_move: Some(TaskLaneMove {
                task_id: source.id, expected_agent_id: None, agent_id: dest.id, model: dest.model.clone(),
            }),
        };
        let before = snapshot_in(&path, p).unwrap();
        assert!(matches!(reorder_in(&path, p, Some(b.revision), request(&before)),
            Err(StoreError::Conflict(msg)) if msg.contains("last-use")));
        assert_eq!(snapshot_in(&path, p).unwrap(), before);
        let peer = create(&path, input).unwrap();
        let before = snapshot_in(&path, p).unwrap();
        for (status, state) in [("doing", "idle"), ("todo", "running")] {
            db.execute("UPDATE tasks SET status=?2,execution_state=?3 WHERE id=?1",
                params![source.id.to_string(),status,state]).unwrap();
            assert!(matches!(reorder_in(&path, p, Some(b.revision), request(&before)), Err(StoreError::RunningConflict)));
        }
        db.execute("UPDATE tasks SET status='todo',execution_state='idle' WHERE id=?1", [source.id.to_string()]).unwrap();
        db.execute("INSERT INTO question_bindings VALUES('session','instance',?1,?2,1)",
            params![p.to_string(),source.id.to_string()]).unwrap();
        assert!(matches!(reorder_in(&path, p, Some(b.revision), request(&before)), Err(StoreError::Conflict(_))));
        db.execute("DELETE FROM question_bindings WHERE task_id=?1", [source.id.to_string()]).unwrap();
        let maintenance = Uuid::new_v4();
        crate::maintenance::set(&path, maintenance, true).unwrap();
        assert!(matches!(reorder_in(&path, p, Some(b.revision), request(&before)), Err(StoreError::Conflict(_))));
        crate::maintenance::set(&path, maintenance, false).unwrap();
        let result = reorder_in(&path, p, Some(b.revision), request(&before)).unwrap();
        assert_eq!(result.tasks[0].agent_id, Some(dest.id));
        assert_eq!(result.tasks[1].id, peer.id);
        assert_eq!(result.tasks[1].agent_binding, before.tasks[1].agent_binding);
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
            None,
            ReorderTasks {
                expected_version: before.ordering_version,
                task_ids: vec![third.id, first.id, second.id],
                lane_move: None,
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
            None,
            ReorderTasks {
                expected_version: current.ordering_version,
                task_ids: vec![first.id, second.id, third.id],
                lane_move: None,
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
                    None,
                    ReorderTasks {
                        expected_version: before.ordering_version,
                        task_ids,
                        lane_move: None,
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
            lane_move: None,
        };
        let created = create(&path, input("Added")).unwrap();
        let after_create = snapshot_in(&path, DEFAULT_PROJECT_ID).unwrap();
        assert!(matches!(
            reorder_in(&path, DEFAULT_PROJECT_ID, None, stale.clone()),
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
            reorder_in(&path, DEFAULT_PROJECT_ID, None, stale),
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
                None,
                ReorderTasks {
                    expected_version: after_delete.ordering_version,
                    task_ids: after_duplicate.tasks.iter().map(|task| task.id).collect(),
                    lane_move: None,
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
                    None,
                    ReorderTasks {
                        expected_version,
                        task_ids,
                        lane_move: None,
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
            None,
            ReorderTasks {
                expected_version: before.ordering_version,
                task_ids: vec![second, first],
                lane_move: None,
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
        let fresh = manual_start(&path, &task, Some(task.id));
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
            iteration_elapsed_ms: Some(2_000),
        };
        assert!(save_loop_progress(&path, task.project_id, task.id, attempt, progress).unwrap());
        let before = snapshot_in(&path, task.project_id).unwrap();
        let late = LoopProgress {
            iteration: 9,
            elapsed_ms: 90_000,
            iteration_elapsed_ms: Some(4_000),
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
                Some("Current failure"), &[], false, true, None,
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
        let current = manual_start(&path, &previous, Some(previous.id));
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
                        Some(&interruption("Stale interruption"))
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
            Some(&interruption("Current interruption")),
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
             INSERT INTO connections VALUES ('legacy-node','{\"kind\":\"node\"}',1,1,0);
             INSERT INTO connection_revisions VALUES ('legacy-node',1,'{}');
             INSERT INTO connection_decisions VALUES ('node-decision','legacy-node','resolved',NULL,NULL,'{}');
             INSERT INTO connection_decision_events VALUES (2,'node-decision','{}','legacy evidence');
             INSERT INTO connection_task_history VALUES (1,'22222222-2222-2222-2222-222222222222','33333333-3333-3333-3333-333333333333','{}');
             INSERT INTO workflow_definitions VALUES ('44444444-4444-4444-4444-444444444444',1,'{}');
             INSERT INTO workflow_runs VALUES ('55555555-5555-5555-5555-555555555555','44444444-4444-4444-4444-444444444444',1,'paused',NULL,'{}');",
        ).unwrap();
        drop(connection);
        test_initialize(&path).unwrap();
        initialize(&path).unwrap(); // Reopening cannot duplicate or reactivate retired rows.
        let connection = Connection::open(&path).unwrap();
        for (table, expected) in [
            ("connections", 1),
            ("connection_revisions", 1),
            ("connection_decisions", 1),
            ("connection_decision_events", 1),
            ("connection_task_history", 1),
            ("retired_workflow_definitions", 1),
            ("retired_workflow_runs", 1),
            ("retired_connections", 1),
            ("retired_connection_revisions", 1),
            ("retired_connection_decisions", 1),
            ("retired_connection_decision_events", 1),
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, expected, "{table}");
        }
        let owner: String = connection.query_row(
            "SELECT project_id FROM connections WHERE id='11111111-1111-1111-1111-111111111111'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(owner, DEFAULT_PROJECT_ID.to_string());
        let evidence: String = connection.query_row(
            "SELECT evidence FROM retired_connection_decision_events WHERE decision_id='node-decision'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(evidence, "legacy evidence");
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
