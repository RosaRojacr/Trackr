use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand, ValueEnum};
use herdr_trackr::task_images::import_task_image_paths;
use herdr_trackr::types::{MAX_TASK_IMAGES, TaskImage, validate_task_images};
use serde_json::{Value, json};
use std::path::PathBuf;
use trackr_agent_tools::{ApiClient, TaskTriggerArgument, parse_id, print_json, read_json};
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "trackr-task",
    about = "Create, edit, duplicate, reorder and delete tasks, change status and inspect goal history"
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List managed tasks and read-only native observations in their saved order.
    ///
    /// New prompts appear after completed and historical observations but before unfinished managed work.
    /// Older prompts keep their order. Steering messages follow their observed or verified managed
    /// parent and any earlier steering for that parent. They never enter the managed queue.
    /// Task JSON is emitted unchanged, including required nullable native_source.
    /// For live-agent Context, native_source.occupancy_id must be non-null and match
    /// the selected hierarchy occupancy as well as the scoped workspace, tab and pane.
    /// Kanban and Graph display 1-based numbers within each resolved agent's FIFO order,
    /// across statuses, including native observations and connection-only tasks. Numbers
    /// repeat across agents; IDs and this complete persisted order remain authoritative.
    /// Never submit a filtered list to reorder tasks. Graph also reads the hierarchy separately
    /// so it can show live workspace agents and idle roster lanes even when they have no tasks.
    /// A native prompt/steering inside a named owner's exact live runtime shares that
    /// owner's display name/color/lane; native_source retains the runtime label and
    /// remains read-only with agent_id/assigned_agent null. Labels alone never merge owners.
    ///
    /// For non-loop tasks, Task.elapsed_ms shows wall time for the latest run, including waits.
    /// It stops when the run ends. For native observations, it measures the time from the prompt
    /// to the latest observed assistant entry. This field is read-only. Missing data gives null, not zero.
    /// Agentic Loops use loop_progress.iteration, elapsed_ms (total), and
    /// iteration_elapsed_ms (since this iteration's admission; null in legacy
    /// evidence). Both use the loop deadline clock, excluding quota waits.
    /// Timers stop when execution ends or the backend restarts. Duplicates and new attempts reset them.
    ///
    /// The read-only execution_activity field describes the current managed attempt.
    /// running means a model or tool call is in progress, even after Pause.
    /// paused means the attempt is on hold between calls. waiting means it's active
    /// but there's no call in progress and no hold. A null or missing field means
    /// live activity is unknown, not Idle or Armed. A saved Doing/Running status
    /// doesn't prove the task is running. This field grants no editing rights.
    /// Trackr doesn't save it or restore it on import.
    /// Every non-null source emits steering:boolean and parent_prompt_id:string|null.
    /// Legacy snapshots missing these fields load as false/null (classification not captured).
    /// Only a saved message attributed to the user and marked steering:true counts as steering.
    /// Its parent is the nearest preceding non-steering native prompt entry ID on the
    /// same branch, including managed prompts, not a Trackr Task UUID; null if absent.
    /// Ordinary prompts have parent_prompt_id:null. Each steering has its own read-only Task,
    /// exact description/images and prompt-group evidence, not a new kind or executable work.
    /// Observations never execute or own agents; default_model considers only managed tasks.
    /// Active observations go straight to Doing, outside the queue. If a native run ends in a confirmed
    /// error, abort or length limit, it moves to Done with execution_state failed, not succeeded.
    /// Native titles use
    /// OMP Prompt - Nov 4, 14:32 or OMP Steering - Nov 4, 14:32 (ASCII hyphen), from persisted
    /// native message creation time in the backend local timezone at projection:
    /// English short month, unpadded day, 24-hour HH:MM. Missing/invalid timestamps use
    /// the matching OMP Prompt/OMP Steering - time unavailable, never current time.
    /// Save/import preserves formatted titles/classification; live observations refresh
    /// legacy labels. Managed titles and exact native descriptions/images are unchanged.
    List,
    /// Delete all Done tasks across owners in one explicit project, without changing playback.
    /// Returns deleted_ids in board order and detaches their satisfied prerequisite links from surviving tasks. Read the board before retrying an uncertain response.
    CleanUp {
        #[arg(long, value_parser = parse_id)]
        project_id: String,
    },
    /// Get one task by filtering the task list; emit its complete unchanged JSON,
    /// including read-only native_source steering and native parent prompt entry ID.
    Get {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Read goal reports and recovery handoffs for each attempt, oldest first.
    ///
    /// report:null means there's no structured outcome. It doesn't authorize a retry.
    /// In the same pinned project, check parent_attempt_id, checkpoint and diagnostic_readback.
    /// diagnostic_scheduled allows another read-only check, not a second change.
    /// retry_scheduled and repair_scheduled don't mean the work has started.
    /// For prerequisite_wait, check each task in wait_prerequisite_ids.
    /// For waiting or escalated, check the incident's next_readback and any linked decision.
    /// Reading the report or pressing Play doesn't grant new permissions.
    GoalAttempts {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Create a task from a JSON object, optionally appending image files.
    /// Workspace and cwd are inherited from the project; omit workspace fields.
    /// To assign a named agent, pass its managed roster UUID in JSON agent_id or --agent-id.
    /// Don't use a native pane ID. Omit agent_id or use null for Shared model agent mode.
    /// For a named agent, omit model or use null to inherit its model. A different model is an error.
    /// Named agents keep separate conversations even with the same model. You can't assign human-only
    /// or Ask User tasks. Tasks that need an OMP agent create or reuse one immediately, before Play.
    /// In Shared model agent mode, omitted/null model inherits list.default_model from the
    /// latest managed agent-backed workspace task, mapping only
    /// openai-codex gpt-5.6-luna -> gpt-6-luna,
    /// gpt-5.6-sol/gpt-6-sol -> gpt-6.1-sol, and
    /// gpt-5.6-terra/gpt-6-terra -> gpt-6.1-terra; other selectors stay exact.
    /// Specify a model for the first shared-model task. If a later default is unavailable, creation fails.
    /// The returned agent_binding identifies the owned agent; human-only tasks create none.
    /// Default uses task_kind "standard": task_config null runs an ordinary agent task.
    /// Optional task_config {"type":"todo_list","phases":[...]} adds a native checklist.
    /// The config tag identifies the checklist format, not a separate task kind.
    /// Public task_kind "todo_list" is rejected. Authored phases/items use stable UUIDs.
    /// Items run one at a time in phase and item order. Omit execution or set it to null for the root
    /// agent. An explicit assignment runs a child with the specified specialist and model.
    /// Every item must finish for the task to succeed. phases:[] initializes an empty native checklist.
    /// Alternatively use {"type":"subagents","agents":[{"name":"Review","agent":"reviewer","task":"Inspect the diff"}]}.
    /// Standard tasks accept 1..16 distinct child names, exact OMP roles and nonblank assignments.
    /// Creation does not dispatch children; inspect read-only subagents on list/get for native outcomes.
    /// Set ordinary task dependencies with prerequisite_ids or repeat --prerequisite UUID.
    /// Each prerequisite must reach Done without failing and, if a goal was reported, achieve it.
    /// Native observations can't be prerequisites or depend on other tasks.
    /// trigger_mode defaults to fifo; entry and exit can independently require Connections.
    /// With connection-only entry, a Connection must select the task. Choosing Doing can't bypass this.
    Create {
        /// JSON file, or - to read from stdin.
        json_source: String,
        /// Append an image file (.png, .jpg, .jpeg, .gif, .webp); repeat for multiple images.
        #[arg(long = "image", value_name = "PATH")]
        images: Vec<PathBuf>,
        /// Named managed roster UUID; must agree with any JSON agent_id.
        #[arg(long, value_name = "UUID", value_parser = parse_id)]
        agent_id: Option<String>,
        /// Append an ordinary prerequisite UUID to JSON prerequisite_ids; repeat up to 64 unique IDs.
        #[arg(long = "prerequisite", value_name = "UUID")]
        prerequisites: Vec<Uuid>,
        /// Admission mode; must agree with JSON trigger_mode. Omitted defaults to fifo.
        #[arg(long, value_enum)]
        trigger_mode: Option<TaskTriggerArgument>,
    },
    /// Update a task from a JSON object, optionally replacing or clearing images.
    /// Title is required; omitted or null description clears it.
    /// You can't change the workspace through a task update.
    /// Native Herdr observations are read-only. Updating one returns HTTP 409.
    /// Omit task_config to keep the plan. Set it to null to clear a Standard task's plan.
    /// Replace a Subagents plan as a whole; subagents is read-only execution evidence.
    /// Omit model to keep the saved selector. Trackr uses explicit models as given, without upgrades.
    /// Omit images to keep attachments or use [] to clear them. null is invalid.
    /// To check the original description and images together before saving, send expected_content_sha256.
    /// Stale content returns 409. Omit agent_id to keep the assignment. JSON null or --shared-model-agent
    /// switches to Shared model agent mode. --agent-id selects a named agent. A model mismatch is an error.
    /// To match a cross-agent Graph drop, retain title/description and set the
    /// destination's exact model together with --agent-id; leave images omitted.
    /// You can't switch agents during an active conversation.
    /// Omit prerequisite_ids to keep dependencies or use [] to clear them. null is invalid.
    /// Omit trigger_mode to keep the current mode. You can't set it to null or change it during a run.
    Update {
        #[arg(value_parser = parse_id)]
        id: String,
        /// JSON file, or - to read from stdin.
        json_source: String,
        /// Append files to JSON images; the resulting array replaces stored images.
        #[arg(long = "image", value_name = "PATH")]
        images: Vec<PathBuf>,
        /// Clear stored images; conflicts with --image and nonempty JSON images.
        #[arg(long, conflicts_with = "images")]
        clear_images: bool,
        /// Named managed roster UUID; must agree with any JSON agent_id.
        #[arg(long, value_name = "UUID", value_parser = parse_id)]
        agent_id: Option<String>,
        /// Explicitly clear named assignment; conflicts with non-null JSON agent_id.
        #[arg(long, conflicts_with = "agent_id")]
        shared_model_agent: bool,
        /// Append UUIDs to JSON prerequisite_ids; the resulting array replaces stored prerequisites.
        #[arg(long = "prerequisite", value_name = "UUID")]
        prerequisites: Vec<Uuid>,
        /// Clear prerequisites; conflicts with --prerequisite and nonempty JSON prerequisite_ids.
        #[arg(long, conflicts_with = "prerequisites")]
        clear_prerequisites: bool,
        /// Admission mode; must agree with JSON trigger_mode. Omitted preserves stored mode.
        #[arg(long, value_enum)]
        trigger_mode: Option<TaskTriggerArgument>,
    },
    /// Copy a task's configuration into a new To-do task without changing the original.
    /// Trackr sets up or reuses the assigned named or shared-model agent immediately, then waits for Play.
    /// The copy keeps the original model selector, even for legacy models. New-task defaults don't apply.
    /// It keeps trigger_mode but doesn't inherit permission to run from a Connection.
    /// Duplicating a native observation, including an offline or archived prompt, creates an independent
    /// managed Standard task with the original prompt text and model. It doesn't copy native_source,
    /// the checklist or session state, or give you control of the original native agent.
    Duplicate {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Submit expected_version and every project task ID exactly once, preserving native observation slots.
    /// Omit lane_move for an order-only change. To move one task between agent lanes atomically,
    /// include lane_move: {task_id, expected_agent_id (UUID or null), agent_id, model}.
    Reorder {
        /// JSON file, or - to read from stdin.
        json_source: String,
    },
    /// Change status; Doing starts the task, preempts current work, and enables playback.
    ///
    /// If prerequisites aren't met, the request returns HTTP 409 before interrupting work, cleanup or reordering.
    /// You can't mark a held goal Done manually. After a wait or escalation, only choosing Doing
    /// can start a new cycle, and all entry and ownership checks still apply.
    /// Connection-only tasks can't start through manual Doing. Goal recovery can't select them.
    ///
    /// Trackr waits for cancellation and cleanup before starting the task. The interrupted task
    /// goes next as Todo/Idle. Other tasks keep their order. In Active mode, Ask User and
    /// Prompt User to Complete Task pause. In AFK mode, Trackr deletes eligible tasks after
    /// safe cleanup and returns a deleted receipt instead of a Task. Choosing Doing for a task
    /// that's already active has no effect. If the result is unclear, refresh the task list and
    /// queue state. Never retry automatically. Native Herdr observations return HTTP 409
    /// before any work is cancelled.
    /// Explicit Todo/Doing requeue may replace a deleted shared worker; project Play cannot.
    /// Tasks assigned to deleted named owners still require explicit reassignment.
    Status {
        #[arg(value_parser = parse_id)]
        id: String,
        status: StatusArgument,
    },
    /// Delete a task and release its agent reference. Named agents stay on the roster.
    ///
    /// Sends a bodyless DELETE; HTTP success is 204 (CLI prints null).
    /// Deleting a satisfied Done prerequisite removes its links, not the tasks that depend on it.
    /// If other tasks depend on an unfinished or failed task or one with an unachieved goal,
    /// deleting it returns HTTP 409.
    ///
    /// Trackr cancels pending routing decisions that use this task as a source or destination.
    /// It keeps the history without answering or following a route. Cancellation pauses ordinary
    /// playback until you press Play. Deletion waits for routing cleanup. If cleanup is incomplete
    /// or unconfirmed, ownership stays in place and deletion fails.
    ///
    /// If an active task shares its agent with other tasks, finish or stop the run before deleting it.
    /// Trackr won't cancel it for you. If it's the last task using the agent, Trackr cancels it safely.
    /// Shared model agents close only after the last task reference is gone. Named agents stay
    /// until removed from the roster. If cancellation closes a named root, Trackr restores it to idle
    /// without a prompt or Play. If it can't restore the root, deletion reports an error.
    /// Task-local context runtimes still close with their task. Deleting pending/completed
    /// tasks preserves other shared references and unrelated active work.
    /// Native observations are removed only from Trackr, including Running/Doing tasks.
    /// Their exact source prompt stays suppressed across synchronization and restart.
    /// This never stops a native agent, changes Herdr history or pauses managed playback.
    Delete {
        #[arg(value_parser = parse_id)]
        id: String,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StatusArgument {
    Todo,
    Doing,
    Done,
}

impl StatusArgument {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::Doing => "doing",
            Self::Done => "done",
        }
    }
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let arguments = Arguments::parse();
    let response = execute(arguments.command)?;
    print_json(&response)
}

fn execute(command: Command) -> Result<Value> {
    let client = if matches!(command, Command::CleanUp { .. }) {
        ApiClient::global_from_env()?
    } else {
        ApiClient::from_env()?
    };
    match command {
        Command::CleanUp { project_id } => client
            .delete(&format!("/api/tasks/completed?project_id={project_id}"))
            .map_err(Into::into),
        Command::List => client.get("/api/tasks").map_err(Into::into),
        Command::GoalAttempts { id } => client.get(&format!("/api/tasks/{id}/goal-attempts")).map_err(Into::into),
        Command::Get { id } => {
            let list = client.get("/api/tasks")?;
            find_task(list, &id)
        }
        Command::Create {
            json_source,
            images,
            agent_id,
            prerequisites,
            trigger_mode,
        } => {
            let body = assignment_body(
                task_body(read_json(&json_source)?, &images, false)?,
                agent_id.as_deref(),
                false,
            )?;
            let body = prerequisite_body(body, &prerequisites, false)?;
            let body = trigger_body(body, trigger_mode)?;
            client.post("/api/tasks", &body).map_err(Into::into)
        }
        Command::Update {
            id,
            json_source,
            images,
            clear_images,
            agent_id,
            shared_model_agent,
            prerequisites,
            clear_prerequisites,
            trigger_mode,
        } => {
            let body = assignment_body(
                task_body(read_json(&json_source)?, &images, clear_images)?,
                agent_id.as_deref(),
                shared_model_agent,
            )?;
            let body = prerequisite_body(body, &prerequisites, clear_prerequisites)?;
            let body = trigger_body(body, trigger_mode)?;
            client
                .patch(&format!("/api/tasks/{id}"), &body)
                .map_err(Into::into)
        }
        Command::Duplicate { id } => client
            .post(&format!("/api/tasks/{id}/duplicate"), &json!({}))
            .map_err(Into::into),
        Command::Reorder { json_source } => {
            let body = read_json(&json_source)?;
            client.put("/api/tasks/order", &body).map_err(Into::into)
        }
        Command::Status { id, status } => client
            .patch(
                &format!("/api/tasks/{id}/status"),
                &json!({ "status": status.as_str() }),
            )
            .map_err(Into::into),
        Command::Delete { id } => client
            .delete(&format!("/api/tasks/{id}"))
            .map_err(Into::into),
    }
}

fn assignment_body(mut body: Value, agent_id: Option<&str>, shared: bool) -> Result<Value> {
    let assignment = match agent_id {
        Some(id) => Some(Value::String(id.to_owned())),
        None if shared => Some(Value::Null),
        None => None,
    };
    if let Some(assignment) = assignment {
        let object = body
            .as_object_mut()
            .context("Task JSON must be an object")?;
        ensure!(
            object
                .get("agent_id")
                .is_none_or(|saved| saved == &assignment),
            "Agent option conflicts with JSON agent_id"
        );
        object.insert("agent_id".into(), assignment);
    }
    Ok(body)
}

fn trigger_body(mut body: Value, mode: Option<TaskTriggerArgument>) -> Result<Value> {
    let object = body
        .as_object_mut()
        .context("Task JSON must be an object")?;
    if let Some(value) = object.get("trigger_mode") {
        serde_json::from_value::<herdr_trackr::types::TaskTriggerMode>(value.clone())
            .context("Invalid JSON trigger_mode: expected fifo, fifo_entry_connection_only_exit, connection_only_entry_fifo_exit or connection_only; never null")?;
    }
    if let Some(mode) = mode {
        let value = serde_json::to_value(herdr_trackr::types::TaskTriggerMode::from(mode))?;
        ensure!(
            object
                .get("trigger_mode")
                .is_none_or(|saved| saved == &value),
            "--trigger-mode conflicts with JSON trigger_mode"
        );
        object.insert("trigger_mode".into(), value);
    }
    Ok(body)
}

fn prerequisite_body(mut body: Value, additions: &[Uuid], clear: bool) -> Result<Value> {
    let object = body
        .as_object_mut()
        .context("Task JSON must be an object")?;
    if additions.is_empty() && !clear && !object.contains_key("prerequisite_ids") {
        return Ok(body);
    }
    let mut ids: Vec<Uuid> = match object.remove("prerequisite_ids") {
        Some(value) => serde_json::from_value(value).context("Invalid JSON prerequisite_ids")?,
        None => Vec::new(),
    };
    ensure!(
        !clear || (additions.is_empty() && ids.is_empty()),
        "--clear-prerequisites conflicts with prerequisite additions"
    );
    ids.extend_from_slice(additions);
    herdr_trackr::types::validate_prerequisite_ids(&ids)?;
    object.insert("prerequisite_ids".into(), serde_json::to_value(ids)?);
    Ok(body)
}

fn task_body(mut body: Value, paths: &[PathBuf], clear: bool) -> Result<Value> {
    if paths.is_empty() && !clear {
        return Ok(body);
    }
    let object = body
        .as_object_mut()
        .context("Task JSON must be an object")?;
    let mut images: Vec<TaskImage> = match object.remove("images") {
        Some(value) => serde_json::from_value(value).context("Invalid JSON images")?,
        None => Vec::new(),
    };
    ensure!(
        !clear || (paths.is_empty() && images.is_empty()),
        "--clear-images conflicts with image additions"
    );
    ensure!(
        images.len().saturating_add(paths.len()) <= MAX_TASK_IMAGES,
        "At most {MAX_TASK_IMAGES} images are allowed"
    );
    validate_task_images(&images)?;
    if !paths.is_empty() {
        let paths = paths
            .iter()
            .map(|path| {
                let extension = path
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                ensure!(
                    matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"),
                    "Unsupported image extension for {}: expected .png, .jpg, .jpeg, .gif or .webp",
                    path.display()
                );
                // Legacy --image arguments read the CLI host's filesystem.
                let absolute = std::fs::canonicalize(path)
                    .with_context(|| format!("Cannot open image {}", path.display()))?;
                absolute
                    .to_str()
                    .map(str::to_owned)
                    .with_context(|| format!("Image path {} must be valid UTF-8", path.display()))
            })
            .collect::<Result<Vec<_>>>()?;
        images.extend(import_task_image_paths(&paths)?);
        validate_task_images(&images)?;
    }
    object.insert("images".to_owned(), serde_json::to_value(images)?);
    Ok(body)
}

fn find_task(mut list: Value, id: &str) -> Result<Value> {
    let tasks = list
        .get_mut("tasks")
        .and_then(Value::as_array_mut)
        .context("Backend returned an invalid task list")?;
    tasks
        .iter_mut()
        .find(|task| {
            task.get("id")
                .and_then(Value::as_str)
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(id))
        })
        .map(Value::take)
        .with_context(|| format!("Task {id} was not found"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "123e4567-e89b-12d3-a456-426614174000";

    #[test]
    fn accepts_only_uuid_shaped_task_ids() {
        assert_eq!(parse_id(ID).as_deref(), Ok(ID));
        assert!(parse_id("../../api/tasks").is_err());
        assert!(parse_id("123e4567e89b12d3a456426614174000").is_err());
        assert!(parse_id("123e4567-e89b-12d3-a456-42661417400z").is_err());
    }

    #[test]
    fn goal_attempts_reads_one_exact_task_id() {
        let parsed = Arguments::try_parse_from(["trackr-task", "goal-attempts", ID]).unwrap();
        assert!(matches!(parsed.command, Command::GoalAttempts { id } if id == ID));
        assert!(Arguments::try_parse_from(["trackr-task", "goal-attempts", "../tasks"]).is_err());
        assert!(Arguments::try_parse_from(["trackr-task", "goal-attempts", ID, "retry"]).is_err());
    }

    #[test]
    fn get_returns_the_matching_task_unchanged() {
        let expected = json!({"id": ID, "title": "Keep every field", "extra": [1, 2]});
        let list = json!({"tasks": [{"id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"}, expected]});
        assert_eq!(find_task(list, &ID.to_ascii_uppercase()).unwrap(), expected);
    }

    #[test]
    fn get_rejects_missing_tasks_and_malformed_lists() {
        assert!(find_task(json!({"tasks": []}), ID).is_err());
        assert!(find_task(json!([]), ID).is_err());
    }

    #[test]
    fn image_clear_is_explicit_and_never_masks_json_attachments() {
        let patch = json!({"description":"Preserve attachments"});
        assert_eq!(task_body(patch.clone(), &[], false).unwrap(), patch);
        assert_eq!(task_body(patch, &[], true).unwrap()["images"], json!([]));
        assert!(task_body(json!({"images":null}), &[], true).is_err());
        assert!(
            task_body(
                json!({"images":[{"type":"image","data":"AQ==","mimeType":"image/png"}]}),
                &[],
                true
            )
            .is_err()
        );
        assert!(
            Arguments::try_parse_from([
                "trackr-task",
                "update",
                ID,
                "-",
                "--clear-images",
                "--image",
                "a.png",
            ])
            .is_err()
        );
    }

    #[test]
    fn prerequisites_preserve_omission_and_clear_only_explicitly() {
        let patch = json!({"title":"Keep dependencies"});
        assert_eq!(prerequisite_body(patch.clone(), &[], false).unwrap(), patch);
        assert_eq!(
            prerequisite_body(patch, &[], true).unwrap()["prerequisite_ids"],
            json!([])
        );
        assert!(prerequisite_body(json!({"prerequisite_ids":null}), &[], false).is_err());
        assert!(prerequisite_body(json!({"prerequisite_ids":null}), &[], true).is_err());
        assert!(prerequisite_body(json!({"prerequisite_ids":[ID]}), &[], true).is_err());
        let id = Uuid::parse_str(ID).unwrap();
        assert!(prerequisite_body(json!({"prerequisite_ids":[ID]}), &[id], false).is_err());
        let ids: Vec<_> = (0..65).map(|_| Uuid::new_v4()).collect();
        assert!(prerequisite_body(json!({}), &ids, false).is_err());
    }

    #[test]
    fn prerequisite_flags_append_atomically_and_reject_conflicting_clear() {
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let args = Arguments::try_parse_from([
            "trackr-task",
            "update",
            ID,
            "-",
            "--prerequisite",
            &first.to_string(),
            "--prerequisite",
            &second.to_string(),
        ])
        .unwrap();
        let Command::Update {
            prerequisites,
            clear_prerequisites,
            ..
        } = args.command
        else {
            panic!("expected update");
        };
        let body = prerequisite_body(
            json!({"title":"Dependent"}),
            &prerequisites,
            clear_prerequisites,
        )
        .unwrap();
        assert_eq!(body["prerequisite_ids"], json!([first, second]));
        assert!(
            Arguments::try_parse_from([
                "trackr-task",
                "update",
                ID,
                "-",
                "--clear-prerequisites",
                "--prerequisite",
                ID,
            ])
            .is_err()
        );
    }

    #[test]
    fn trigger_flags_cannot_conceal_invalid_or_conflicting_json() {
        let flag = Some(TaskTriggerArgument::ConnectionOnly);
        assert!(trigger_body(json!({"trigger_mode":null}), flag).is_err());
        assert!(trigger_body(json!({"trigger_mode":"fifo"}), flag).is_err());
        assert!(trigger_body(json!({"trigger_mode":"connection-only"}), None).is_err());
        assert!(
            Arguments::try_parse_from([
                "trackr-task",
                "create",
                "-",
                "--trigger-mode",
                "connection-only",
            ])
            .is_err()
        );
    }
}
