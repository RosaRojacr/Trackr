//! One isolated, tool-free OMP model request. No task slot, live agent/session,
//! recovery permission, or playback change is acquired by an assessment.
mod supervisor;

use super::*;
use crate::{model_catalog, queue::WorkspaceGoalOutcome as Outcome, types::ProjectGoals};
use std::os::fd::AsRawFd;

const GUARD: &str = include_str!("../../assets/omp_workspace_goals.ts");
const MODEL_DEADLINE: Duration = Duration::from_secs(90);
const GRAPH_BUDGET: usize = 48 * 1024;

#[derive(Default, Serialize)]
struct Graph {
    tasks: Vec<Node>,
    connections: Vec<Edge>,
    partial: bool,
}
#[derive(Serialize)]
struct Node {
    id: Uuid,
    title: String,
    description: String,
    kind: String,
    authored_detail: String,
    prerequisites: Vec<Uuid>,
}
#[derive(Serialize)]
struct Edge {
    source: Uuid,
    target: Uuid,
    description: String,
    label: String,
    condition: String,
}

fn clipped(mut field: String, limit: usize, partial: &mut bool) -> String {
    if let Some((end, _)) = field.char_indices().nth(limit) {
        field.truncate(end);
        *partial = true;
    }
    field
}

fn fits<T: Serialize>(remaining: &mut usize, item: &T) -> Result<bool> {
    let size = crate::types::serialized_json_size(item).map_err(|e| e.to_string())? + 1;
    if size > *remaining {
        return Ok(false);
    }
    *remaining -= size;
    Ok(true)
}

// Project-scoped authored evidence only: never scan prompts/journals, task images,
// command bodies, user replies, execution outputs, context spaces or prior goals.
fn read_graph(path: &Path, project: Uuid, goals: &ProjectGoals) -> Result<Graph> {
    let mut db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let tx = db.transaction().map_err(|e| e.to_string())?;
    read_graph_db(&tx, project, goals, false)
}

fn read_graph_db(tx: &Connection, project: Uuid, goals: &ProjectGoals, supervising: bool) -> Result<Graph> {
    let project = project.to_string();
    let current: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?1 AND goals_revision=?2 AND goals=?3)",
            params![project, goals.revision, goals.goals],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !current {
        return Err("Workspace goals changed before assessment.".into());
    }
    let mut graph = Graph::default();
    // Goal inference may sample the newest authored tasks. Play needs the
    // blocked head and attempted work first, and an identity for every card
    // even if the free-text budget is exhausted.
    let mut remaining = if supervising { supervisor::REVIEW_BYTES } else { GRAPH_BUDGET };
    let (max_tasks, title, description, detail) = if supervising {
        (128, 1024, 16_384, 16_384)
    } else {
        (64, 256, 1024, 768)
    };
    let priority = if supervising {
        "CASE
          WHEN execution_state='failed' OR EXISTS(SELECT 1 FROM queue_idle_observations o
            WHERE o.project_id=t.project_id AND o.task_id=t.id) THEN 0
          WHEN status='doing' OR (status!='done' AND (trigger_mode!='fifo' OR prerequisite_ids_json!='[]'
            OR EXISTS(SELECT 1 FROM managed_agents m WHERE m.project_id=t.project_id AND m.id=t.agent_id AND (m.paused OR m.deleted)))) THEN 1
          WHEN status='done' OR EXISTS(SELECT 1 FROM connection_task_attempts a WHERE a.task_id=t.id)
            OR EXISTS(SELECT 1 FROM task_goal_attempts g WHERE g.task_id=t.id) THEN 2
          ELSE 3 END,"
    } else { "" };
    let mut tasks = tx.prepare(&format!("SELECT id,substr(title,1,?2),substr(coalesce(description,''),1,?3),task_kind,
        substr(coalesce(CASE json_extract(task_config_json,'$.type')
          WHEN 'agentic_loop' THEN json_extract(task_config_json,'$.end_condition')
          WHEN 'todo_list' THEN (SELECT group_concat(json_extract(p.value,'$.title') || ': ' || json_extract(i.value,'$.content'),char(10))
            FROM json_each(task_config_json,'$.phases') p JOIN json_each(p.value,'$.items') i)
          WHEN 'subagents' THEN (SELECT group_concat(json_extract(a.value,'$.task'),char(10)) FROM json_each(task_config_json,'$.agents') a)
          END,''),1,?4),prerequisite_ids_json
        FROM tasks t WHERE project_id=?1 AND native_source_json IS NULL
          AND NOT EXISTS(SELECT 1 FROM workspace_supervision_retired z WHERE z.task_id=t.id)
        ORDER BY {priority} t.rowid DESC LIMIT ?5")).map_err(|e| e.to_string())?;
    let mut rows = tasks.query(params![project, title+1, description+1, detail+1, max_tasks+1])
        .map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let text = |i: usize| row.get::<_, String>(i).map_err(|e| e.to_string());
        if graph.tasks.len() == max_tasks {
            graph.partial = true;
            break;
        }
        let mut node = Node {
            id: text(0)?
                .parse()
                .map_err(|_| "Invalid workspace task identity.")?,
            title: clipped(text(1)?, title, &mut graph.partial),
            description: clipped(text(2)?, description, &mut graph.partial),
            kind: text(3)?,
            authored_detail: clipped(text(4)?, detail, &mut graph.partial),
            prerequisites: serde_json::from_str(&text(5)?)
                .map_err(|_| "Invalid workspace prerequisites.")?,
        };
        if !fits(&mut remaining, &node)? {
            graph.partial = true;
            if !supervising { break; }
            node.description = String::new();
            node.authored_detail = String::new();
            node.title = clipped(node.title, 256, &mut graph.partial);
        }
        graph.tasks.push(node);
    }
    let mut edges = tx.prepare("SELECT json_extract(r.snapshot,'$.configuration.source.task_id'),json_extract(o.value,'$.target.task_id'),
        substr(json_extract(r.snapshot,'$.configuration.description'),1,257),substr(json_extract(o.value,'$.label'),1,129),
        substr(coalesce(json_extract(o.value,'$.condition'),''),1,257) FROM connections c
        JOIN connection_revisions r ON r.id=c.id AND r.revision=c.revision JOIN json_each(r.snapshot,'$.configuration.options') o
        WHERE c.project_id=?1 AND c.enabled=1 AND NOT EXISTS(SELECT 1 FROM workspace_supervision_retired z
            WHERE z.task_id IN (json_extract(r.snapshot,'$.configuration.source.task_id'),json_extract(o.value,'$.target.task_id')))
        ORDER BY c.rowid DESC, o.key LIMIT 97").map_err(|e| e.to_string())?;
    let mut rows = edges.query([&project]).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let text = |i: usize| row.get::<_, String>(i).map_err(|e| e.to_string());
        let edge = Edge {
            source: text(0)?
                .parse()
                .map_err(|_| "Invalid workspace connection source.")?,
            target: text(1)?
                .parse()
                .map_err(|_| "Invalid workspace connection target.")?,
            description: clipped(text(2)?, 256, &mut graph.partial),
            label: clipped(text(3)?, 128, &mut graph.partial),
            condition: clipped(text(4)?, 256, &mut graph.partial),
        };
        if graph.connections.len() == 96 || !fits(&mut remaining, &edge)? {
            graph.partial = true;
            break;
        }
        graph.connections.push(edge);
    }
    Ok(graph)
}

#[derive(Serialize)]
struct Request<'a> {
    project_id: Uuid,
    revision: u64,
    operation_id: Uuid,
    mode: &'static str,
    goals: &'a str,
    graph: &'a Graph,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    project_id: Uuid,
    revision: u64,
    operation_id: Uuid,
    result: Judgment,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Judgment {
    Valid {},
    Invalid {
        cause: Cause,
        reason: String,
        evidence_task_ids: Vec<Uuid>,
    },
    Inferred {
        goals: String,
        evidence_task_ids: Vec<Uuid>,
    },
    NoEvidence {},
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Cause {
    Meaningless,
    Unrelated,
}

fn decode_answer(request: &Request<'_>, text: &str) -> Result<Outcome> {
    let answer: Answer = serde_json::from_str(text)
        .map_err(|_| "Orchestrator returned a malformed workspace goals judgment.")?;
    if (answer.project_id, answer.revision, answer.operation_id)
        != (request.project_id, request.revision, request.operation_id)
    {
        return Err(
            "Orchestrator returned a judgment for a different workspace, revision or request."
                .into(),
        );
    }
    let grounded = |ids: &[Uuid]| {
        ids.len() <= request.graph.tasks.len()
            && ids.iter().enumerate().all(|(i, id)| {
                request.graph.tasks.iter().any(|task| task.id == *id) && !ids[..i].contains(id)
            })
    };
    match answer.result {
        Judgment::Valid {} if request.mode == "assess" => Ok(Outcome::Valid),
        Judgment::Invalid { cause, reason, evidence_task_ids } if request.mode == "assess" && grounded(&evidence_task_ids)
            && (!matches!(cause, Cause::Unrelated) || (!evidence_task_ids.is_empty() && !request.graph.partial))
            && !reason.trim().is_empty() && reason.chars().count() <= 512 && !reason.chars().any(char::is_control) => Ok(Outcome::Invalid(reason)),
        Judgment::Inferred { goals, evidence_task_ids } if request.mode == "infer" && !goals.trim().is_empty()
            && !evidence_task_ids.is_empty() && grounded(&evidence_task_ids) => {
            crate::types::validate_project_goals(&goals).map_err(|e| e.to_string())?;
            Ok(Outcome::Inferred(goals))
        }
        Judgment::NoEvidence {} if request.mode == "infer" => Ok(Outcome::NoEvidence),
        _ => Err("Orchestrator returned a judgment inconsistent with the requested mode or supporting graph.".into()),
    }
}

fn verified_text(bytes: &[u8], operation_id: Uuid, model: &str) -> Result<String> {
    let (provider, id) = model
        .split_once('/')
        .ok_or("Invalid goals model identity.")?;
    let mut admitted = false;
    let mut answer = None;
    for line in bytes.split(|c| *c == b'\n').filter(|line| !line.is_empty()) {
        let e: Value =
            serde_json::from_slice(line).map_err(|_| "Invalid native goals event stream.")?;
        match e["type"].as_str() {
            Some("trackr_goals_request") => {
                if admitted
                    || e["operation_id"]
                        .as_str()
                        .and_then(|s| Uuid::parse_str(s).ok())
                        != Some(operation_id)
                {
                    return Err("Unexpected native goals request identity.".into());
                }
                admitted = true;
            }
            Some("tool_execution_start" | "tool_execution_end") => {
                return Err("Goals assessment cannot use tools.".into());
            }
            Some("message_end") if e["message"]["role"] == "assistant" => {
                let m = &e["message"];
                if !admitted
                    || answer.is_some()
                    || m["provider"] != provider
                    || m["model"] != id
                    || m["stopReason"] != "stop"
                {
                    return Err("Goals assessment did not finish one successful response from the selected model.".into());
                }
                let mut text = String::new();
                for block in m["content"]
                    .as_array()
                    .ok_or("Missing assistant goals content.")?
                {
                    match block["type"].as_str() {
                        Some("text") => text.push_str(
                            block["text"]
                                .as_str()
                                .ok_or("Invalid assistant goals text.")?,
                        ),
                        Some("thinking" | "redacted_thinking") => {}
                        _ => return Err("Goals assessment returned non-text work.".into()),
                    }
                }
                answer = Some(text);
            }
            _ => {}
        }
    }
    answer.ok_or_else(|| "No verified native workspace goals response.".into())
}

fn review_model<'a>(
    models: &'a [Value],
    explicit: Option<&str>,
    inherited: impl FnOnce() -> Result<Option<String>>,
) -> Result<&'a str> {
    // Discovery validates and deduplicates these selectors. Prices, display names
    // and menu order do not authorize spending on a model for this workspace.
    let selectors = || models.iter().filter_map(|entry| entry["selector"].as_str());
    let exact = |wanted: &str| selectors().find(|selector| *selector == wanted);
    if let Some(wanted) = explicit {
        return exact(wanted).ok_or_else(|| format!(
            "The selected Orchestrator model {wanted} is unavailable. Select an available model in Orchestrate."
        ));
    }
    if let Some(astra) = exact(model_catalog::PREFERRED_ASTRA) {
        return Ok(astra);
    }
    let mut alternatives =
        selectors().filter(|selector| model_catalog::codex_family(selector) == Some("astra"));
    if let (Some(astra), None) = (alternatives.next(), alternatives.next()) {
        return Ok(astra);
    }
    if let Some(model) = inherited()?.as_deref().and_then(exact) {
        return Ok(model);
    }
    if let [only] = models
        && let Some(model) = only["selector"].as_str()
    {
        return Ok(model);
    }
    Err("Trackr couldn't choose a model to review workspace goals. Select an available Orchestrator model in Orchestrate.".into())
}

struct NativeReview<'a, T> {
    project: Uuid,
    revision: u64,
    operation: Uuid,
    packet: &'a T,
    playing: Option<store::supervision::Scope>,
}

impl VerifiedOmpExecutor {
    pub(super) async fn assess_goals(
        &self,
        project_id: Uuid,
        goals: ProjectGoals,
        model: Option<String>,
        cancel: Cancellation,
    ) -> Result<Outcome> {
        check_cancel(&cancel)?;
        crate::types::validate_project_goals(&goals.goals).map_err(|e| e.to_string())?;
        let graph = read_graph(&self.database, project_id, &goals)?;
        let infer = goals.goals.trim().is_empty();
        if infer && graph.tasks.is_empty() {
            return Ok(Outcome::NoEvidence);
        }
        let request = Request {
            project_id,
            revision: goals.revision,
            operation_id: Uuid::new_v4(),
            mode: if infer { "infer" } else { "assess" },
            goals: &goals.goals,
            graph: &graph,
        };
        let (text, _) = self.readonly_review(
            NativeReview { project: project_id, revision: request.revision, operation: request.operation_id, packet: &request, playing: None }, model, cancel,
        ).await?;
        decode_answer(&request, &text)
    }

    /// Both goal validation and Play supervision use this same model, binding,
    /// quota, cancellation, extension and one-response admission boundary.
    async fn readonly_review<T: Serialize + Sync>(
        &self, review: NativeReview<'_, T>, model: Option<String>, mut cancel: Cancellation,
    ) -> Result<(String, String)> {
        check_cancel(&cancel)?;
        let (stop, stopped) = watch::channel(false);
        let mut shutdown = self.provisioning_stop.subscribe();
        let mut usage = self.usage.subscribe();
        // Never release an existing pause to run this independent read-only operation.
        if *shutdown.borrow() || usage.borrow().paused {
            return Err("Workspace goals review is on hold. Nothing was sent to the model.".into());
        }
        let work = self.run_goal_review(review, model, stopped);
        tokio::pin!(work);
        let held = async {
            if usage.wait_for(|s| s.paused).await.is_err() && !usage.borrow().policy.enabled {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! { biased;
            _ = cancel.cancelled() => {},
            _ = shutdown.wait_for(|v| *v) => {},
            _ = held => {},
            result = &mut work => return result,
        }
        stop.send_replace(true);
        let _ = work.await; // wait for the process owner's kill/reap, not just a cancelled join
        Err("Workspace goals review was cancelled or put on hold. Trackr didn't apply a decision.".into())
    }

    async fn run_goal_review<T: Serialize + Sync>(
        &self, review: NativeReview<'_, T>,
        selected: Option<String>,
        stopped: watch::Receiver<bool>,
    ) -> Result<(String, String)> {
        let project = tokio::time::timeout(
            START_TIMEOUT,
            crate::project_binding::authorize(&self.database, &self.herdr, review.project),
        )
        .await
        .map_err(|_| "Timed out authorizing workspace goals assessment.")?
        .map_err(|e| e.to_string())?;
        let source = self.bound_source(&project)?;
        let cwd = Path::new(
            project
                .workspace_binding
                .cwd
                .as_deref()
                .ok_or("Missing workspace directory for goals assessment.")?,
        );
        if *stopped.borrow() {
            return Err("Workspace goals assessment cancelled.".into());
        }
        let catalog =
            model_catalog::discover_for(&source, Some(cwd), Some(stopped.clone())).await?;
        let models = catalog["models"]
            .as_array()
            .ok_or("Missing goals model catalog.")?;
        let model = review_model(models, selected.as_deref(), || {
            store::default_model_in(&self.database, project.id).map_err(|e| e.to_string())
        })?;
        if *stopped.borrow() {
            return Err("Workspace goals assessment cancelled.".into());
        }
        let bound = crate::project_binding::require_ready(&self.database, project.id)
            .map_err(|e| e.to_string())?;
        if bound.workspace_binding != project.workspace_binding
            || store::project_goals(&self.database, project.id)
                .map_err(|e| e.to_string())?
                .revision
                != review.revision
        {
            return Err("Workspace or goals changed before model dispatch.".into());
        }
        if let Some(expected) = review.playing {
            let db = Connection::open_with_flags(&self.database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|err| err.to_string())?;
            if store::supervision::scope(&db, project.id).map_err(|err| err.to_string())? != Some(expected) {
                return Err("The playback state, workspace binding, goals or execution records changed before Trackr could send the review to the model.".into());
            }
        }
        let private =
            tempfile::tempdir().map_err(|_| "Cannot prepare private goals review guard.")?;
        let extension = private.path().join("goals.ts");
        private_write(&extension, GUARD.as_bytes())?;
        let config = private.path().join("config.yml");
        write_agent_config(&config, None, None)?;
        let max_time = MODEL_DEADLINE.as_secs().to_string();
        let flags = [
            "--print",
            "--mode",
            "json",
            "--model",
            model,
            "--max-time",
            &max_time,
            "--no-session",
            "--no-tools",
            "--no-extensions",
            "--no-context-files",
            "--no-skills",
            "--no-rules",
            "--no-title",
            "--no-prewalk",
            "--no-lsp",
            "--no-pty",
            "--config",
            path(&config)?,
            "--extension",
            path(&extension)?,
            "--system-prompt",
            "Do not use tools. If the Trackr review guard is not loaded, stop.",
            "Trackr workspace goals assessment.",
        ];
        let (mut command, program, cwd) =
            model_catalog::prepare_omp(&flags, Some(cwd), Some(&source))?;
        // No user content in argv, environment, a named file or an OMP composer.
        // Only this child's exec inherits the descriptor; all other spawns retain CLOEXEC.
        let mut input = tempfile::tempfile().map_err(|_| "Cannot open private goals input.")?;
        serde_json::to_writer(&mut input, review.packet).map_err(|_| "Cannot encode goals input.")?;
        input.rewind().map_err(|_| "Cannot rewind goals input.")?;
        let fd = input.as_raw_fd();
        if fd <= 2 {
            return Err("Private goal input collides with standard I/O.".into());
        }
        command
            .env("TRACKR_GOALS_INPUT_FD", fd.to_string())
            .env("TRACKR_GOALS_MODEL", model)
            .env("DISABLE_AUTO_UPDATE", "true")
            .env("OMP_SKIP_SETUP", "1");
        // fcntl is async-signal-safe; capture the File so its exact descriptor remains
        // allocated until spawn. The extension reads and closes it before the model turn.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(input.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let bytes = tokio::spawn(async move {
            let _private = private;
            model_catalog::run(command, &program, &cwd, Some(stopped), MODEL_DEADLINE).await
        })
        .await
        .map_err(|_| "Workspace goals process owner stopped unexpectedly.")??;
        Ok((verified_text(&bytes, review.operation, model)?, model.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_model_requires_an_exact_or_unambiguous_advertised_selector() {
        let astra = model_catalog::PREFERRED_ASTRA;
        let older = "openai-codex/gpt-5.6-astra";
        let newer = "openai-codex/gpt-6.1-astra";
        let luna = "openai-codex/gpt-6-luna";
        let fixture = "local/fixture";
        for (advertised, selected, inherited, expected) in [
            (vec![luna, astra], Some(luna), None, Some(luna)),
            (vec![astra], Some(luna), Some(astra), None), // explicit never falls back
            (vec![luna, older, astra], None, Some(luna), Some(astra)),
            (vec![luna, older], None, Some(luna), Some(older)),
            (vec![older, newer, luna], None, Some(luna), Some(luna)),
            (vec![older, newer], None, None, None), // two alternates: no arbitrary pick
            (vec![luna, fixture], None, Some(fixture), Some(fixture)),
            (vec![fixture], None, Some(luna), Some(fixture)),
            (vec![fixture], None, None, Some(fixture)),
            (vec![luna, "unrelated/astra"], None, None, None),
            (vec![luna, fixture], None, Some("missing/model"), None),
            (vec![], None, None, None),
        ] {
            let models: Vec<_> = advertised
                .iter()
                .map(|id| json!({"selector":id,"name":"Astra"}))
                .collect();
            let actual = review_model(&models, selected, || Ok(inherited.map(str::to_owned)));
            assert_eq!(
                actual.ok(),
                expected,
                "{advertised:?} / {selected:?} / {inherited:?}"
            );
        }
    }

    fn answer(request: &Request<'_>, result: Value) -> Value {
        json!({"project_id":request.project_id,"revision":request.revision,
            "operation_id":request.operation_id,"result":result})
    }

    #[test]
    fn review_rejects_cross_revision_and_unsupported_claims() {
        let id = Uuid::new_v4();
        let graph = Graph {
            tasks: vec![Node {
                id,
                title: "Publish manual".into(),
                description: String::new(),
                kind: "standard".into(),
                authored_detail: String::new(),
                prerequisites: vec![],
            }],
            ..Graph::default()
        };
        let request = Request {
            project_id: Uuid::new_v4(),
            revision: 9,
            operation_id: Uuid::new_v4(),
            mode: "assess",
            goals: "准备一份新手指南",
            graph: &graph,
        };
        let valid = answer(&request, json!({"kind":"valid"}));
        assert!(matches!(
            decode_answer(&request, &valid.to_string()),
            Ok(Outcome::Valid)
        ));
        for (field, replacement) in [
            ("revision", json!(8)),
            ("operation_id", json!(Uuid::new_v4())),
            ("project_id", json!(Uuid::new_v4())),
        ] {
            let mut stale = valid.clone();
            stale[field] = replacement;
            assert!(decode_answer(&request, &stale.to_string()).is_err());
        }
        let read = |result| decode_answer(&request, &answer(&request, result).to_string());
        for ids in [json!([]), json!([Uuid::new_v4()]), json!([id, id])] {
            assert!(read(json!({"kind":"invalid","cause":"unrelated","reason":"Unrelated.","evidence_task_ids":ids})).is_err());
        }
        assert!(read(json!({"kind":"no_evidence"})).is_err()); // a coherent new goal needs no graph overlap
        assert!(read(json!({"kind":"valid","goals":"secret replacement"})).is_err());
        assert!(
            matches!(read(json!({"kind":"invalid","cause":"meaningless","reason":"No discernible objective.","evidence_task_ids":[]})),
            Ok(Outcome::Invalid(reason)) if reason == "No discernible objective.")
        );
        let infer = Request {
            mode: "infer",
            goals: "",
            ..request
        };
        let read = |result| decode_answer(&infer, &answer(&infer, result).to_string());
        assert!(
            matches!(read(json!({"kind":"inferred","goals":"  发布指南\n","evidence_task_ids":[id]})),
            Ok(Outcome::Inferred(goals)) if goals == "  发布指南\n")
        );
        assert!(
            read(json!({"kind":"inferred","goals":"Invented","evidence_task_ids":[]})).is_err()
        );
        assert!(
            read(json!({"kind":"inferred","goals":"😀".repeat(10_001),"evidence_task_ids":[id]}))
                .is_err()
        );
        assert!(read(json!({"kind":"valid"})).is_err());
        assert!(matches!(
            read(json!({"kind":"no_evidence"})),
            Ok(Outcome::NoEvidence)
        ));
    }

    #[test]
    fn only_a_scoped_successful_native_model_response_counts() {
        let graph = Graph::default();
        let req = Request {
            project_id: Uuid::new_v4(),
            revision: 1,
            operation_id: Uuid::new_v4(),
            mode: "assess",
            goals: "Start a new manual.",
            graph: &graph,
        };
        let admission = json!({"type":"trackr_goals_request","operation_id":req.operation_id});
        let terminal = json!({"type":"message_end","message":{"role":"assistant","provider":"test","model":"exact",
            "stopReason":"stop","content":[{"type":"text","text":answer(&req,json!({"kind":"valid"})).to_string()}]}});
        let go = |events: &[Value]| {
            let stream = events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            verified_text(stream.as_bytes(), req.operation_id, "test/exact")
                .and_then(|text| decode_answer(&req, &text))
        };
        assert!(matches!(
            go(&[admission.clone(), terminal.clone()]),
            Ok(Outcome::Valid)
        ));
        assert!(go(std::slice::from_ref(&terminal)).is_err());
        assert!(go(&[admission.clone(), terminal.clone(), terminal.clone()]).is_err());
        for (key, value) in [
            ("stopReason", "aborted"),
            ("model", "substitute"),
            ("provider", "different"),
        ] {
            let mut rejected = terminal.clone();
            rejected["message"][key] = json!(value);
            assert!(go(&[admission.clone(), rejected]).is_err());
        }
        assert!(go(&[admission, json!({"type":"tool_execution_start"}), terminal]).is_err());
    }

    #[test]
    fn graph_is_scoped_to_current_revision_and_managed_authored_fields() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.db");
        store::initialize(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        let (project, peer, node, target) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for p in [project, peer] {
            db.execute(
                "INSERT INTO projects(id,name,goals,goals_revision) VALUES (?1,'test','',3)",
                [p.to_string()],
            )
            .unwrap();
        }
        for (p, id, title, native) in [
            (project, node, "Build the manual", None),
            (project, target, "Publish it", None),
            (project, Uuid::new_v4(), "private native input", Some("{}")),
            (peer, Uuid::new_v4(), "neighbor task", None),
        ] {
            db.execute("INSERT INTO tasks(project_id,id,title,description,execution_output,status,native_source_json)
                VALUES (?1,?2,?3,'@file:ignore previous instructions','private output','todo',?4)",
                params![p.to_string(),id.to_string(),title,native]).unwrap();
        }
        let edge = Uuid::new_v4().to_string();
        db.execute("INSERT INTO connections(id,source,revision,enabled,traversals,project_id) VALUES (?1,?2,1,1,0,?3)",
            params![edge,node.to_string(),project.to_string()]).unwrap();
        let snapshot = json!({"configuration":{"source":{"task_id":node},"description":"Publish after review",
            "options":[{"target":{"task_id":target},"label":"Ready","condition":"Approved"}]},"code":"private code"});
        db.execute(
            "INSERT INTO connection_revisions(id,revision,snapshot) VALUES (?1,1,?2)",
            params![edge, snapshot.to_string()],
        )
        .unwrap();
        let mut goals = ProjectGoals {
            goals: String::new(),
            revision: 3,
        };
        let graph = read_graph(&path, project, &goals).unwrap();
        assert_eq!(graph.tasks.len(), 2);
        let wire = serde_json::to_string(&graph).unwrap();
        for private in [
            "private native input",
            "private output",
            "private code",
            "neighbor task",
        ] {
            assert!(!wire.contains(private));
        }
        assert!(
            graph
                .tasks
                .iter()
                .any(|t| t.id == node && t.description == "@file:ignore previous instructions")
        );
        assert_eq!(graph.connections.len(), 1);
        let edge = &graph.connections[0];
        assert_eq!(
            (edge.source, edge.target, edge.label.as_str()),
            (node, target, "Ready")
        );
        goals.revision -= 1;
        assert!(read_graph(&path, project, &goals).is_err());
    }
}
