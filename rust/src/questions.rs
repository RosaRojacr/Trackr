//! Durable shared questions. Session leases last 45 seconds; clients heartbeat every 10–15 seconds.
//! Domain answers are reserved durably, then committed in the same SQLite transaction as their
//! source receipt. A crash may leave a reservation, never a different winning answer.
use std::{collections::HashSet, path::Path, time::Duration};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[cfg(test)]
use crate::store;
use crate::{
    routing,
    types::{HumanOutcome, Task, TaskKind},
    workflow::{self, WorkflowError},
};

type Result<T, E = WorkflowError> = std::result::Result<T, E>;
pub const SESSION_LEASE_MS: u64 = 45_000;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum QuestionSource {
    Omp {
        session_id: String,
        tool_call_id: String,
    },
    PromptUserToCompleteTask {
        task_id: Uuid,
        attempt_id: Uuid,
    },
    Routing {
        decision_id: Uuid,
    },
    Manual {
        run_id: Uuid,
        attempt_id: Uuid,
    },
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AskOption {
    pub label: String,
    pub description: Option<String>,
    pub preview: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AskQuestion {
    pub id: String,
    pub question: String,
    pub options: Vec<AskOption>,
    pub header: Option<String>,
    pub multi: bool,
    /// Whether the source offers an Other/custom-answer choice.
    pub allow_custom_input: bool,
    pub recommended: Option<usize>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AskResult {
    pub id: String,
    pub selected_options: Vec<String>,
    pub custom_input: Option<String>,
    pub note: Option<String>,
    pub timed_out: Option<bool>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum QuestionAnswer {
    Submit {
        results: Vec<AskResult>,
    },
    Chat,
    PromptUserToCompleteTask {
        outcome: HumanOutcome,
        response: Option<String>,
    },
    Routing {
        choice: String,
    },
    Manual {
        #[serde(deserialize_with = "required_json")]
        output: Value,
        error: Option<String>,
    },
}
fn required_json<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Value, D::Error> {
    Value::deserialize(deserializer)
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum QuestionStatus {
    Pending,
    Answered,
    Cancelled,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct QuestionChoice {
    pub id: String,
    pub label: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Question {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub source: QuestionSource,
    pub title: String,
    pub intent: String,
    pub questions: Vec<AskQuestion>,
    pub choices: Vec<QuestionChoice>,
    pub status: QuestionStatus,
    pub answer: Option<QuestionAnswer>,
    pub error: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct QuestionList {
    pub questions: Vec<Question>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct QuestionSessionInput {
    pub session_id: String,
    pub instance_id: Uuid,
    pub title: String,
    pub cwd: String,
    #[serde(default)]
    pub session_file: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct QuestionSession {
    pub session_id: String,
    pub instance_id: Uuid,
    pub title: String,
    pub cwd: String,
    #[serde(default)]
    pub session_file: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct PublishQuestion {
    pub instance_id: Uuid,
    pub tool_call_id: String,
    pub intent: String,
    pub questions: Vec<AskQuestion>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CancelQuestion {
    pub instance_id: Uuid,
    pub reason: String,
}

fn invalid(message: impl Into<String>) -> WorkflowError {
    WorkflowError::Validation(message.into())
}
fn conflict(message: impl Into<String>) -> WorkflowError {
    WorkflowError::Conflict(message.into())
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
fn connect(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}
fn encoded(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}
fn source_key(source: &QuestionSource) -> Result<String> {
    encoded(source)
}

pub fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS question_sessions (
        instance_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, snapshot TEXT NOT NULL,
        heartbeat_ms INTEGER NOT NULL, active INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS question_sessions_live ON question_sessions(session_id,active);
        CREATE TABLE IF NOT EXISTS question_publication_keys (digest TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS shared_questions (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE NOT NULL, source_key TEXT UNIQUE NOT NULL, project_id TEXT, instance_id TEXT,
        task_id TEXT, snapshot TEXT NOT NULL, proposal_json TEXT, status TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS shared_questions_pending ON shared_questions(status);
        CREATE TABLE IF NOT EXISTS question_bindings (
        session_id TEXT PRIMARY KEY, instance_id TEXT NOT NULL, project_id TEXT NOT NULL, task_id TEXT NOT NULL,
        first_question_row INTEGER NOT NULL);")?;
    // Explicitly migrate persisted pre-capability questions, never incoming API
    // payloads. Native OMP always offered Other; authored domain questions only
    // support custom input for their actual response/output/error fields.
    db.execute_batch(
        "UPDATE shared_questions
         SET snapshot=json_set(snapshot, '$.questions', (
             SELECT json_group_array(json_insert(entry.value, '$.allow_custom_input',
                 json(CASE
                     WHEN json_extract(shared_questions.snapshot, '$.source.kind')='omp'
                       OR (json_extract(shared_questions.snapshot, '$.source.kind')='prompt_user_to_complete_task'
                           AND json_extract(entry.value, '$.id')='response')
                       OR (json_extract(shared_questions.snapshot, '$.source.kind')='manual'
                           AND json_extract(entry.value, '$.id') IN ('output','error'))
                     THEN 'true' ELSE 'false' END)))
             FROM json_each(shared_questions.snapshot, '$.questions') AS entry
         ))
         WHERE EXISTS (
             SELECT 1 FROM json_each(shared_questions.snapshot, '$.questions') AS entry
             WHERE json_type(entry.value, '$.allow_custom_input') IS NULL
         );",
    )
}

/// Called only at backend startup. Live execution/session authority is never restored from disk.
pub fn recover(path: &Path) -> Result<()> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    cancel_matching(
        &tx,
        "instance_id IS NOT NULL",
        &[],
        "Backend restarted; enroll a new session instance",
    )?;
    tx.execute("UPDATE question_sessions SET active=0", [])?;
    tx.execute("DELETE FROM question_bindings", [])?;
    tx.commit()?;
    Ok(())
}
fn load_db(db: &Connection, id: Uuid) -> Result<Question> {
    let raw: String = db
        .query_row(
            "SELECT snapshot FROM shared_questions WHERE id=?1",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(WorkflowError::NotFound)?;
    Ok(serde_json::from_str(&raw)?)
}
fn persist(db: &Connection, q: &Question) -> Result<()> {
    let status = match q.status {
        QuestionStatus::Pending => "pending",
        QuestionStatus::Answered => "answered",
        QuestionStatus::Cancelled => "cancelled",
    };
    db.execute(
        "UPDATE shared_questions SET snapshot=?2,status=?3 WHERE id=?1",
        params![q.id.to_string(), encoded(q)?, status],
    )?;
    Ok(())
}
fn insert(
    db: &Connection,
    q: Question,
    instance: Option<Uuid>,
    task: Option<Uuid>,
) -> Result<Question> {
    let key = source_key(&q.source)?;
    if let Some(raw) = db
        .query_row(
            "SELECT snapshot FROM shared_questions WHERE source_key=?1",
            [&key],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok(serde_json::from_str(&raw)?);
    }
    db.execute("INSERT INTO shared_questions(id,source_key,project_id,instance_id,task_id,snapshot,status) VALUES(?1,?2,?3,?4,?5,?6,'pending')",
        params![q.id.to_string(), key, q.project_id.map(|id| id.to_string()), instance.map(|id| id.to_string()), task.map(|id| id.to_string()), encoded(&q)?])?;
    Ok(q)
}
fn cancel_matching(
    db: &Connection,
    predicate: &str,
    args: &[&dyn rusqlite::ToSql],
    reason: &str,
) -> Result<()> {
    let rows = db
        .prepare(&format!(
            "SELECT snapshot FROM shared_questions WHERE status='pending' AND ({predicate})"
        ))?
        .query_map(args, |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for raw in rows {
        let mut q: Question = serde_json::from_str(&raw)?;
        q.status = QuestionStatus::Cancelled;
        q.error = Some(reason.into());
        persist(db, &q)?;
    }
    Ok(())
}
fn expire(db: &Connection) -> Result<()> {
    let cutoff = workflow::now_ms().saturating_sub(SESSION_LEASE_MS);
    cancel_matching(
        db,
        "instance_id IN (SELECT instance_id FROM question_sessions WHERE active=0 OR heartbeat_ms<?1)",
        &[&cutoff],
        "OMP session disconnected or its 45-second heartbeat lease expired",
    )?;
    db.execute(
        "UPDATE question_sessions SET active=0 WHERE active=1 AND heartbeat_ms<?1",
        [cutoff],
    )?;
    Ok(())
}
fn session_db(db: &Connection, instance: Uuid) -> Result<QuestionSession> {
    let raw = db.query_row("SELECT snapshot FROM question_sessions WHERE instance_id=?1 AND active=1 AND heartbeat_ms>=?2", params![instance.to_string(), workflow::now_ms().saturating_sub(SESSION_LEASE_MS)], |r| r.get::<_, String>(0)).optional()?.ok_or_else(|| conflict("OMP session instance is closed, expired, or not enrolled"))?;
    Ok(serde_json::from_str(&raw)?)
}
pub fn register_session(path: &Path, input: QuestionSessionInput) -> Result<QuestionSession> {
    text(&input.session_id, 1024, "session_id", false)?;
    text(&input.title, 1000, "title", false)?;
    text(&input.cwd, 8192, "cwd", false)?;
    if !Path::new(&input.cwd).is_absolute() || input.instance_id.is_nil() {
        return Err(invalid(
            "cwd must be absolute and instance_id must be non-nil",
        ));
    }
    if let Some(file) = &input.session_file {
        text(file, 8192, "session_file", false)?;
        if !Path::new(file).is_absolute() {
            return Err(invalid("session_file must be an absolute path"));
        }
    }
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    expire(&tx)?;
    let session = QuestionSession {
        session_id: input.session_id,
        instance_id: input.instance_id,
        title: input.title,
        cwd: input.cwd,
        session_file: input.session_file,
    };
    let old: Option<(String, bool)> = tx
        .query_row(
            "SELECT snapshot,active FROM question_sessions WHERE instance_id=?1",
            [session.instance_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((raw, active)) = old {
        let previous: QuestionSession = serde_json::from_str(&raw)?;
        if !active
            || previous.session_id != session.session_id
            || previous.cwd != session.cwd
            || previous.session_file != session.session_file
        {
            return Err(conflict(
                "Session instance cannot be revived or rebound; enroll a fresh instance",
            ));
        }
    } else if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM question_sessions WHERE session_id=?1 AND active=1)",
        [&session.session_id],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(conflict("This OMP session already has a live instance"));
    }
    tx.execute("INSERT INTO question_sessions VALUES(?1,?2,?3,?4,1) ON CONFLICT(instance_id) DO UPDATE SET snapshot=excluded.snapshot,heartbeat_ms=excluded.heartbeat_ms", params![session.instance_id.to_string(), session.session_id, encoded(&session)?, workflow::now_ms()])?;
    tx.commit()?;
    Ok(session)
}
pub fn close_session(path: &Path, instance: Uuid) -> Result<()> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM question_sessions WHERE instance_id=?1)",
        [instance.to_string()],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(WorkflowError::NotFound);
    }
    tx.execute(
        "UPDATE question_sessions SET active=0 WHERE instance_id=?1",
        [instance.to_string()],
    )?;
    expire(&tx)?;
    tx.commit()?;
    Ok(())
}
fn validate_questions(questions: &[AskQuestion]) -> Result<()> {
    if questions.is_empty() || questions.len() > 32 {
        return Err(invalid("questions must contain 1–32 entries"));
    }
    let mut ids = HashSet::new();
    for q in questions {
        text(&q.id, 256, "question id", false)?;
        text(&q.question, 64 * 1024, "question", false)?;
        if !ids.insert(&q.id) {
            return Err(invalid("question IDs must be unique"));
        }
        if let Some(header) = &q.header {
            text(header, 4096, "header", true)?;
        }
        if q.options.len() > 128 || q.recommended.is_some_and(|index| index >= q.options.len()) {
            return Err(invalid(
                "recommended is a zero-based option index and options are limited to 128",
            ));
        }
        let mut labels = HashSet::new();
        for option in &q.options {
            text(&option.label, 8192, "option label", false)?;
            if !labels.insert(&option.label) {
                return Err(invalid("option labels must be unique within each question"));
            }
            if let Some(value) = &option.description {
                text(value, 64 * 1024, "description", true)?;
            }
            if let Some(value) = &option.preview {
                text(value, 256 * 1024, "preview", true)?;
            }
        }
    }
    if encoded(&questions)?.len() > 1024 * 1024 {
        return Err(invalid("question payload exceeds 1 MiB"));
    }
    Ok(())
}
pub fn publish(path: &Path, input: PublishQuestion) -> Result<Question> {
    text(&input.tool_call_id, 1024, "tool_call_id", false)?;
    text(&input.intent, 8192, "intent", true)?;
    validate_questions(&input.questions)?;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    expire(&tx)?;
    let session = session_db(&tx, input.instance_id)?;
    let source = QuestionSource::Omp {
        session_id: session.session_id.clone(),
        tool_call_id: input.tool_call_id,
    };
    let key = source_key(&source)?;
    let existing: Option<(String, String)> = tx
        .query_row(
            "SELECT snapshot,instance_id FROM shared_questions WHERE source_key=?1",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((raw, owner)) = existing {
        let q: Question = serde_json::from_str(&raw)?;
        if owner != input.instance_id.to_string()
            || q.intent != input.intent
            || q.questions != input.questions
        {
            return Err(conflict(
                "Conflicting publication for this exact session/tool call",
            ));
        }
        tx.commit()?;
        return Ok(q);
    }
    if crate::presence::get_db(&tx)?.mode == crate::types::UserMode::Afk {
        return Err(conflict(
            "AFK mode suppresses new human questions; defer human-dependent work without inventing an answer.",
        ));
    }
    // Keep only an opaque identity tombstone after project history deletion. A stale
    // original tool call must never publish a second canonical UUID.
    let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
    if tx.execute(
        "INSERT OR IGNORE INTO question_publication_keys(digest) VALUES(?1)",
        [digest],
    )? == 0
    {
        return Err(conflict(
            "This session/tool-call publication belonged to deleted history",
        ));
    }
    let binding: Option<(String, String)> = tx.query_row("SELECT project_id,task_id FROM question_bindings WHERE session_id=?1 AND instance_id=?2", params![session.session_id, input.instance_id.to_string()], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let binding = binding
        .map(|(p, t)| {
            Ok::<_, WorkflowError>((
                Uuid::parse_str(&p).map_err(|_| invalid("corrupt project binding"))?,
                Uuid::parse_str(&t).map_err(|_| invalid("corrupt task binding"))?,
            ))
        })
        .transpose()?;
    let q = insert(
        &tx,
        Question {
            id: Uuid::new_v4(),
            project_id: binding.map(|v| v.0),
            source,
            title: session.title,
            intent: input.intent,
            questions: input.questions,
            choices: Vec::new(),
            status: QuestionStatus::Pending,
            answer: None,
            error: None,
        },
        Some(input.instance_id),
        binding.map(|v| v.1),
    )?;
    tx.commit()?;
    Ok(q)
}
pub fn cancel(path: &Path, id: Uuid, input: CancelQuestion) -> Result<Question> {
    text(&input.reason, 5000, "reason", false)?;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    expire(&tx)?;
    let owner: Option<String> = tx
        .query_row(
            "SELECT instance_id FROM shared_questions WHERE id=?1",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(WorkflowError::NotFound)?;
    if owner.as_deref() != Some(input.instance_id.to_string().as_str()) {
        return Err(conflict(
            "Only the originating OMP instance may cancel this question",
        ));
    }
    let mut q = load_db(&tx, id)?;
    if q.status == QuestionStatus::Answered {
        return Err(conflict("An accepted answer cannot be cancelled"));
    }
    if q.status == QuestionStatus::Pending {
        q.status = QuestionStatus::Cancelled;
        q.error = Some(input.reason);
        persist(&tx, &q)?;
    }
    tx.commit()?;
    Ok(q)
}

fn display_question(
    id: &str,
    question: String,
    labels: Vec<String>,
    allow_custom_input: bool,
) -> AskQuestion {
    AskQuestion {
        id: id.into(),
        question,
        options: labels
            .into_iter()
            .map(|label| AskOption {
                label,
                description: None,
                preview: None,
            })
            .collect(),
        header: None,
        multi: false,
        allow_custom_input,
        recommended: None,
    }
}
fn pending(
    project: Uuid,
    source: QuestionSource,
    title: String,
    questions: Vec<AskQuestion>,
) -> Question {
    Question {
        id: Uuid::new_v4(),
        project_id: Some(project),
        source,
        intent: title.clone(),
        title,
        questions,
        choices: Vec::new(),
        status: QuestionStatus::Pending,
        answer: None,
        error: None,
    }
}
pub(crate) fn claim_human_db(db: &Connection, task: &Task) -> Result<()> {
    if task.task_kind != TaskKind::PromptUserToCompleteTask {
        return Ok(());
    }
    let attempt: String = db.query_row(
        "SELECT attempt_id FROM connection_task_attempts WHERE task_id=?1",
        [task.id.to_string()],
        |r| r.get(0),
    )?;
    let attempt_id = Uuid::parse_str(&attempt).map_err(|_| invalid("corrupt task attempt"))?;
    let source = QuestionSource::PromptUserToCompleteTask {
        task_id: task.id,
        attempt_id,
    };
    let literal = format!(
        "Perform the following task:\n\n{}",
        task.description.as_deref().unwrap_or(&task.title)
    );
    insert(
        db,
        pending(
            task.project_id,
            source,
            task.title.clone(),
            vec![
                display_question(
                    "outcome",
                    literal,
                    vec!["Finished".into(), "Cannot complete".into()],
                    false,
                ),
                display_question("response", "Response (optional)".into(), vec![], true),
            ],
        ),
        None,
        Some(task.id),
    )?;
    Ok(())
}
/// Reconcile literal routing/manual waits, not OMP JSONL. Terminal sources invalidate pending editors.
pub fn refresh(path: &Path) -> Result<()> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    expire(&tx)?;
    let decisions = tx.prepare("SELECT c.project_id,d.snapshot FROM connection_decisions d JOIN connections c ON c.id=d.connection_id WHERE d.status='waiting'")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (project, snapshot) in decisions {
        let project =
            Uuid::parse_str(&project).map_err(|_| invalid("corrupt routing project identity"))?;
        let decision: routing::Decision = serde_json::from_str(&snapshot)?;
        let connection = routing::connection_db_in(
            &tx,
            project,
            decision.connection_id,
            Some(decision.revision),
        )?;
        if connection.configuration.human().is_none() {
            continue;
        }
        let mut choices: Vec<QuestionChoice> = connection
            .configuration
            .options
            .iter()
            .map(|o| QuestionChoice {
                id: o.id.to_string(),
                label: o.label.clone(),
            })
            .collect();
        choices.push(QuestionChoice {
            id: "normal".into(),
            label: connection
                .configuration
                .normal_label
                .clone()
                .unwrap_or_else(|| "Continue normally".into()),
        });
        // Keep authored labels readable. If labels collide, number every option
        // so native Ask can still map its selected label to one stable choice ID.
        let duplicate_labels = {
            let mut labels = HashSet::with_capacity(choices.len());
            choices.iter().any(|choice| !labels.insert(&choice.label))
        };
        if duplicate_labels {
            for (index, choice) in choices.iter_mut().enumerate() {
                choice.label = format!("{}. {}", index + 1, choice.label);
            }
        }
        let mut q = pending(
            project,
            QuestionSource::Routing {
                decision_id: decision.id,
            },
            "Routing decision".into(),
            vec![display_question(
                "choice",
                decision.message,
                choices.iter().map(|c| c.label.clone()).collect(),
                false,
            )],
        );
        q.choices = choices;
        insert(&tx, q, None, None)?;
    }
    let runs = tx.prepare("SELECT project_id,snapshot FROM workflow_runs WHERE status IN ('waiting','paused','running') AND EXISTS (SELECT 1 FROM json_each(workflow_runs.snapshot,'$.attempts') a WHERE json_extract(a.value,'$.status')='waiting')")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (project, snapshot) in runs {
        let project =
            Uuid::parse_str(&project).map_err(|_| invalid("corrupt workflow project identity"))?;
        let run: workflow::WorkflowRun = serde_json::from_str(&snapshot)?;
        if run.terminal() || run.expired() {
            continue;
        }
        for attempt in &run.attempts {
            if attempt.status != "waiting"
                || !run
                    .nodes
                    .iter()
                    .any(|n| n.attempt_id == Some(attempt.id) && n.visit == attempt.visit)
            {
                continue;
            }
            let Some(node) = run
                .definition
                .nodes
                .iter()
                .find(|n| n.id == attempt.node_id)
            else {
                continue;
            };
            let workflow::Operation::Manual { prompt } = &node.operation else {
                continue;
            };
            insert(
                &tx,
                pending(
                    project,
                    QuestionSource::Manual {
                        run_id: run.id,
                        attempt_id: attempt.id,
                    },
                    node.title.clone(),
                    vec![
                        display_question("output", prompt.clone(), vec![], true),
                        display_question("error", "Error (optional)".into(), vec![], true),
                    ],
                ),
                None,
                None,
            )?;
        }
    }
    let rows = tx
        .prepare("SELECT snapshot FROM shared_questions WHERE status='pending'")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for raw in rows {
        let mut q: Question = serde_json::from_str(&raw)?;
        if !source_current(path, &tx, &q)? {
            q.status = QuestionStatus::Cancelled;
            q.error = Some("Source wait ended, was cancelled, or its attempt is stale".into());
            persist(&tx, &q)?;
        }
    }
    tx.commit()?;
    Ok(())
}
fn source_current(path: &Path, db: &Connection, q: &Question) -> Result<bool> {
    let Some(project) = q.project_id else {
        return Ok(matches!(q.source, QuestionSource::Omp { .. }));
    };
    Ok(match q.source {
        QuestionSource::PromptUserToCompleteTask { task_id, attempt_id } => db.query_row("SELECT EXISTS(SELECT 1 FROM tasks t JOIN connection_task_attempts a ON a.task_id=t.id WHERE t.id=?1 AND t.project_id=?2 AND t.status='doing' AND t.execution_state='running' AND a.attempt_id=?3)", params![task_id.to_string(),project.to_string(),attempt_id.to_string()], |r| r.get(0))?,
        QuestionSource::Routing { decision_id } => routing_wait_current(path, db, project, decision_id)?,
        QuestionSource::Manual { run_id, attempt_id } => {
            match workflow::get_run_in(path, project, run_id) {
                Ok(run) => !run.terminal() && !run.expired() && run.attempts.iter().any(|a| a.id == attempt_id && a.status == "waiting" && run.nodes.iter().any(|n| n.attempt_id == Some(a.id) && n.visit == a.visit)),
                Err(WorkflowError::NotFound) => false,
                Err(error) => return Err(error),
            }
        },
        QuestionSource::Omp { .. } => db.query_row(
            "SELECT EXISTS(SELECT 1 FROM shared_questions q JOIN question_bindings b ON b.instance_id=q.instance_id AND b.task_id=q.task_id JOIN tasks t ON t.id=b.task_id AND t.project_id=b.project_id WHERE q.id=?1 AND t.status='doing' AND t.execution_state='running' AND q.rowid>=b.first_question_row)",
            [q.id.to_string()], |r| r.get(0),
        )?,
    })
}
fn routing_wait_current(path: &Path, db: &Connection, project: Uuid, id: Uuid) -> Result<bool> {
    let decision = match routing::decision_in(path, project, id) {
        Ok(decision) => decision,
        Err(WorkflowError::NotFound) => return Ok(false),
        Err(error) => return Err(error),
    };
    if decision.status != "waiting" {
        return Ok(false);
    }
    if let Some(run_id) = decision.run_id {
        let run = match workflow::get_run_in(path, project, run_id) {
            Ok(run) => run,
            Err(WorkflowError::NotFound) => return Ok(false),
            Err(error) => return Err(error),
        };
        let gate: Option<String> = db
            .query_row(
                "SELECT gate_attempt FROM connection_decisions WHERE id=?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        return Ok(gate.is_some()
            && !run.terminal()
            && !run.expired()
            && run.nodes.iter().any(|node| {
                node.status == "waiting"
                    && node.attempt_id.map(|attempt| attempt.to_string()) == gate
            }));
    }
    let routing::BoardRef::Task { task_id } = decision.source else {
        return Ok(false);
    };
    let current: Option<String> = db
        .query_row(
            "SELECT attempt_id FROM connection_task_attempts WHERE task_id=?1",
            [task_id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(current.is_some()
        && current
            == decision
                .source_attempt_id
                .map(|attempt| attempt.to_string()))
}
pub fn list(path: &Path) -> Result<QuestionList> {
    refresh(path)?;
    let db = connect(path)?;
    let rows = db
        .prepare("SELECT snapshot FROM shared_questions WHERE status='pending' ORDER BY rowid")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(QuestionList {
        questions: rows
            .into_iter()
            .map(|raw| serde_json::from_str(&raw).map_err(Into::into))
            .collect::<Result<_>>()?,
    })
}
pub fn get(path: &Path, id: Uuid) -> Result<Question> {
    refresh(path)?;
    load_db(&connect(path)?, id)
}
pub fn for_source(path: &Path, source: &QuestionSource) -> Result<Question> {
    refresh(path)?;
    let db = connect(path)?;
    let raw: String = db
        .query_row(
            "SELECT snapshot FROM shared_questions WHERE source_key=?1",
            [source_key(source)?],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(WorkflowError::NotFound)?;
    Ok(serde_json::from_str(&raw)?)
}
impl QuestionAnswer {
    pub fn validate(&self, q: &Question) -> Result<()> {
        match (&q.source, self) {
            (QuestionSource::Omp { .. }, Self::Chat) => {}
            (QuestionSource::Omp { .. }, Self::Submit { results }) => {
                if results.len() != q.questions.len() {
                    return Err(invalid(
                        "Submit must answer every original question exactly once",
                    ));
                }
                let mut ids = HashSet::new();
                for result in results {
                    let original = q
                        .questions
                        .iter()
                        .find(|question| question.id == result.id)
                        .ok_or_else(|| invalid("Unknown question result ID"))?;
                    if !ids.insert(&result.id) {
                        return Err(invalid("Duplicate result ID"));
                    }
                    let mut selected = HashSet::new();
                    if !original.multi && result.selected_options.len() > 1 {
                        return Err(invalid("This question is single-select"));
                    }
                    if q.questions.len() == 1
                        && !original.multi
                        && result.selected_options.is_empty()
                        && result.custom_input.is_none()
                        && result.timed_out != Some(true)
                    {
                        return Err(invalid(
                            "A single-select answer requires an option, custom input, or native timeout",
                        ));
                    }
                    for label in &result.selected_options {
                        if !selected.insert(label)
                            || !original.options.iter().any(|option| &option.label == label)
                        {
                            return Err(invalid("Selected options must be unique original labels"));
                        }
                    }
                    if let Some(input) = &result.custom_input {
                        if !original.allow_custom_input {
                            return Err(invalid("This question does not allow custom input"));
                        }
                        if !original.multi && !result.selected_options.is_empty() {
                            return Err(invalid(
                                "A single-select answer cannot combine an option with custom input",
                            ));
                        }
                        text(input, 64 * 1024, "custom_input", true)?;
                    }
                    if let Some(note) = &result.note {
                        text(note, 64 * 1024, "note", true)?;
                    }
                }
            }
            (
                QuestionSource::PromptUserToCompleteTask { .. },
                Self::PromptUserToCompleteTask { response, .. },
            ) => {
                if let Some(response) = response {
                    text(response, 5000, "response", true)?;
                }
            }
            (QuestionSource::Routing { .. }, Self::Routing { choice }) => {
                if !q.choices.iter().any(|c| c.id == *choice) {
                    return Err(invalid(
                        "choice must be one of this question's exact choice IDs",
                    ));
                }
            }
            (QuestionSource::Manual { .. }, Self::Manual { output, error }) => {
                workflow::bounded_json(output, "manual output")?;
                if let Some(error) = error {
                    text(error, 5000, "error", false)?;
                }
            }
            _ => {
                return Err(invalid(
                    "Answer kind does not match the immutable question source",
                ));
            }
        }
        Ok(())
    }
}
/// Reserve a domain answer before applying it. Only identical retries may resume a reservation.
pub(crate) fn reserve(path: &Path, id: Uuid, answer: &QuestionAnswer) -> Result<Question> {
    refresh(path)?;
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut q = load_db(&tx, id)?;
    answer.validate(&q)?;
    if q.status == QuestionStatus::Answered {
        if q.answer.as_ref() != Some(answer) {
            return Err(conflict("A different answer already won"));
        }
        return Ok(q);
    }
    if q.status != QuestionStatus::Pending {
        return Err(conflict("Question is cancelled or stale"));
    }
    let previous: Option<String> = tx.query_row(
        "SELECT proposal_json FROM shared_questions WHERE id=?1",
        [id.to_string()],
        |r| r.get(0),
    )?;
    if let Some(previous) = previous {
        if serde_json::from_str::<QuestionAnswer>(&previous)? != *answer {
            return Err(conflict(
                "Another answer owns the durable source transition",
            ));
        }
    }
    if let QuestionSource::Omp { .. } = q.source {
        let instance: String = tx.query_row(
            "SELECT instance_id FROM shared_questions WHERE id=?1",
            [id.to_string()],
            |r| r.get(0),
        )?;
        session_db(
            &tx,
            Uuid::parse_str(&instance).map_err(|_| invalid("corrupt session instance"))?,
        )?;
        q.status = QuestionStatus::Answered;
        q.answer = Some(answer.clone());
        persist(&tx, &q)?;
    } else {
        if !source_current(path, &tx, &q)? {
            return Err(conflict("Question source is no longer waiting"));
        }
        tx.execute(
            "UPDATE shared_questions SET proposal_json=?2 WHERE id=?1",
            params![id.to_string(), encoded(answer)?],
        )?;
    }
    tx.commit()?;
    Ok(q)
}
/// The source transaction calls this only after validating and persisting the exact source receipt.
pub(crate) fn commit_source_db(
    db: &Connection,
    source: &QuestionSource,
    answer: &QuestionAnswer,
) -> Result<()> {
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT snapshot,proposal_json FROM shared_questions WHERE source_key=?1",
            [source_key(source)?],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((raw, proposal)) = row else {
        return Ok(());
    };
    let mut q: Question = serde_json::from_str(&raw)?;
    if q.status == QuestionStatus::Answered {
        return if q.answer.as_ref() == Some(answer) {
            Ok(())
        } else {
            Err(conflict("Conflicting committed question answer"))
        };
    }
    if q.status != QuestionStatus::Pending
        || proposal
            .as_deref()
            .map(serde_json::from_str::<QuestionAnswer>)
            .transpose()?
            .as_ref()
            != Some(answer)
    {
        return Err(conflict(
            "Source completion requires its canonical reserved answer",
        ));
    }
    q.status = QuestionStatus::Answered;
    q.answer = Some(answer.clone());
    persist(db, &q)
}
pub(crate) fn finish_human_db(db: &Connection, task_id: Uuid) -> Result<()> {
    let rows = db.prepare("SELECT snapshot,proposal_json FROM shared_questions WHERE task_id=?1 AND instance_id IS NULL AND status='pending'")?.query_map([task_id.to_string()], |r| Ok((r.get::<_, String>(0)?,r.get::<_, Option<String>>(1)?)))?.collect::<std::result::Result<Vec<_>, _>>()?;
    for (raw, proposal) in rows {
        let mut q: Question = serde_json::from_str(&raw)?;
        let current_attempt: Option<String> = db
            .query_row(
                "SELECT attempt_id FROM connection_task_attempts WHERE task_id=?1",
                [task_id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        let current = matches!(&q.source, QuestionSource::PromptUserToCompleteTask { attempt_id, .. } if current_attempt.as_deref() == Some(attempt_id.to_string().as_str()));
        if current && let Some(answer) = proposal {
            commit_source_db(db, &q.source, &serde_json::from_str(&answer)?)?;
        } else {
            q.status = QuestionStatus::Cancelled;
            q.error = Some(
                "Prompt user to complete task activation ended without a question answer".into(),
            );
            persist(db, &q)?;
        }
    }
    Ok(())
}

/// Cancel pending task questions without committing reserved domain answers.
/// The caller owns the task-deletion transaction and execution cleanup.
pub(crate) fn cancel_task_db(db: &Connection, task: Uuid, reason: &str) -> Result<()> {
    let task = task.to_string();
    cancel_matching(db, "task_id=?1", &[&task], reason)?;
    db.execute(
        "UPDATE shared_questions SET proposal_json=NULL WHERE task_id=?1 AND status='cancelled'",
        [&task],
    )?;
    db.execute("DELETE FROM question_bindings WHERE task_id=?1", [&task])?;
    Ok(())
}

/// Trusted executor-only association; no HTTP caller supplies project/task authority.
pub(crate) fn bind_session(path: &Path, session_id: &str, task: &Task) -> Result<()> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    expire(&tx)?;
    let raw: String = tx.query_row("SELECT snapshot FROM question_sessions WHERE session_id=?1 AND active=1", [session_id], |r| r.get(0)).optional()?.ok_or_else(|| conflict("The selected OMP session is not enrolled in shared questions; start or resume it with the Trackr extension"))?;
    bind_session_db(&tx, &serde_json::from_str(&raw)?, task)?;
    tx.commit()?;
    Ok(())
}
pub(crate) fn bind_session_file(path: &Path, session_file: &str, task: &Task) -> Result<bool> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    expire(&tx)?;
    let matches = tx.prepare("SELECT snapshot FROM question_sessions WHERE active=1 AND json_extract(snapshot,'$.session_file')=?1 LIMIT 2")?
        .query_map([session_file], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if matches.is_empty() {
        tx.commit()?;
        return Ok(false);
    }
    if matches.len() > 1 {
        return Err(conflict(
            "More than one live OMP instance claims this conversation; no session was restarted or selected",
        ));
    }
    bind_session_db(&tx, &serde_json::from_str(&matches[0])?, task)?;
    tx.commit()?;
    Ok(true)
}
fn bind_session_db(db: &Connection, session: &QuestionSession, task: &Task) -> Result<()> {
    crate::store::require_managed_task(task).map_err(|error| conflict(error.to_string()))?;
    let project = crate::project_binding::require_ready_db(db, task.project_id)
        .map_err(|error| conflict(error.to_string()))?;
    if task.space_id != project.workspace_binding.workspace_id {
        return Err(conflict(
            "Session target does not belong to the project workspace",
        ));
    }
    let configured = project
        .workspace_binding
        .cwd
        .as_deref()
        .ok_or_else(|| conflict("Project cwd is unavailable"))?;
    let configured = std::fs::canonicalize(configured)
        .map_err(|_| conflict("Configured project cwd is unavailable"))?;
    let actual = std::fs::canonicalize(&session.cwd)
        .map_err(|_| conflict("OMP session cwd cannot be verified"))?;
    if actual != configured {
        return Err(conflict(
            "OMP session cwd differs from the configured project cwd; no task was attached",
        ));
    }
    let previous: Option<String> = db
        .query_row(
            "SELECT task_id FROM question_bindings WHERE session_id=?1",
            [&session.session_id],
            |r| r.get(0),
        )
        .optional()?;
    if previous
        .as_deref()
        .is_some_and(|id| id != task.id.to_string())
    {
        return Err(conflict(
            "OMP session is already bound to another active task",
        ));
    }
    db.execute("INSERT INTO question_bindings VALUES(?1,?2,?3,?4,(SELECT COALESCE(MAX(rowid),0)+1 FROM shared_questions)) ON CONFLICT(session_id) DO UPDATE SET instance_id=excluded.instance_id,project_id=excluded.project_id,task_id=excluded.task_id", params![session.session_id, session.instance_id.to_string(), task.project_id.to_string(), task.id.to_string()])?;
    db.execute("UPDATE project_session_provenance SET session_id=?2,instance_id=?3 WHERE project_id=?1 AND task_id=?4",
        params![task.project_id.to_string(),session.session_id,session.instance_id.to_string(),task.id.to_string()])?;
    Ok(())
}
pub(crate) fn unbind_task(path: &Path, task: Uuid) -> Result<()> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    cancel_matching(
        &tx,
        "task_id=?1 AND instance_id IS NOT NULL",
        &[&task.to_string()],
        "Trackr task execution ended",
    )?;
    tx.execute(
        "DELETE FROM question_bindings WHERE task_id=?1",
        [task.to_string()],
    )?;
    tx.commit()?;
    Ok(())
}
pub(crate) fn task_questions(path: &Path, task: Uuid) -> Result<Vec<Question>> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    expire(&tx)?;
    let rows = tx.prepare("SELECT q.snapshot FROM shared_questions q JOIN question_bindings b ON q.instance_id=b.instance_id AND q.task_id=b.task_id WHERE q.task_id=?1 AND q.rowid>=b.first_question_row ORDER BY q.rowid")?.query_map([task.to_string()], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
    let questions = rows
        .into_iter()
        .map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .collect();
    tx.commit()?;
    questions
}

pub(crate) fn bound_task(path: &Path, id: Uuid) -> Result<Option<Uuid>> {
    let value: Option<String> = connect(path)?
        .query_row(
            "SELECT task_id FROM shared_questions WHERE id=?1",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    value
        .map(|value| Uuid::parse_str(&value).map_err(|_| invalid("corrupt question task identity")))
        .transpose()
}

pub(crate) fn release_reservation(path: &Path, id: Uuid) -> Result<()> {
    connect(path)?.execute(
        "UPDATE shared_questions SET proposal_json=NULL WHERE id=?1 AND status='pending'",
        [id.to_string()],
    )?;
    Ok(())
}

pub(crate) fn reservations(path: &Path, project: Uuid) -> Result<Vec<(Uuid, QuestionAnswer)>> {
    refresh(path)?;
    let db = connect(path)?;
    let rows = db.prepare("SELECT id,proposal_json FROM shared_questions WHERE project_id=?1 AND status='pending' AND proposal_json IS NOT NULL")?
        .query_map([project.to_string()], |r| Ok((r.get::<_, String>(0)?,r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(id, answer)| {
            Ok((
                Uuid::parse_str(&id).map_err(|_| invalid("corrupt question ID"))?,
                serde_json::from_str(&answer)?,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn fixture() -> (tempfile::TempDir, std::path::PathBuf, QuestionSession) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("questions.sqlite3");
        store::test_initialize(&path).unwrap();
        let session = register_session(
            &path,
            QuestionSessionInput {
                session_id: "native-session".into(),
                instance_id: Uuid::new_v4(),
                title: "Unassociated review".into(),
                cwd: directory.path().to_string_lossy().into_owned(),
                session_file: None,
            },
        )
        .unwrap();
        (directory, path, session)
    }

    #[test]
    fn session_heartbeat_commits_while_a_reader_keeps_its_snapshot() {
        let (_directory, path, session) = fixture();
        let pending = ask(&path, &session, "pending-during-heartbeat");
        let mut reader = connect(&path).unwrap();
        let snapshot = reader.transaction().unwrap();
        let previous = session_db(&snapshot, session.instance_id).unwrap();

        let refreshed = register_session(
            &path,
            QuestionSessionInput {
                session_id: session.session_id,
                instance_id: session.instance_id,
                title: "Updated display title".into(),
                cwd: session.cwd,
                session_file: session.session_file,
            },
        )
        .unwrap();

        assert_eq!(refreshed.instance_id, previous.instance_id);
        assert_eq!(
            session_db(&snapshot, previous.instance_id).unwrap().title,
            previous.title
        );
        snapshot.rollback().unwrap();
        assert_eq!(
            session_db(&reader, previous.instance_id).unwrap().title,
            refreshed.title
        );
        assert_eq!(
            get(&path, pending.id).unwrap().status,
            QuestionStatus::Pending
        );
    }
    fn ask(path: &Path, session: &QuestionSession, call: &str) -> Question {
        publish(
            path,
            PublishQuestion {
                instance_id: session.instance_id,
                tool_call_id: call.into(),
                intent: "Review\nexactly".into(),
                questions: vec![AskQuestion {
                    id: "release".into(),
                    question: "Release\nnow?".into(),
                    options: vec![AskOption {
                        label: "Original\nlabel".into(),
                        description: Some("Description".into()),
                        preview: Some("Preview\nbody".into()),
                    }],
                    header: Some("Release".into()),
                    multi: false,
                    allow_custom_input: true,
                    recommended: Some(0),
                }],
            },
        )
        .unwrap()
    }
    fn answer(text: &str) -> QuestionAnswer {
        QuestionAnswer::Submit {
            results: vec![AskResult {
                id: "release".into(),
                selected_options: vec![],
                custom_input: Some(text.into()),
                note: Some("Exact\nnote".into()),
                timed_out: None,
            }],
        }
    }
    #[test]
    fn afk_blocks_new_ask_without_consuming_call_identity_or_answering_existing_question() {
        let (_directory, path, session) = fixture();
        let existing = ask(&path, &session, "before-afk");
        crate::presence::set(
            &path,
            crate::types::UserPresence {
                mode: crate::types::UserMode::Afk,
            },
        )
        .unwrap();
        let input = PublishQuestion {
            instance_id: session.instance_id,
            tool_call_id: "during-afk".into(),
            intent: existing.intent.clone(),
            questions: existing.questions.clone(),
        };
        assert!(matches!(
            publish(&path, input.clone()),
            Err(WorkflowError::Conflict(_))
        ));
        assert_eq!(get(&path, existing.id).unwrap(), existing);
        crate::presence::set(
            &path,
            crate::types::UserPresence {
                mode: crate::types::UserMode::Active,
            },
        )
        .unwrap();
        let question = publish(&path, input).unwrap();
        assert_eq!(question.status, QuestionStatus::Pending);
        assert!(question.answer.is_none());
    }

    #[test]
    fn concurrent_answers_have_one_durable_winner_and_identical_replay() {
        let (_directory, path, session) = fixture();
        let q = ask(&path, &session, "call-1");
        assert_eq!(ask(&path, &session, "call-1").id, q.id);
        let barrier = Arc::new(Barrier::new(3));
        let handles: Vec<_> = ["first\nanswer", "second\nanswer"]
            .into_iter()
            .map(|text| {
                let path = path.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    reserve(&path, q.id, &answer(text))
                })
            })
            .collect();
        barrier.wait();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let persisted = get(&path, q.id).unwrap();
        assert_eq!(persisted.status, QuestionStatus::Answered);
        assert_eq!(
            reserve(&path, q.id, persisted.answer.as_ref().unwrap()).unwrap(),
            persisted
        );
        assert!(
            cancel(
                &path,
                q.id,
                CancelQuestion {
                    instance_id: session.instance_id,
                    reason: "late abort".into()
                }
            )
            .is_err()
        );
        assert!(list(&path).unwrap().questions.is_empty());
    }
    #[test]
    fn expired_instances_cannot_revive_or_answer_another_instances_question() {
        let (_directory, path, session) = fixture();
        let q = ask(&path, &session, "old-call");
        connect(&path)
            .unwrap()
            .execute("UPDATE question_sessions SET heartbeat_ms=0", [])
            .unwrap();
        assert_eq!(get(&path, q.id).unwrap().status, QuestionStatus::Cancelled);
        assert!(reserve(&path, q.id, &answer("late")).is_err());
        assert!(
            register_session(
                &path,
                QuestionSessionInput {
                    session_id: session.session_id.clone(),
                    instance_id: session.instance_id,
                    title: session.title.clone(),
                    cwd: session.cwd.clone(),
                    session_file: None,
                }
            )
            .is_err()
        );
        let replacement = register_session(
            &path,
            QuestionSessionInput {
                session_id: session.session_id,
                instance_id: Uuid::new_v4(),
                title: session.title,
                cwd: session.cwd,
                session_file: None,
            },
        )
        .unwrap();
        let fresh = ask(&path, &replacement, "fresh-call");
        assert!(
            cancel(
                &path,
                fresh.id,
                CancelQuestion {
                    instance_id: session.instance_id,
                    reason: "stale abort".into()
                }
            )
            .is_err()
        );
        assert_eq!(
            get(&path, fresh.id).unwrap().status,
            QuestionStatus::Pending
        );
    }
    #[test]
    fn human_receipt_and_question_commit_together_and_retry_has_a_new_attempt() {
        let (_directory, path, _session) = fixture();
        let task = store::create(
            &path,
            serde_json::from_value(serde_json::json!({
                "title":"Literal human work", "task_kind":"prompt_user_to_complete_task"
            }))
            .unwrap(),
        )
        .unwrap();
        let admitted = store::claim_task(&path, false).unwrap().unwrap();
        let old = list(&path).unwrap().questions.into_iter().find(|q| matches!(q.source, QuestionSource::PromptUserToCompleteTask { task_id, .. } if task_id == task.id)).unwrap();
        let receipt = QuestionAnswer::PromptUserToCompleteTask {
            outcome: HumanOutcome::CannotComplete,
            response: Some("line1\nline2".into()),
        };
        reserve(&path, old.id, &receipt).unwrap();
        assert_eq!(get(&path, old.id).unwrap().status, QuestionStatus::Pending);
        store::retry_execution(
            &path,
            task.id,
            admitted.execution_attempt.unwrap(),
            "cannot complete",
        )
        .unwrap();
        assert_eq!(get(&path, old.id).unwrap().answer, Some(receipt.clone()));
        store::claim_task(&path, true).unwrap();
        let fresh = list(&path).unwrap().questions.into_iter().find(|q| matches!(q.source, QuestionSource::PromptUserToCompleteTask { task_id, .. } if task_id == task.id)).unwrap();
        assert_ne!(old.id, fresh.id);
        assert_ne!(old.source, fresh.source);
        assert_eq!(
            reserve(&path, old.id, &receipt).unwrap().status,
            QuestionStatus::Answered
        );
        assert_eq!(
            get(&path, fresh.id).unwrap().status,
            QuestionStatus::Pending
        );
        assert!(
            reserve(
                &path,
                old.id,
                &QuestionAnswer::PromptUserToCompleteTask {
                    outcome: HumanOutcome::Finished,
                    response: None
                }
            )
            .is_err()
        );
    }
    #[test]
    fn custom_answers_require_capability_and_single_select_excludes_options() {
        let (_directory, path, session) = fixture();
        let mut q = ask(&path, &session, "custom-capability");
        q.questions[0].allow_custom_input = false;
        assert!(matches!(
            answer("unsupported").validate(&q),
            Err(WorkflowError::Validation(_))
        ));
        let mut mixed = answer("additional answer");
        if let QuestionAnswer::Submit { results } = &mut mixed {
            results[0].selected_options = vec![q.questions[0].options[0].label.clone()];
        }
        q.questions[0].allow_custom_input = true;
        assert!(mixed.validate(&q).is_err());
        q.questions[0].multi = true;
        mixed.validate(&q).unwrap();

        let mut payload = serde_json::to_value(&q.questions[0]).unwrap();
        payload
            .as_object_mut()
            .unwrap()
            .remove("allow_custom_input");
        assert!(serde_json::from_value::<AskQuestion>(payload).is_err());
    }

    #[test]
    fn initialization_migrates_legacy_capabilities_without_changing_question_history() {
        let db = Connection::open_in_memory().unwrap();
        initialize(&db).unwrap();
        let sources = [
            (
                QuestionSource::Omp {
                    session_id: "legacy".into(),
                    tool_call_id: "call".into(),
                },
                vec![display_question(
                    "choice",
                    "Exact\nprompt".into(),
                    vec!["Other".into()],
                    true,
                )],
            ),
            (
                QuestionSource::PromptUserToCompleteTask {
                    task_id: Uuid::new_v4(),
                    attempt_id: Uuid::new_v4(),
                },
                vec![
                    display_question("outcome", "Finish?".into(), vec!["Finished".into()], false),
                    display_question("response", "Explain".into(), vec![], true),
                ],
            ),
            (
                QuestionSource::Routing {
                    decision_id: Uuid::new_v4(),
                },
                vec![display_question(
                    "choice",
                    "Route?".into(),
                    vec!["Other".into()],
                    false,
                )],
            ),
            (
                QuestionSource::Manual {
                    run_id: Uuid::new_v4(),
                    attempt_id: Uuid::new_v4(),
                },
                vec![
                    display_question("output", "JSON".into(), vec![], true),
                    display_question("error", "Error".into(), vec![], true),
                ],
            ),
        ];
        let mut expected = Vec::new();
        for (source, questions) in sources {
            let q = pending(Uuid::new_v4(), source, "Legacy".into(), questions);
            insert(&db, q.clone(), None, None).unwrap();
            let mut legacy = serde_json::to_value(&q).unwrap();
            for question in legacy["questions"].as_array_mut().unwrap() {
                question
                    .as_object_mut()
                    .unwrap()
                    .remove("allow_custom_input");
            }
            db.execute(
                "UPDATE shared_questions SET snapshot=?2 WHERE id=?1",
                params![q.id.to_string(), encoded(&legacy).unwrap()],
            )
            .unwrap();
            expected.push(q);
        }
        initialize(&db).unwrap();
        for q in &expected {
            assert_eq!(load_db(&db, q.id).unwrap(), *q);
        }
        // An explicitly disabled OMP capability is not a legacy row and must
        // survive subsequent startup migrations.
        expected[0].questions[0].allow_custom_input = false;
        persist(&db, &expected[0]).unwrap();
        initialize(&db).unwrap();
        assert_eq!(load_db(&db, expected[0].id).unwrap(), expected[0]);
    }

    #[test]
    fn native_empty_selection_and_required_manual_null_follow_native_contract() {
        let (_directory, path, session) = fixture();
        let mut q = ask(&path, &session, "empty-selection");
        let empty = QuestionAnswer::Submit {
            results: vec![AskResult {
                id: "release".into(),
                selected_options: vec![],
                custom_input: None,
                note: Some("note alone".into()),
                timed_out: None,
            }],
        };
        assert!(empty.validate(&q).is_err());
        q.questions[0].multi = true;
        empty.validate(&q).unwrap();
        assert!(
            serde_json::from_value::<QuestionAnswer>(
                serde_json::json!({"kind":"manual","error":null})
            )
            .is_err()
        );
        assert!(matches!(
            serde_json::from_value::<QuestionAnswer>(
                serde_json::json!({"kind":"manual","output":null,"error":null})
            )
            .unwrap(),
            QuestionAnswer::Manual {
                output: Value::Null,
                ..
            }
        ));
    }
}

#[cfg(test)]
mod project_authority_tests {
    use super::*;

    #[test]
    fn session_from_another_cwd_cannot_receive_project_authority() {
        let directory = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let path = directory.path().join("cwd.sqlite3");
        store::test_initialize(&path).unwrap();
        let task = store::create(
            &path,
            serde_json::from_value(serde_json::json!({"title":"Project task"})).unwrap(),
        )
        .unwrap();
        let file = other
            .path()
            .join("session.jsonl")
            .to_string_lossy()
            .into_owned();
        let session = register_session(
            &path,
            QuestionSessionInput {
                session_id: "foreign-cwd".into(),
                instance_id: Uuid::new_v4(),
                title: "Independent".into(),
                cwd: other.path().to_string_lossy().into_owned(),
                session_file: Some(file.clone()),
            },
        )
        .unwrap();
        assert!(matches!(
            bind_session_file(&path, &file, &task),
            Err(WorkflowError::Conflict(_))
        ));
        let question = publish(
            &path,
            PublishQuestion {
                instance_id: session.instance_id,
                tool_call_id: "independent".into(),
                intent: "Independent question".into(),
                questions: vec![display_question("text", "Continue?".into(), vec![], true)],
            },
        )
        .unwrap();
        assert_eq!(question.project_id, None);
    }

    #[test]
    fn exact_enrolled_file_binds_before_creation_and_ambiguous_identity_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fresh-session.sqlite3");
        store::test_initialize(&path).unwrap();
        let project = store::test_create_project(&path, "Dialog".into()).unwrap();
        let task = store::create_in(
            &path,
            project.id,
            serde_json::from_value(serde_json::json!({
                "title":"Human wait","task_kind":"prompt_user_to_complete_task"
            }))
            .unwrap(),
        )
        .unwrap();
        store::claim_task_in(&path, project.id, false).unwrap();
        let session_file = directory
            .path()
            .join("not-created-yet.jsonl")
            .to_string_lossy()
            .into_owned();
        let input = QuestionSessionInput {
            session_id: "fresh-session".into(),
            instance_id: Uuid::new_v4(),
            title: "Fresh".into(),
            cwd: directory.path().to_string_lossy().into_owned(),
            session_file: Some(session_file.clone()),
        };
        let session = register_session(&path, input.clone()).unwrap();
        let publish_input = |instance, call: &str| PublishQuestion {
            instance_id: instance,
            tool_call_id: call.into(),
            intent: "Ask".into(),
            questions: vec![display_question("text", "Original".into(), vec![], true)],
        };
        let mut rebound = input.clone();
        rebound.session_file = Some(
            directory
                .path()
                .join("other.jsonl")
                .to_string_lossy()
                .into_owned(),
        );
        assert!(register_session(&path, rebound).is_err());
        assert!(!bind_session_file(&path, &format!("{session_file}.other"), &task).unwrap());
        assert_eq!(
            publish(&path, publish_input(session.instance_id, "before-bind"))
                .unwrap()
                .project_id,
            None
        );
        assert!(!Path::new(&session_file).exists());
        assert!(bind_session_file(&path, &session_file, &task).unwrap());
        assert_eq!(
            publish(&path, publish_input(session.instance_id, "after-bind"))
                .unwrap()
                .project_id,
            Some(project.id)
        );
        let mut duplicate_file = input;
        duplicate_file.session_id = "another-session".into();
        duplicate_file.instance_id = Uuid::new_v4();
        let duplicate = register_session(&path, duplicate_file).unwrap();
        assert!(bind_session_file(&path, &session_file, &task).is_err());
        assert_eq!(
            publish(&path, publish_input(duplicate.instance_id, "unbound"))
                .unwrap()
                .project_id,
            None
        );
    }

    #[test]
    fn deleting_project_removes_its_authority_but_preserves_unassociated_session() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("project-questions.sqlite3");
        store::test_initialize(&path).unwrap();
        let project = store::test_create_project(&path, "Disposable".into()).unwrap();
        let session = register_session(
            &path,
            QuestionSessionInput {
                session_id: "external-session".into(),
                instance_id: Uuid::new_v4(),
                title: "Independent native session".into(),
                cwd: directory.path().to_string_lossy().into_owned(),
                session_file: None,
            },
        )
        .unwrap();
        let publish_input = |call: &str| PublishQuestion {
            instance_id: session.instance_id,
            tool_call_id: call.into(),
            intent: "Ask".into(),
            questions: vec![display_question(
                "text",
                "Literal question".into(),
                vec![],
                true,
            )],
        };
        let global = publish(&path, publish_input("unassociated")).unwrap();
        let task = store::create_in(
            &path,
            project.id,
            serde_json::from_value(serde_json::json!({
                "title":"Project human wait","task_kind":"prompt_user_to_complete_task"
            }))
            .unwrap(),
        )
        .unwrap();
        store::claim_task_in(&path, project.id, false).unwrap();
        bind_session(&path, &session.session_id, &task).unwrap();
        let bound = publish(&path, publish_input("bound")).unwrap();
        assert_eq!(bound.project_id, Some(project.id));
        store::delete_project(&path, project.id).unwrap();
        assert!(matches!(get(&path, bound.id), Err(WorkflowError::NotFound)));
        assert_eq!(
            get(&path, global.id).unwrap().status,
            QuestionStatus::Pending
        );
        assert!(publish(&path, publish_input("bound")).is_err());
        let after = publish(&path, publish_input("after-delete")).unwrap();
        assert_eq!(after.project_id, None);
        assert_eq!(
            list(&path)
                .unwrap()
                .questions
                .iter()
                .map(|q| q.id)
                .collect::<HashSet<_>>(),
            HashSet::from([global.id, after.id])
        );
    }
}
