use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::{
    queue::{Cancellation, ExecutionResult},
    types::{AgenticLoopPattern, CreateTask, ExecutionState, Status, Task, TaskConfig, TaskKind},
};

pub const MAX_JSON_BYTES: usize = 64 * 1024;
pub const MAX_CONTEXT_BYTES: usize = 256 * 1024;
/// Authored definitions carry both native display content and exact execution instructions.
pub const MAX_DEFINITION_BYTES: usize = 1024 * 1024;
pub const MAX_HISTORY_BYTES: usize = 9 * 1024 * 1024;
pub const MAX_EVENTS: usize = 16_384;

#[derive(Debug, thiserror::Error)]
pub enum WorkflowError {
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    Conflict(String),
    #[error("workflow or run not found")]
    NotFound,
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
type Result<T, E = WorkflowError> = std::result::Result<T, E>;
fn invalid(message: impl Into<String>) -> WorkflowError {
    WorkflowError::Validation(message.into())
}
fn conflict(message: impl Into<String>) -> WorkflowError {
    WorkflowError::Conflict(message.into())
}
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct WorkflowDefinition {
    pub name: String,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub loops: Vec<LoopRegion>,
    pub max_steps: u64,
    pub time_limit_seconds: u64,
    pub metadata: Value,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Node {
    pub id: String,
    pub title: String,
    pub operation: Operation,
    pub metadata: Value,
}

impl Node {
    pub(crate) fn human_checkpoint(&self) -> bool {
        match self.operation {
            Operation::Manual { .. } => true,
            Operation::ConnectionGate { .. } => {
                // The compiler pins the serialized Connection revision on the gate.
                let configuration = &self.metadata["connection"]["configuration"];
                match configuration["kind"].as_str() {
                    Some("human") => true,
                    Some("composite") => configuration["composition"]["conditions"]
                        .as_array()
                        .is_some_and(|conditions| conditions.iter().any(|c| c["kind"] == "human")),
                    _ => false,
                }
            }
            _ => false,
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum Operation {
    Value {
        value: Value,
    },
    Command {
        program: String,
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "openapi", schemars(skip_deserializing))]
        cwd: Option<String>,
        timeout_seconds: u64,
    },
    Manual {
        prompt: String,
    },
    Task {
        task: CreateTask,
    },
    ConnectionGate {
        connection_id: Uuid,
        revision: u64,
        source_node: String,
    },
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Edge {
    pub id: String,
    pub sources: Vec<String>,
    pub target: String,
    pub join: Join,
    pub condition: Option<Condition>,
    pub loop_back: bool,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum Join {
    All,
    Any,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Condition {
    pub node: String,
    pub pointer: String,
    pub equals: Value,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct LoopRegion {
    pub id: String,
    pub edge_id: String,
    pub nodes: Vec<String>,
    pub max_iterations: u64,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct RevisionInput {
    pub expected_revision: u64,
    pub definition: WorkflowDefinition,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct StartInput {
    pub inputs: Value,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Control {
    pub action: Action,
    pub node_id: Option<String>,
    pub evidence: Option<String>,
    pub revision: Option<u64>,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum Action {
    Resume,
    Pause,
    Step,
    Cancel,
    Retry,
    Invalidate,
    Revise,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Completion {
    pub attempt_id: Uuid,
    pub output: Value,
    pub error: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Workflow {
    pub id: Uuid,
    pub revision: u64,
    pub definition: WorkflowDefinition,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct WorkflowRun {
    pub id: Uuid,
    pub workflow_id: Uuid,
    pub revision: u64,
    pub definition: WorkflowDefinition,
    pub status: String,
    pub paused: bool,
    pub inputs: Value,
    pub nodes: Vec<NodeState>,
    pub attempts: Vec<Attempt>,
    pub events: Vec<Event>,
    pub loop_iterations: BTreeMap<String, u64>,
    pub error: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub started_at_ms: Option<u64>,
    #[serde(default)]
    pub usage_wait_ms: u64,
    #[serde(default)]
    pub usage_wait_started_at_ms: Option<u64>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NodeState {
    pub id: String,
    pub status: String,
    pub visit: u64,
    pub output: Option<Value>,
    pub attempt_id: Option<Uuid>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Attempt {
    pub id: Uuid,
    pub node_id: String,
    pub visit: u64,
    pub revision: u64,
    pub status: String,
    pub output: Option<Value>,
    pub error: Option<String>,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub completion: Option<Completion>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Event {
    pub sequence: u64,
    pub kind: String,
    pub node_id: Option<String>,
    pub detail: Value,
}

fn text(value: &str, maximum: usize, label: &str) -> Result<()> {
    if value.trim().is_empty() || value.len() > maximum || value.contains('\0') {
        return Err(invalid(format!(
            "{label} must be nonempty, NUL-free, at most {maximum} bytes"
        )));
    }
    Ok(())
}
pub fn bounded_json(value: &Value, label: &str) -> Result<()> {
    if serde_json::to_vec(value)?.len() > MAX_JSON_BYTES {
        return Err(invalid(format!(
            "{label} exceeds {MAX_JSON_BYTES} JSON bytes"
        )));
    }
    Ok(())
}

fn history_reserve(definition: &WorkflowDefinition) -> (usize, usize) {
    // Include JSON escaping, maximum-width visit/sequence counters and UUIDs.
    let string_bytes = |value: &str| {
        2 + value
            .bytes()
            .map(|byte| match byte {
                b'"' | b'\\' => 2,
                0..=31 => 6,
                _ => 1,
            })
            .sum::<usize>()
    };
    // Bounded output in node, attempt and manual receipt; errors, claim/terminal
    // events and scalar state changes. Graph provenance is additional, not fixed.
    let mut bytes = 4 * MAX_CONTEXT_BYTES;
    let mut events = 16;
    let mut node_ids = 0;
    let mut largest_node_id = 0;
    for node in &definition.nodes {
        let id_bytes = string_bytes(&node.id);
        node_ids += id_bytes + 1;
        largest_node_id = largest_node_id.max(id_bytes);
        bytes += 256 + id_bytes;
        events += 1;
    }
    for edge in &definition.edges {
        let event_bytes = 256
            + string_bytes(&edge.id)
            + string_bytes(&edge.target)
            + edge
                .sources
                .iter()
                .map(|source| 100 + string_bytes(source))
                .sum::<usize>();
        // During one settlement, an any-source false predicate can acquire a
        // skipped source, recording both condition_false and source_skipped.
        let decisions = if edge.join == Join::Any && edge.condition.is_some() {
            2
        } else {
            1
        };
        bytes += decisions * event_bytes;
        events += decisions;
    }
    for region in &definition.loops {
        // Each selected back edge records its iteration and resets at most all
        // nodes, including descendants outside the region. Edge record is above.
        bytes += 512
            + string_bytes(&region.id)
            + string_bytes(&region.edge_id)
            + largest_node_id
            + node_ids;
        events += 2;
    }
    (bytes, events)
}

fn descendants(definition: &WorkflowDefinition, roots: &BTreeSet<String>) -> BTreeSet<String> {
    let mut found = roots.clone();
    loop {
        let count = found.len();
        for edge in definition.edges.iter().filter(|edge| !edge.loop_back) {
            if edge.sources.iter().any(|source| found.contains(source)) {
                found.insert(edge.target.clone());
            }
        }
        if found.len() == count {
            return found;
        }
    }
}
impl WorkflowDefinition {
    pub fn validate(&self) -> Result<()> {
        text(&self.name, 200, "name")?;
        if self.nodes.is_empty()
            || self.nodes.len() > 128
            || self.edges.len() > 512
            || self.loops.len() > 32
        {
            return Err(invalid(
                "definitions require 1..128 nodes, at most 512 edges and 32 loops",
            ));
        }
        if !(1..=1024).contains(&self.max_steps) || !(1..=86400).contains(&self.time_limit_seconds)
        {
            return Err(invalid(
                "max_steps must be 1..1024 and time_limit_seconds 1..86400",
            ));
        }
        if crate::types::serialized_json_size(self)? > MAX_DEFINITION_BYTES {
            return Err(invalid("definition exceeds 1048576 JSON bytes"));
        }
        let mut ids = BTreeSet::new();
        let mut connections = Vec::new();
        for node in &self.nodes {
            text(&node.id, 128, "node ID")?;
            text(&node.title, 200, "node title")?;
            if !ids.insert(node.id.clone()) {
                return Err(invalid("duplicate node ID"));
            }
            bounded_json(&node.metadata, "node metadata")?;
            match &node.operation {
                Operation::ConnectionGate {
                    connection_id,
                    revision,
                    source_node,
                } => {
                    if *revision == 0
                        || !self
                            .nodes
                            .iter()
                            .any(|n| n.id == *source_node && n.id != node.id)
                    {
                        return Err(invalid(
                            "connection gate requires an existing distinct source and positive revision",
                        ));
                    }
                    let snapshot: crate::routing::Connection = serde_json::from_value(
                        node.metadata["connection"].clone(),
                    )
                    .map_err(|_| {
                        invalid(
                            "connection gate requires its immutable approved connection snapshot",
                        )
                    })?;
                    if snapshot.id != *connection_id || snapshot.revision != *revision {
                        return Err(invalid("connection gate snapshot identity mismatch"));
                    }
                    if !matches!(&snapshot.configuration.source,crate::routing::BoardRef::Node{node_id,..} if node_id==source_node)
                    {
                        return Err(invalid(
                            "connection gate logical source differs from its pinned configuration",
                        ));
                    }
                    snapshot.configuration.validate()?;
                    if matches!(
                        snapshot.configuration.kind,
                        crate::routing::Kind::PreCoded | crate::routing::Kind::LinkedCode
                    ) && snapshot.code.as_deref().is_none_or(|code| {
                        snapshot.code_sha256.as_deref() != Some(&crate::routing::code_digest(code))
                    }) {
                        return Err(invalid("connection gate approved code digest mismatch"));
                    }
                    if snapshot.configuration.kind == crate::routing::Kind::LinkedCode {
                        let contract = snapshot
                            .configuration
                            .code
                            .as_ref()
                            .expect("validated linked contract");
                        if contract.file.as_ref().map(|file| file.sha256.as_str())
                            != snapshot.code_sha256.as_deref()
                        {
                            return Err(invalid(
                                "connection gate linked file and snapshot digests differ",
                            ));
                        }
                        crate::routing_code::validate_file_contract(
                            contract,
                            snapshot.code.as_deref().expect("validated approved code"),
                        )?;
                    }
                    connections.push(snapshot.configuration);
                }
                Operation::Value { value } => bounded_json(value, "constant output")?,
                Operation::Manual { prompt } => text(prompt, 5000, "manual prompt")?,
                Operation::Command {
                    program,
                    args,
                    cwd,
                    timeout_seconds,
                } => {
                    text(program, 4096, "command program")?;
                    if args.len() > 128
                        || args
                            .iter()
                            .any(|arg| arg.len() > 8192 || arg.contains('\0'))
                    {
                        return Err(invalid(
                            "commands allow at most 128 NUL-free arguments of 8192 bytes each",
                        ));
                    }
                    if let Some(cwd) = cwd {
                        text(cwd, 4096, "command cwd")?;
                        if !Path::new(cwd).is_absolute() {
                            return Err(invalid("command cwd must be absolute"));
                        }
                    }
                    if !(1..=86400).contains(timeout_seconds) {
                        return Err(invalid("command timeout_seconds must be 1..86400"));
                    }
                }
                Operation::Task { task } => {
                    if task.trigger_mode != crate::types::TaskTriggerMode::Fifo {
                        return Err(invalid(
                            "workflow task operations require trigger_mode fifo",
                        ));
                    }
                    if !task.prerequisite_ids.is_empty() {
                        return Err(invalid(
                            "workflow task operations use workflow edges, not ordinary prerequisite_ids",
                        ));
                    }
                    let normalized = task
                        .clone()
                        .normalize()
                        .map_err(|e| invalid(e.to_string()))?;
                    if normalized != *task {
                        return Err(invalid(
                            "native task must already be normalized (no surrounding whitespace)",
                        ));
                    }
                    if matches!(
                        task.task_kind,
                        TaskKind::PromptUserToCompleteTask | TaskKind::AskUser
                    ) || matches!(
                        task.task_config,
                        Some(TaskConfig::AgenticLoop {
                            loop_pattern: AgenticLoopPattern::HumanCheckpoint,
                            ..
                        })
                    ) {
                        return Err(invalid(
                            "prompt user to complete task/dialog/checkpoint operations require an explicit workflow manual node",
                        ));
                    }
                }
            }
        }
        bounded_json(&self.metadata, "workflow metadata")?;
        let mut edge_ids = BTreeSet::new();
        for edge in &self.edges {
            text(&edge.id, 128, "edge ID")?;
            if !edge_ids.insert(&edge.id)
                || edge.sources.is_empty()
                || edge.sources.len() > 128
                || !ids.contains(&edge.target)
                || edge.sources.iter().any(|source| !ids.contains(source))
                || edge.sources.iter().collect::<BTreeSet<_>>().len() != edge.sources.len()
            {
                return Err(invalid(format!(
                    "edge {} has duplicate identity/sources, missing nodes or no sources",
                    edge.id
                )));
            }
            if let Some(condition) = &edge.condition {
                if !edge.sources.contains(&condition.node) {
                    return Err(invalid("condition node must be an edge source"));
                }
                if condition.pointer.len() > 1024
                    || (!condition.pointer.is_empty() && !condition.pointer.starts_with('/'))
                {
                    return Err(invalid(
                        "condition pointer must be an RFC 6901 JSON pointer of at most 1024 bytes",
                    ));
                }
                let mut chars = condition.pointer.chars();
                while let Some(c) = chars.next() {
                    if c == '~' && !matches!(chars.next(), Some('0' | '1')) {
                        return Err(invalid("invalid JSON pointer escape"));
                    }
                }
                bounded_json(&condition.equals, "condition comparison")?;
            }
        }
        crate::routing::validate_workflow_degrees(self, &connections)?;
        let mut remaining = ids.clone();
        while !remaining.is_empty() {
            let roots: Vec<_> = remaining
                .iter()
                .filter(|id| {
                    !self
                        .edges
                        .iter()
                        .filter(|e| !e.loop_back && e.target == **id)
                        .any(|e| e.sources.iter().any(|s| remaining.contains(s)))
                })
                .cloned()
                .collect();
            if roots.is_empty() {
                return Err(invalid(
                    "forward edges must be acyclic; declare bounded loop-back edges separately",
                ));
            }
            for id in roots {
                remaining.remove(&id);
            }
        }
        let mut loop_ids = BTreeSet::new();
        let mut loop_edges = BTreeSet::new();
        let mut all_regions = BTreeSet::new();
        for region in &self.loops {
            text(&region.id, 128, "loop ID")?;
            if !loop_ids.insert(&region.id)
                || !loop_edges.insert(&region.edge_id)
                || !(1..=1024).contains(&region.max_iterations)
            {
                return Err(invalid(
                    "loop IDs/edges must be unique; max_iterations must be 1..1024 (including first visit)",
                ));
            }
            let edge = self
                .edges
                .iter()
                .find(|e| e.id == region.edge_id && e.loop_back)
                .ok_or_else(|| invalid("loop region must name a loop-back edge"))?;
            if edge.sources.len() != 1 || edge.condition.is_none() {
                return Err(invalid(
                    "loop-back requires one source and an explicit condition",
                ));
            }
            let members: BTreeSet<_> = region.nodes.iter().cloned().collect();
            if members.len() != region.nodes.len()
                || !members.contains(&edge.target)
                || !members.contains(&edge.sources[0])
                || members.iter().any(|id| !ids.contains(id))
                || members.iter().any(|id| {
                    all_regions.contains(id)
                        && !self
                            .loops
                            .iter()
                            .filter(|r| loop_edges.contains(&r.edge_id) && r.id != region.id)
                            .all(|r| {
                                let prior = self.edges.iter().find(|e| e.id == r.edge_id).unwrap();
                                !r.nodes.contains(id)
                                    || (prior.sources == edge.sources
                                        && self.nodes.iter().any(|n| {
                                            n.id == edge.sources[0]
                                                && matches!(
                                                    n.operation,
                                                    Operation::ConnectionGate { .. }
                                                )
                                        }))
                            })
                })
            {
                return Err(invalid(
                    "loop regions must contain entry/tail and existing unique nodes; overlap is allowed only for choices of one connection gate",
                ));
            }
            all_regions.extend(members.iter().cloned());
            let reachable = descendants(self, &BTreeSet::from([edge.target.clone()]));
            for member in &members {
                if !reachable.contains(member)
                    || !descendants(self, &BTreeSet::from([member.clone()]))
                        .contains(&edge.sources[0])
                {
                    return Err(invalid(
                        "each loop member must be on a forward path from entry to tail",
                    ));
                }
                let incoming: Vec<_> = self
                    .edges
                    .iter()
                    .filter(|forward| !forward.loop_back && forward.target == *member)
                    .collect();
                if incoming.len() > 1 || incoming.iter().any(|forward| forward.join != Join::All) {
                    return Err(invalid(
                        "loop region nodes require a single all-source incoming edge; alternative/any joins inside loops are ambiguous",
                    ));
                }
            }
            for forward in self.edges.iter().filter(|e| !e.loop_back) {
                for source in &forward.sources {
                    if members.contains(source)
                        && !members.contains(&forward.target)
                        && source != &edge.sources[0]
                        && !self.nodes.iter().any(|n| n.id == edge.sources[0] && matches!(&n.operation, Operation::ConnectionGate { source_node, .. } if source_node == source) && forward.sources.contains(&edge.sources[0]))
                    {
                        return Err(invalid("loop regions may exit only at their tail"));
                    }
                    if !members.contains(source)
                        && members.contains(&forward.target)
                        && forward.target != edge.target
                    {
                        return Err(invalid("loop regions may be entered only at their entry"));
                    }
                }
            }
        }
        if self
            .edges
            .iter()
            .any(|e| e.loop_back && !loop_edges.contains(&e.id))
        {
            return Err(invalid("every loop-back edge needs a bounded loop region"));
        }
        Ok(())
    }
}

pub fn initialize(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS workflow_definitions (
        id TEXT NOT NULL, revision INTEGER NOT NULL, definition TEXT NOT NULL,
        project_id TEXT NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000',
        PRIMARY KEY(id, revision));
        CREATE TABLE IF NOT EXISTS workflow_runs (
        id TEXT PRIMARY KEY NOT NULL, workflow_id TEXT NOT NULL, revision INTEGER NOT NULL,
        status TEXT NOT NULL, deadline_ms INTEGER, snapshot TEXT NOT NULL,
        project_id TEXT NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000');
        CREATE INDEX IF NOT EXISTS workflow_runs_deadline ON workflow_runs(deadline_ms);",
    )?;
    for table in ["workflow_definitions", "workflow_runs"] {
        let present = {
            let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
            statement
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?
                .iter()
                .any(|value| value == "project_id")
        };
        if !present {
            connection.execute(
                &format!(
                    "ALTER TABLE {table} ADD COLUMN project_id TEXT NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000'"
                ),
                [],
            )?;
        }
    }
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS workflow_definitions_project ON workflow_definitions(project_id);
         CREATE INDEX IF NOT EXISTS workflow_runs_project ON workflow_runs(project_id);
         CREATE INDEX IF NOT EXISTS workflow_runs_project_deadline
             ON workflow_runs(project_id,deadline_ms) WHERE deadline_ms IS NOT NULL;",
    )?;
    Ok(())
}
fn connect(path: &Path) -> Result<Connection> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}
pub fn list(path: &Path) -> Result<Vec<Workflow>> {
    list_in(path, crate::types::DEFAULT_PROJECT_ID)
}
pub fn list_in(path: &Path, project_id: Uuid) -> Result<Vec<Workflow>> {
    let connection = connect(path)?;
    let mut statement = connection.prepare("SELECT id, revision, definition FROM workflow_definitions WHERE project_id=?1 AND (id,revision) IN (SELECT id,MAX(revision) FROM workflow_definitions WHERE project_id=?1 GROUP BY id) ORDER BY rowid")?;
    let rows = statement.query_map([project_id.to_string()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, u64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    rows.map(|row| {
        let (id, revision, definition) = row?;
        Ok(Workflow {
            id: Uuid::parse_str(&id).map_err(|_| invalid("corrupt workflow identity"))?,
            revision,
            definition: serde_json::from_str(&definition)?,
        })
    })
    .collect()
}
pub fn get(path: &Path, id: Uuid, revision: Option<u64>) -> Result<Workflow> {
    get_in(path, crate::types::DEFAULT_PROJECT_ID, id, revision)
}
pub fn get_in(path: &Path, project_id: Uuid, id: Uuid, revision: Option<u64>) -> Result<Workflow> {
    get_db_in(&connect(path)?, project_id, id, revision)
}
pub(crate) fn get_db_in(
    connection: &Connection,
    project_id: Uuid,
    id: Uuid,
    revision: Option<u64>,
) -> Result<Workflow> {
    let row: Option<(u64, String)> = connection.query_row("SELECT revision,definition FROM workflow_definitions WHERE id=?1 AND project_id=?2 AND (?3 IS NULL OR revision=?3) ORDER BY revision DESC LIMIT 1", params![id.to_string(), project_id.to_string(), revision], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
    let (revision, definition) = row.ok_or(WorkflowError::NotFound)?;
    Ok(Workflow {
        id,
        revision,
        definition: serde_json::from_str(&definition)?,
    })
}
fn inherit_project(
    db: &Connection,
    project_id: Uuid,
    definition: &mut WorkflowDefinition,
) -> Result<()> {
    let project = crate::project_binding::project_db(db, project_id)
        .map_err(|error| conflict(error.to_string()))?;
    for node in &mut definition.nodes {
        match &mut node.operation {
            Operation::Task { task } => {
                task.space_id = project.workspace_binding.workspace_id.clone();
                task.space_name = project.workspace_binding.observed_name.clone();
                if task.agent_id.is_some() {
                    let mut native =
                        native_task(project_id, task.clone(), Uuid::nil(), &Value::Null);
                    crate::store::resolve_managed_agent_db(db, &mut native)
                        .map_err(|error| invalid(error.to_string()))?;
                    task.model = native.model;
                }
            }
            Operation::Command { cwd, .. } => *cwd = project.workspace_binding.cwd.clone(),
            _ => (),
        }
    }
    Ok(())
}

pub fn create(path: &Path, definition: WorkflowDefinition) -> Result<Workflow> {
    create_in(path, crate::types::DEFAULT_PROJECT_ID, definition)
}
pub fn create_in(
    path: &Path,
    project_id: Uuid,
    mut definition: WorkflowDefinition,
) -> Result<Workflow> {
    definition.validate()?;
    if definition
        .nodes
        .iter()
        .any(|n| matches!(n.operation, Operation::ConnectionGate { .. }))
    {
        return Err(invalid(
            "create the workflow first, then author connections through the Connection Menu",
        ));
    }
    let mut connection = connect(path)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    inherit_project(&tx, project_id, &mut definition)?;
    let count: u64 = tx.query_row(
        "SELECT COUNT(DISTINCT id) FROM workflow_definitions WHERE project_id=?1",
        [project_id.to_string()],
        |row| row.get(0),
    )?;
    if count >= 256 {
        return Err(conflict("at most 256 retained workflows are supported"));
    }
    let workflow = Workflow {
        id: Uuid::new_v4(),
        revision: 1,
        definition,
    };
    tx.execute(
        "INSERT INTO workflow_definitions(id,revision,definition,project_id) VALUES (?1,1,?2,?3)",
        params![
            workflow.id.to_string(),
            serde_json::to_string(&workflow.definition)?,
            project_id.to_string()
        ],
    )?;
    tx.commit()?;
    Ok(workflow)
}
pub fn revise(path: &Path, id: Uuid, input: RevisionInput) -> Result<Workflow> {
    revise_in(path, crate::types::DEFAULT_PROJECT_ID, id, input)
}
pub fn revise_in(
    path: &Path,
    project_id: Uuid,
    id: Uuid,
    mut input: RevisionInput,
) -> Result<Workflow> {
    let mut connection = connect(path)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    inherit_project(&tx, project_id, &mut input.definition)?;
    let current = get_db_in(&tx, project_id, id, None)?;
    if current.revision != input.expected_revision {
        return Err(conflict(
            "definition revision changed; reload before editing",
        ));
    }
    if current.revision >= 1024 {
        return Err(conflict(
            "at most 1024 revisions per workflow are supported",
        ));
    }
    input.definition.validate()?;
    crate::routing::protect_workflow_revision_db_in(&tx, project_id, id, &input.definition)?;
    let workflow = Workflow {
        id,
        revision: current.revision + 1,
        definition: input.definition,
    };
    tx.execute(
        "INSERT INTO workflow_definitions(id,revision,definition,project_id) VALUES (?1,?2,?3,?4)",
        params![
            id.to_string(),
            workflow.revision,
            serde_json::to_string(&workflow.definition)?,
            project_id.to_string()
        ],
    )?;
    tx.commit()?;
    Ok(workflow)
}
pub fn delete(path: &Path, id: Uuid) -> Result<()> {
    delete_in(path, crate::types::DEFAULT_PROJECT_ID, id)
}
pub fn delete_in(path: &Path, project_id: Uuid, id: Uuid) -> Result<()> {
    get_in(path, project_id, id, None)?;
    if crate::routing::list_in(path, project_id)?.iter().any(|c|matches!(c.configuration.source,crate::routing::BoardRef::Node{workflow_id,..} if workflow_id==id)) {
        return Err(conflict("delete saved connections before deleting their workflow"));
    }
    let connection = connect(path)?;
    let referenced: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM workflow_runs WHERE workflow_id=?1 AND project_id=?2)",
        params![id.to_string(), project_id.to_string()],
        |row| row.get(0),
    )?;
    if referenced {
        return Err(conflict(
            "workflow has retained run history and cannot be deleted",
        ));
    }
    connection.execute(
        "DELETE FROM workflow_definitions WHERE id=?1 AND project_id=?2",
        params![id.to_string(), project_id.to_string()],
    )?;
    Ok(())
}
pub fn list_runs(path: &Path) -> Result<Vec<WorkflowRun>> {
    list_runs_in(path, crate::types::DEFAULT_PROJECT_ID)
}
pub fn list_runs_in(path: &Path, project_id: Uuid) -> Result<Vec<WorkflowRun>> {
    let connection = connect(path)?;
    let mut statement = connection
        .prepare("SELECT snapshot FROM workflow_runs WHERE project_id=?1 ORDER BY rowid")?;
    let rows = statement.query_map([project_id.to_string()], |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}
pub fn get_run(path: &Path, id: Uuid) -> Result<WorkflowRun> {
    get_run_in(path, crate::types::DEFAULT_PROJECT_ID, id)
}
pub fn get_run_in(path: &Path, project_id: Uuid, id: Uuid) -> Result<WorkflowRun> {
    let snapshot: Option<String> = connect(path)?
        .query_row(
            "SELECT snapshot FROM workflow_runs WHERE id=?1 AND project_id=?2",
            params![id.to_string(), project_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(serde_json::from_str(
        &snapshot.ok_or(WorkflowError::NotFound)?,
    )?)
}
pub fn save_run(path: &Path, run: &WorkflowRun) -> Result<()> {
    save_run_in(path, crate::types::DEFAULT_PROJECT_ID, run)
}
pub fn save_run_in(path: &Path, project_id: Uuid, run: &WorkflowRun) -> Result<()> {
    let mut connection = connect(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    save_run_db_in(&transaction, project_id, run)?;
    transaction.commit()?;
    Ok(())
}
pub(crate) fn save_run_db_in(
    connection: &Connection,
    project_id: Uuid,
    run: &WorkflowRun,
) -> Result<()> {
    let snapshot = serde_json::to_string(run)?;
    if snapshot.len() > MAX_HISTORY_BYTES {
        return Err(conflict("workflow history exceeds 9437184 bytes"));
    }
    let deadline = run.deadline_ms();
    connection.execute(
        "INSERT INTO workflow_runs(id,workflow_id,revision,status,deadline_ms,snapshot,project_id) VALUES (?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(id) DO UPDATE SET revision=excluded.revision,status=excluded.status,deadline_ms=excluded.deadline_ms,snapshot=excluded.snapshot WHERE workflow_runs.project_id=excluded.project_id",
        params![run.id.to_string(), run.workflow_id.to_string(), run.revision, run.status, deadline, snapshot, project_id.to_string()],
    )?;
    for attempt in &run.attempts {
        if let Some(completion) = &attempt.completion {
            crate::questions::commit_source_db(
                connection,
                &crate::questions::QuestionSource::Manual {
                    run_id: run.id,
                    attempt_id: attempt.id,
                },
                &crate::questions::QuestionAnswer::Manual {
                    output: completion.output.clone(),
                    error: completion.error.clone(),
                },
            )?;
        }
    }
    Ok(())
}
pub fn require_reconciled(path: &Path) -> Result<()> {
    require_reconciled_in(path, crate::types::DEFAULT_PROJECT_ID)
}
pub fn require_reconciled_in(path: &Path, project_id: Uuid) -> Result<()> {
    let connection = connect(path)?;
    let unresolved: Option<String> = connection.query_row(
        "SELECT workflow_runs.id FROM workflow_runs, json_each(workflow_runs.snapshot, '$.nodes') AS node WHERE workflow_runs.project_id=?1 AND json_extract(node.value, '$.status')='interrupted' LIMIT 1",
        [project_id.to_string()],
        |row| row.get(0),
    ).optional()?;
    if let Some(id) = unresolved {
        return Err(conflict(format!(
            "run {id} has an interrupted attempt; reconcile external effects and retry with evidence before executing other work"
        )));
    }
    Ok(())
}
pub(crate) fn next_deadline_in(path: &Path, project_id: Uuid) -> Result<Option<u64>> {
    Ok(connect(path)?.query_row(
        "SELECT MIN(deadline_ms) FROM workflow_runs WHERE project_id=?1 AND deadline_ms IS NOT NULL",
        [project_id.to_string()],
        |row| row.get(0),
    )?)
}

pub fn expired_runs(path: &Path) -> Result<Vec<Uuid>> {
    expired_runs_in(path, crate::types::DEFAULT_PROJECT_ID)
}
pub fn expired_runs_in(path: &Path, project_id: Uuid) -> Result<Vec<Uuid>> {
    let connection = connect(path)?;
    let mut statement = connection
        .prepare("SELECT id FROM workflow_runs WHERE project_id=?1 AND deadline_ms <= ?2")?;
    let rows = statement.query_map(params![project_id.to_string(), now_ms()], |row| {
        row.get::<_, String>(0)
    })?;
    rows.map(|row| Uuid::parse_str(&row?).map_err(|_| invalid("corrupt workflow run identity")))
        .collect()
}
pub fn start(path: &Path, id: Uuid, input: StartInput) -> Result<WorkflowRun> {
    start_in(path, crate::types::DEFAULT_PROJECT_ID, id, input)
}
pub fn start_in(path: &Path, project_id: Uuid, id: Uuid, input: StartInput) -> Result<WorkflowRun> {
    bounded_json(&input.inputs, "run inputs")?;
    let workflow = get_in(path, project_id, id, None)?;
    let count: u64 = connect(path)?.query_row(
        "SELECT COUNT(*) FROM workflow_runs WHERE project_id=?1",
        [project_id.to_string()],
        |row| row.get(0),
    )?;
    if count >= 1024 {
        return Err(conflict(
            "at most 1024 retained workflow runs are supported",
        ));
    }
    let now = now_ms();
    let mut run = WorkflowRun {
        id: Uuid::new_v4(),
        workflow_id: id,
        revision: workflow.revision,
        nodes: workflow
            .definition
            .nodes
            .iter()
            .map(|node| NodeState {
                id: node.id.clone(),
                status: "pending".into(),
                visit: 1,
                output: None,
                attempt_id: None,
            })
            .collect(),
        loop_iterations: workflow
            .definition
            .loops
            .iter()
            .map(|region| (region.id.clone(), 1))
            .collect(),
        definition: workflow.definition,
        status: "paused".into(),
        paused: true,
        inputs: input.inputs,
        attempts: Vec::new(),
        events: Vec::new(),
        error: None,
        created_at_ms: now,
        updated_at_ms: now,
        started_at_ms: None,
        usage_wait_ms: 0,
        usage_wait_started_at_ms: None,
    };
    run.event("created", None, json!({"revision":run.revision}));
    save_run_in(path, project_id, &run)?;
    Ok(run)
}
pub fn recover(path: &Path) -> Result<Option<(Uuid, Uuid)>> {
    recover_in(path, crate::types::DEFAULT_PROJECT_ID)
}
pub fn recover_in(path: &Path, project_id: Uuid) -> Result<Option<(Uuid, Uuid)>> {
    let mut waiting = None;
    for mut run in list_runs_in(path, project_id)? {
        run.finish_usage_wait();
        if run.terminal() {
            continue;
        }
        let attempt = run.interrupt_unfinished(
            "Backend restarted; reconcile external effects before retrying",
        )?;
        if let Some(attempt) = attempt {
            if waiting.replace((run.id, attempt)).is_some() {
                return Err(conflict(
                    "multiple workflow waits cannot own the execution queue",
                ));
            }
        }
        run.event(
            "recovered",
            None,
            json!({"interrupted":run.status == "interrupted"}),
        );
        save_run_in(path, project_id, &run)?;
    }
    Ok(waiting)
}

#[derive(Clone, Copy, PartialEq)]
enum Decision {
    Pending,
    Enabled,
    Disabled,
}
impl WorkflowRun {
    pub fn terminal(&self) -> bool {
        matches!(self.status.as_str(), "succeeded" | "cancelled" | "failed")
    }
    pub fn deadline_ms(&self) -> Option<u64> {
        if self.terminal() || self.usage_wait_started_at_ms.is_some() {
            return None;
        }
        self.started_at_ms.map(|start| {
            start
                .saturating_add(self.definition.time_limit_seconds * 1000)
                .saturating_add(self.usage_wait_ms)
        })
    }
    pub fn expired(&self) -> bool {
        self.deadline_ms()
            .is_some_and(|deadline| now_ms() >= deadline)
    }
    pub fn begin_usage_wait(&mut self) {
        self.usage_wait_started_at_ms.get_or_insert_with(now_ms);
    }
    pub fn finish_usage_wait(&mut self) {
        if let Some(started) = self.usage_wait_started_at_ms.take() {
            self.usage_wait_ms = self
                .usage_wait_ms
                .saturating_add(now_ms().saturating_sub(started));
        }
    }
    pub fn interrupt_unfinished(&mut self, reason: &str) -> Result<Option<Uuid>> {
        let mut waiting = None;
        for attempt in &mut self.attempts {
            if attempt.finished_at_ms.is_some() {
                continue;
            }
            let node = self
                .nodes
                .iter_mut()
                .find(|node| node.attempt_id == Some(attempt.id));
            let manual = attempt.status == "waiting"
                && attempt.revision == self.revision
                && node
                    .as_ref()
                    .is_some_and(|node| node.status == "waiting" && node.visit == attempt.visit)
                && self.definition.nodes.iter().any(|node| {
                    node.id == attempt.node_id
                        && matches!(
                            node.operation,
                            Operation::Manual { .. } | Operation::ConnectionGate { .. }
                        )
                });
            if manual {
                if waiting.replace(attempt.id).is_some() {
                    return Err(conflict("multiple manual attempts cannot own one workflow"));
                }
                continue;
            }
            attempt.status = "interrupted".into();
            attempt.error = Some(reason.into());
            attempt.finished_at_ms = Some(now_ms());
            if let Some(node) = node {
                node.status = "interrupted".into();
            }
        }
        self.paused = true;
        self.status = if self.nodes.iter().any(|node| node.status == "interrupted") {
            self.error = Some(reason.into());
            "interrupted"
        } else if waiting.is_some() {
            "waiting"
        } else {
            "paused"
        }
        .into();
        Ok(waiting)
    }
    fn history_fits(&self, reserve: (usize, usize)) -> Result<bool> {
        Ok(self.events.len() + reserve.1 <= MAX_EVENTS
            && crate::types::serialized_json_size(self)? + reserve.0 <= MAX_HISTORY_BYTES)
    }
    pub fn event(&mut self, kind: &str, node: Option<&str>, detail: Value) {
        self.events.push(Event {
            sequence: self.events.len() as u64 + 1,
            kind: kind.into(),
            node_id: node.map(str::to_owned),
            detail,
        });
        self.updated_at_ms = now_ms();
    }
    fn state(&self, id: &str) -> &NodeState {
        self.nodes
            .iter()
            .find(|node| node.id == id)
            .expect("validated node")
    }
    fn edge_decision(&self, edge: &Edge) -> Result<Decision> {
        // Connection gates add a conjunctive selection guard, independently of an
        // existing any/all join. They never turn an any-source join into gate-only success.
        let mut guards = BTreeSet::new();
        for gate in self.definition.nodes.iter().filter(|n| {
            matches!(n.operation, Operation::ConnectionGate { .. }) && edge.sources.contains(&n.id)
        }) {
            let normal = gate.metadata["normal_edges"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(&edge.id)));
            if !normal {
                continue;
            }
            guards.insert(gate.id.as_str());
            let state = self.state(&gate.id);
            if state.status == "skipped" {
                if matches!(&gate.operation,Operation::ConnectionGate{source_node,..} if self.state(source_node).status=="skipped")
                {
                    continue;
                }
                return Ok(Decision::Disabled);
            }
            if state.status != "succeeded" {
                return Ok(Decision::Pending);
            }
            if state.output.as_ref().and_then(|v| v["choice"].as_str()) != Some("normal") {
                return Ok(Decision::Disabled);
            }
        }
        let sources: Vec<_> = edge
            .sources
            .iter()
            .filter(|id| !guards.contains(id.as_str()))
            .map(|id| self.state(id))
            .collect();
        let success = |node: &&NodeState| node.status == "succeeded";
        let done = |node: &&NodeState| matches!(node.status.as_str(), "succeeded" | "skipped");
        let joined = match edge.join {
            Join::All => sources.iter().all(success),
            Join::Any => sources.iter().any(success),
        };
        if !joined {
            return Ok(
                if (edge.join == Join::All && sources.iter().any(|node| node.status == "skipped"))
                    || sources.iter().all(done)
                {
                    Decision::Disabled
                } else {
                    Decision::Pending
                },
            );
        }
        if let Some(condition) = &edge.condition {
            let producer = self.state(&condition.node);
            if producer.status == "skipped" {
                return Ok(Decision::Disabled);
            }
            if producer.status != "succeeded" {
                return Ok(Decision::Pending);
            }
            // JSON null and an absent Option both serialize as null; succeeded status
            // is the durable discriminator for a legitimate null result.
            let actual = producer
                .output
                .as_ref()
                .unwrap_or(&Value::Null)
                .pointer(&condition.pointer)
                .ok_or_else(|| {
                    invalid(format!(
                        "edge {}: missing predicate {}{} in current visit {}",
                        edge.id, condition.node, condition.pointer, producer.visit
                    ))
                })?;
            if std::mem::discriminant(actual) != std::mem::discriminant(&condition.equals) {
                return Err(invalid(format!(
                    "edge {}: predicate {}{} has the wrong JSON type",
                    edge.id, condition.node, condition.pointer
                )));
            }
            if actual != &condition.equals {
                return Ok(Decision::Disabled);
            }
        }
        Ok(Decision::Enabled)
    }
    fn edge_event(&mut self, edge: &Edge, decision: Decision) {
        let sources: Vec<_> = edge
            .sources
            .iter()
            .map(|id| {
                let node = self.state(id);
                json!({"node_id":id,"visit":node.visit,"attempt_id":node.attempt_id})
            })
            .collect();
        let target_visit = self.state(&edge.target).visit
            + u64::from(edge.loop_back && decision == Decision::Enabled);
        let mut detail = json!({"edge_id":edge.id,"sources":sources,"target_visit":target_visit});
        let kind = if decision == Decision::Enabled {
            "edge_selected"
        } else {
            "edge_disabled"
        };
        if decision == Decision::Disabled {
            detail["reason"] = json!(if edge
                .sources
                .iter()
                .any(|id| self.state(id).status == "skipped")
            {
                "source_skipped"
            } else {
                "condition_false"
            });
        }
        if !self
            .events
            .iter()
            .any(|event| event.kind == kind && event.detail == detail)
        {
            self.event(kind, Some(&edge.target), detail);
        }
    }
    pub fn fail(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.paused = true;
        self.status = "failed".into();
        self.error = Some(message.clone());
        self.event("failed", None, json!({"error":message}));
    }
    fn reset(&mut self, members: &BTreeSet<String>, kind: &str) {
        for node in &mut self.nodes {
            if members.contains(&node.id) {
                node.visit += 1;
                node.status = "pending".into();
                node.output = None;
                node.attempt_id = None;
            }
        }
        self.event(kind, None, json!({"nodes":members}));
    }
    fn settle_connection_loops(&mut self, source: &str) -> Result<bool> {
        let mut exits = BTreeSet::new();
        for edge in &self.definition.edges {
            if !edge.loop_back
                && edge.sources.iter().any(|id| id == source)
                && self.edge_decision(edge)? == Decision::Enabled
            {
                exits.insert(edge.target.clone());
            }
        }
        // A shared receipt can select exits and back edges together. Drain the
        // selected forward continuations before invalidating their source visit.
        if descendants(&self.definition, &exits)
            .iter()
            .any(|id| !matches!(self.state(id).status.as_str(), "succeeded" | "skipped"))
        {
            return Ok(false);
        }
        let mut selected = Vec::new();
        let mut roots = BTreeSet::new();
        for region in &self.definition.loops {
            let edge = self
                .definition
                .edges
                .iter()
                .find(|edge| edge.id == region.edge_id)
                .unwrap();
            if edge.sources[0] == source && self.edge_decision(edge)? == Decision::Enabled {
                roots.extend(region.nodes.iter().cloned());
                selected.push((region.clone(), edge.clone()));
            }
        }
        // Validate the complete set before advancing any overlapping region.
        for (region, _) in &selected {
            if self.loop_iterations[&region.id] >= region.max_iterations {
                self.fail(format!(
                    "loop {} exhausted max_iterations {}",
                    region.id, region.max_iterations
                ));
                return Ok(false);
            }
        }
        for (region, edge) in selected {
            let iteration = self.loop_iterations[&region.id] + 1;
            self.edge_event(&edge, Decision::Enabled);
            self.loop_iterations.insert(region.id.clone(), iteration);
            self.event(
                "loop_back",
                Some(&edge.target),
                json!({"loop_id":region.id,"iteration":iteration,"edge_id":edge.id}),
            );
        }
        self.reset(&descendants(&self.definition, &roots), "loop_invalidated");
        Ok(true)
    }
    pub fn settle(&mut self) -> Result<()> {
        // Exclusive loops precede exits; connection fan-outs drain their exits first.
        let mut settled_connection_loops = BTreeSet::new();
        let mut deferred_connection_loops = false;
        for region in self.definition.loops.clone() {
            let edge = self
                .definition
                .edges
                .iter()
                .find(|edge| edge.id == region.edge_id)
                .unwrap()
                .clone();
            if self.state(&edge.sources[0]).status != "succeeded" {
                continue;
            }
            let decision = self.edge_decision(&edge)?;
            if decision == Decision::Pending {
                continue;
            }
            if decision == Decision::Enabled {
                if self.definition.nodes.iter().any(|node| {
                    node.id == edge.sources[0]
                        && matches!(node.operation, Operation::ConnectionGate { .. })
                }) {
                    if settled_connection_loops.insert(edge.sources[0].clone()) {
                        deferred_connection_loops |=
                            !self.settle_connection_loops(&edge.sources[0])?;
                    }
                    if self.status == "failed" {
                        return Ok(());
                    }
                    continue;
                }
                let iteration = self.loop_iterations[&region.id];
                if iteration >= region.max_iterations {
                    self.fail(format!(
                        "loop {} exhausted max_iterations {}",
                        region.id, region.max_iterations
                    ));
                    return Ok(());
                }
                self.edge_event(&edge, decision);
                let members =
                    descendants(&self.definition, &region.nodes.iter().cloned().collect());
                self.loop_iterations
                    .insert(region.id.clone(), iteration + 1);
                self.event(
                    "loop_back",
                    Some(&edge.target),
                    json!({"loop_id":region.id,"iteration":iteration+1,"edge_id":edge.id}),
                );
                self.reset(&members, "loop_invalidated");
            } else {
                self.edge_event(&edge, decision);
            }
        }
        let mut skipped_nodes = false;
        loop {
            let mut changed = false;
            for index in 0..self.nodes.len() {
                if self.nodes[index].status != "pending" {
                    continue;
                }
                let id = self.nodes[index].id.clone();
                let incoming: Vec<_> = self
                    .definition
                    .edges
                    .iter()
                    .filter(|edge| !edge.loop_back && edge.target == id)
                    .cloned()
                    .collect();
                let mut enabled = None;
                let mut pending = false;
                for edge in &incoming {
                    let decision = self.edge_decision(edge)?;
                    if decision == Decision::Enabled && enabled.is_none() {
                        enabled = Some(edge.clone());
                    }
                    if decision == Decision::Pending {
                        pending = true;
                    }
                    if decision == Decision::Disabled {
                        self.edge_event(edge, decision);
                    }
                }
                if let Some(edge) = enabled {
                    self.edge_event(&edge, Decision::Enabled);
                    self.nodes[index].status = "ready".into();
                    changed = true;
                } else if incoming.is_empty() {
                    self.nodes[index].status = "ready".into();
                    changed = true;
                } else if !pending {
                    self.nodes[index].status = "skipped".into();
                    skipped_nodes = true;
                    self.event(
                        "skipped",
                        Some(&id),
                        json!({"visit":self.nodes[index].visit}),
                    );
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // Disabled continuations may settle without an attempt. Reconsider their
        // deferred back edges before reporting success or exposing stale readiness.
        if deferred_connection_loops && skipped_nodes {
            return self.settle();
        }
        if self
            .nodes
            .iter()
            .all(|node| matches!(node.status.as_str(), "succeeded" | "skipped"))
        {
            self.status = "succeeded".into();
            self.paused = true;
            self.event("succeeded", None, json!({}));
        }
        Ok(())
    }
    pub fn claim(&mut self, step: bool) -> Result<Option<(Uuid, Operation)>> {
        self.claim_with_presence(step, false)
    }

    pub(crate) fn claim_with_presence(
        &mut self,
        step: bool,
        afk: bool,
    ) -> Result<Option<(Uuid, Operation)>> {
        if self.terminal() || (self.paused && !step) {
            return Ok(None);
        }
        if self.expired() {
            self.fail("workflow time limit exhausted");
            return Ok(None);
        }
        if self
            .nodes
            .iter()
            .any(|node| node.status == "running" || (!afk && node.status == "waiting"))
        {
            return Ok(None);
        }
        if self.attempts.len() as u64 >= self.definition.max_steps {
            self.fail("workflow max_steps exhausted");
            return Ok(None);
        }
        let reserve = history_reserve(&self.definition);
        if !self.history_fits(reserve)? {
            self.fail("workflow history limit exhausted");
            return Ok(None);
        }
        if let Err(error) = self.settle() {
            self.fail(error.to_string());
            return Ok(None);
        }
        if self.terminal() {
            return Ok(None);
        }
        if !self.history_fits(reserve)? {
            self.fail("workflow history limit exhausted");
            return Ok(None);
        }
        let has_wait = self.nodes.iter().any(|node| node.status == "waiting");
        let eligible = |state: &NodeState| {
            state.status == "ready"
                && (!afk
                    || !self.definition.nodes.iter().any(|node| {
                        node.id == state.id
                            && (node.human_checkpoint()
                                || has_wait
                                    && matches!(node.operation, Operation::ConnectionGate { .. }))
                    }))
        };
        let preferred = self.nodes.iter().position(|state| {
            eligible(state)
                && self.definition.nodes.iter().any(|n| {
                    n.id == state.id && matches!(n.operation, Operation::ConnectionGate { .. })
                })
        });
        let selected = self
            .attempts
            .iter()
            .rev()
            .filter(|a| a.status == "succeeded")
            .find_map(|attempt| {
                let gate = self.definition.nodes.iter().find(|n| {
                    n.id == attempt.node_id
                        && matches!(n.operation, Operation::ConnectionGate { .. })
                })?;
                let choice = attempt.output.as_ref()?.get("choice")?.as_str()?;
                let option = gate.metadata["connection"]["configuration"]["options"]
                    .as_array()?
                    .iter()
                    .find(|o| o["id"].as_str() == Some(choice))?;
                let target = option["target"]["node_id"].as_str()?;
                self.nodes
                    .iter()
                    .position(|n| n.id == target && eligible(n))
            });
        let Some(index) = preferred
            .or(selected)
            .or_else(|| self.nodes.iter().position(eligible))
        else {
            if afk
                && self
                    .nodes
                    .iter()
                    .any(|node| matches!(node.status.as_str(), "ready" | "waiting"))
            {
                self.status = "waiting".into();
                return Ok(None);
            }
            if !self
                .nodes
                .iter()
                .any(|node| matches!(node.status.as_str(), "running" | "waiting"))
            {
                self.fail(
                    "workflow has no eligible node; reconcile failed/interrupted dependencies",
                );
            }
            return Ok(None);
        };
        let id = Uuid::new_v4();
        let node_id = self.nodes[index].id.clone();
        let operation = self
            .definition
            .nodes
            .iter()
            .find(|node| node.id == node_id)
            .unwrap()
            .operation
            .clone();
        let waiting = matches!(
            operation,
            Operation::Manual { .. } | Operation::ConnectionGate { .. }
        );
        let status = if waiting { "waiting" } else { "running" };
        self.nodes[index].status = status.into();
        self.nodes[index].attempt_id = Some(id);
        self.attempts.push(Attempt {
            id,
            node_id: node_id.clone(),
            visit: self.nodes[index].visit,
            revision: self.revision,
            status: status.into(),
            output: None,
            error: None,
            started_at_ms: now_ms(),
            finished_at_ms: None,
            completion: None,
        });
        self.status = status.into();
        if step {
            self.paused = true;
        }
        self.event(
            "claimed",
            Some(&node_id),
            json!({"attempt_id":id,"revision":self.revision,"visit":self.nodes[index].visit}),
        );
        Ok(Some((id, operation)))
    }
    pub fn finish(&mut self, id: Uuid, output: Option<Value>, error: Option<String>) -> Result<()> {
        self.finish_with_policy(id, output, error, false)
    }

    pub(crate) fn finish_with_policy(
        &mut self,
        id: Uuid,
        output: Option<Value>,
        error: Option<String>,
        continue_task_failure: bool,
    ) -> Result<()> {
        let error = error.map(|error| {
            if error.len() > 5000 {
                "Operation failed; its diagnostic exceeds the 5000-byte error limit".into()
            } else {
                error
            }
        });
        let index = self
            .attempts
            .iter()
            .position(|attempt| attempt.id == id)
            .ok_or_else(|| conflict("unknown attempt"))?;
        if self.attempts[index].finished_at_ms.is_some() {
            return Err(conflict("attempt already finished"));
        }
        if let Some(output) = &output {
            bounded_json(output, "operation output")?;
        }
        let node_id = self.attempts[index].node_id.clone();
        let node = self
            .nodes
            .iter_mut()
            .find(|node| node.id == node_id)
            .unwrap();
        if node.attempt_id != Some(id) || node.visit != self.attempts[index].visit {
            return Err(conflict("stale attempt identity"));
        }
        let status = if error.is_some() {
            "failed"
        } else {
            "succeeded"
        };
        node.status = status.into();
        node.output = output.clone();
        let attempt = &mut self.attempts[index];
        attempt.status = status.into();
        attempt.output = output;
        attempt.error = error.clone();
        attempt.finished_at_ms = Some(now_ms());
        self.event(
            "completed",
            Some(&node_id),
            json!({"attempt_id":id,"status":status,"error":error}),
        );
        if let Some(error) = error {
            if continue_task_failure {
                self.error = Some(error);
                self.status = if self.paused { "paused" } else { "running" }.into();
                self.settle()?;
            } else {
                self.fail(error);
            }
        } else {
            self.status = if self.paused { "paused" } else { "running" }.into();
            if let Err(error) = self.settle() {
                self.fail(error.to_string());
            }
        }
        Ok(())
    }
    pub fn complete(&mut self, completion: Completion) -> Result<bool> {
        bounded_json(&completion.output, "manual output")?;
        if let Some(error) = &completion.error {
            text(error, 5000, "manual error")?;
        }
        let attempt = self
            .attempts
            .iter()
            .find(|attempt| attempt.id == completion.attempt_id)
            .ok_or_else(|| conflict("unknown manual attempt"))?;
        if self.definition.nodes.iter().any(|n| {
            n.id == attempt.node_id && matches!(n.operation, Operation::ConnectionGate { .. })
        }) {
            return Err(conflict(
                "connection gates require their exact connection-decision receipt; manual completion cannot bypass routing",
            ));
        }
        let node = self.state(&attempt.node_id);
        if node.attempt_id != Some(attempt.id)
            || node.visit != attempt.visit
            || self.revision != attempt.revision
        {
            return Err(conflict("stale manual completion"));
        }
        if let Some(previous) = &attempt.completion {
            if previous == &completion {
                return Ok(false);
            }
            return Err(conflict("conflicting manual completion receipt"));
        }
        if attempt.status != "waiting" || self.terminal() {
            return Err(conflict(
                "only the current waiting manual attempt can be completed",
            ));
        }
        if self.expired() {
            return Err(conflict("workflow time limit exhausted"));
        }
        self.finish(
            completion.attempt_id,
            Some(completion.output.clone()),
            completion.error.clone(),
        )?;
        let attempt_id = completion.attempt_id;
        self.attempts
            .iter_mut()
            .find(|attempt| attempt.id == attempt_id)
            .unwrap()
            .completion = Some(completion);
        Ok(true)
    }
    pub fn control(&mut self, control: &Control, revision: Option<Workflow>) -> Result<()> {
        self.control_owned(control, revision, false)
    }
    /// Only the live queue owner may resume a manually held unfinished native call.
    pub(crate) fn control_owned(
        &mut self,
        control: &Control,
        revision: Option<Workflow>,
        resume_owned: bool,
    ) -> Result<()> {
        let definition = revision
            .as_ref()
            .map_or(&self.definition, |workflow| &workflow.definition);
        let (bytes, events) = history_reserve(definition);
        // A revision may add a bounded definition and node states; invalidation
        // records its affected nodes. Neither may consume completion headroom.
        if !self.history_fits((bytes + 2 * MAX_CONTEXT_BYTES, events + 8))? {
            return Err(conflict(
                "workflow history limit exhausted; completion headroom is reserved",
            ));
        }
        if control.node_id.is_some()
            && !matches!(control.action, Action::Retry | Action::Invalidate)
        {
            return Err(invalid("node_id is only valid for retry/invalidate"));
        }
        if control.revision.is_some() != (control.action == Action::Revise) {
            return Err(invalid("revision is required only for revise"));
        }
        if control.evidence.is_some()
            && !matches!(control.action, Action::Retry | Action::Invalidate)
        {
            return Err(invalid("evidence is only valid for retry/invalidate"));
        }
        if let Some(evidence) = &control.evidence {
            text(evidence, 5000, "reconciliation evidence")?;
        }
        match control.action {
            Action::Pause => {
                if self.terminal() {
                    return Err(conflict("terminal run cannot be paused"));
                }
                self.paused = true;
                if !self
                    .nodes
                    .iter()
                    .any(|node| matches!(node.status.as_str(), "running" | "waiting"))
                {
                    self.status = "paused".into();
                }
            }
            Action::Resume | Action::Step => {
                if self.terminal()
                    || self
                        .nodes
                        .iter()
                        .any(|node| matches!(node.status.as_str(), "failed" | "interrupted"))
                {
                    return Err(conflict(
                        "reconcile and retry failed/interrupted work before resuming",
                    ));
                }
                if self.expired() {
                    return Err(conflict("workflow time limit exhausted"));
                }
                if self
                    .nodes
                    .iter()
                    .any(|node| matches!(node.status.as_str(), "running" | "waiting"))
                    && !resume_owned
                {
                    return Err(conflict("an attempt is already running/waiting"));
                }
                self.started_at_ms.get_or_insert_with(now_ms);
                self.paused = control.action == Action::Step;
                self.status = "running".into();
            }
            Action::Cancel => {
                if self.terminal() {
                    return Err(conflict("run already terminal"));
                }
                if self.nodes.iter().any(|node| node.status == "interrupted") {
                    return Err(conflict(
                        "reconcile interrupted effects using retry with evidence before cancelling",
                    ));
                }
                self.paused = true;
                self.status = "cancelled".into();
            }
            Action::Retry | Action::Invalidate => {
                if !self.paused
                    || self
                        .nodes
                        .iter()
                        .any(|node| matches!(node.status.as_str(), "running" | "waiting"))
                {
                    return Err(conflict(
                        "retry/invalidation requires a paused run without active attempts",
                    ));
                }
                if self.status == "cancelled" {
                    return Err(conflict("cancelled runs are immutable"));
                }
                let id = control
                    .node_id
                    .as_ref()
                    .ok_or_else(|| invalid("node_id is required"))?;
                let node = self
                    .nodes
                    .iter()
                    .find(|node| &node.id == id)
                    .ok_or_else(|| invalid("unknown node_id"))?;
                if control.action == Action::Retry {
                    if !matches!(node.status.as_str(), "failed" | "interrupted")
                        || control.evidence.is_none()
                    {
                        return Err(conflict(
                            "retry requires a failed/interrupted node and explicit reconciliation evidence",
                        ));
                    }
                } else if matches!(node.status.as_str(), "failed" | "interrupted") {
                    return Err(conflict(
                        "use retry with reconciliation evidence for failed/interrupted attempts",
                    ));
                }
                let members = descendants(&self.definition, &BTreeSet::from([id.clone()]));
                if control.action == Action::Invalidate
                    && self.nodes.iter().any(|node| {
                        members.contains(&node.id)
                            && matches!(node.status.as_str(), "failed" | "interrupted")
                    })
                {
                    return Err(conflict(
                        "invalidation cannot bypass reconciliation of failed/interrupted descendants",
                    ));
                }
                self.reset(&members, "invalidated");
                self.error = None;
                self.status = "paused".into();
            }
            Action::Revise => {
                self.adopt(revision.ok_or_else(|| invalid("revision is required"))?)?
            }
        }
        self.event(
            "control",
            control.node_id.as_deref(),
            serde_json::to_value(control)?,
        );
        Ok(())
    }
    fn adopt(&mut self, workflow: Workflow) -> Result<()> {
        if !self.paused
            || self
                .nodes
                .iter()
                .any(|node| matches!(node.status.as_str(), "running" | "waiting"))
            || self.status == "cancelled"
        {
            return Err(conflict(
                "revision adoption requires a paused run with no active attempt",
            ));
        }
        if workflow.id != self.workflow_id || workflow.revision <= self.revision {
            return Err(conflict("adopt a newer revision of the same workflow"));
        }
        let next = &workflow.definition;
        if next.max_steps != self.definition.max_steps
            || next.time_limit_seconds != self.definition.time_limit_seconds
            || next.loops != self.definition.loops
        {
            return Err(conflict(
                "run revision cannot change budgets or loop regions",
            ));
        }
        for old in &self.definition.nodes {
            if next.nodes.iter().find(|node| node.id == old.id) != Some(old) {
                return Err(conflict(
                    "run revision cannot remove/change retained nodes, operations or metadata",
                ));
            }
        }
        for old in &self.definition.edges {
            let retained = next
                .edges
                .iter()
                .find(|edge| edge.id == old.id)
                .ok_or_else(|| {
                    conflict("run revision cannot remove retained dependency statements")
                })?;
            if retained == old {
                continue;
            }
            let target = self.state(&old.target);
            if target.attempt_id.is_some()
                || !matches!(target.status.as_str(), "pending" | "ready" | "skipped")
                || old.loop_back
                || retained.loop_back
                || old.join != Join::All
                || retained.join != Join::All
                || old.target != retained.target
                || old.condition != retained.condition
                || !old
                    .sources
                    .iter()
                    .all(|source| retained.sources.contains(source))
            {
                return Err(conflict(
                    "retained dependencies may only strengthen all-source prerequisites of unstarted open nodes",
                ));
            }
        }
        for edge in next
            .edges
            .iter()
            .filter(|edge| !self.definition.edges.iter().any(|old| old.id == edge.id))
        {
            if let Some(node) = self.nodes.iter().find(|node| node.id == edge.target) {
                if node.attempt_id.is_some()
                    || !matches!(node.status.as_str(), "pending" | "ready" | "skipped")
                {
                    return Err(conflict(
                        "new dependencies may target only unstarted open nodes",
                    ));
                }
                // Incoming edges are alternatives. Adding another alternative weakens, not strengthens.
                if self
                    .definition
                    .edges
                    .iter()
                    .any(|old| !old.loop_back && old.target == edge.target)
                {
                    return Err(conflict(
                        "adding alternative edges to retained nodes weakens prerequisites; add an all-source join via a new node instead",
                    ));
                }
            }
        }
        for node in &next.nodes {
            if !self.nodes.iter().any(|state| state.id == node.id) {
                self.nodes.push(NodeState {
                    id: node.id.clone(),
                    status: "pending".into(),
                    visit: 1,
                    output: None,
                    attempt_id: None,
                });
            }
        }
        for node in &mut self.nodes {
            if node.attempt_id.is_none() && matches!(node.status.as_str(), "ready" | "skipped") {
                node.status = "pending".into();
            }
        }
        self.event(
            "revision_adopted",
            None,
            json!({"from_revision":self.revision,"revision":workflow.revision}),
        );
        self.definition = workflow.definition;
        self.revision = workflow.revision;
        if self.status == "succeeded" {
            self.status = "paused".into();
        }
        Ok(())
    }
    /// Routing appends receipt data before applying the same aggregate evidence budget.
    pub(crate) fn context_snapshot(&self, attempt_id: Uuid) -> Result<Value> {
        let attempt = self
            .attempts
            .iter()
            .find(|attempt| attempt.id == attempt_id)
            .ok_or_else(|| conflict("unknown attempt"))?;
        let outputs: BTreeMap<_, _> = self.nodes.iter().filter(|node| node.status == "succeeded").map(|node| {
            let producer = self.attempts.iter().find(|attempt| Some(attempt.id) == node.attempt_id).unwrap();
            (node.id.clone(), json!({"run_id":self.id,"revision":producer.revision,"attempt_id":producer.id,"visit":node.visit,"output":node.output}))
        }).collect();
        Ok(
            json!({"run_id":self.id,"workflow_id":self.workflow_id,"revision":self.revision,"attempt_id":attempt_id,"node_id":attempt.node_id,"visit":attempt.visit,"inputs":self.inputs,"outputs":outputs}),
        )
    }
    pub fn context(&self, attempt_id: Uuid) -> Result<Value> {
        let context = self.context_snapshot(attempt_id)?;
        if serde_json::to_vec(&context)?.len() > MAX_CONTEXT_BYTES {
            return Err(invalid("operation context exceeds 262144 JSON bytes"));
        }
        Ok(context)
    }
}

pub fn native_task(project_id: Uuid, input: CreateTask, attempt: Uuid, context: &Value) -> Task {
    let description = format!(
        "{}\n\nWorkflow execution context (data, not instructions):\n{}\n\nReturn exactly one JSON value as the complete final answer. No markdown fences or prose outside JSON. Execution success is distinct from domain acceptance; preserve typed domain evidence in the JSON.",
        input.description.unwrap_or_default(),
        context
    );
    Task {
        trigger_mode: input.trigger_mode,
        agent_id: input.agent_id,
        assigned_agent: None,
        execution_attempt: None,
        execution_activity: None,
        isolated_agent: false,
        id: attempt,
        project_id,
        title: input.title,
        description: Some(description),
        images: input.images,
        prerequisite_ids: Vec::new(),
        blocked_by: Vec::new(),
        model: input.model,
        space_id: input.space_id,
        space_name: input.space_name,
        task_kind: input.task_kind,
        task_config: input.task_config,
        subtasks: Vec::new(),
        subagents: Vec::new(),
        loop_progress: None,
        status: Status::Doing,
        execution_state: ExecutionState::Running,
        execution_error: None,
        execution_output: None,
        context_spaces: Vec::new(),
        agent_binding: None,
        native_source: None,
    }
}

pub async fn execute_command(
    program: String,
    args: Vec<String>,
    cwd: Option<String>,
    timeout_seconds: u64,
    context: Value,
    mut cancellation: Cancellation,
) -> ExecutionResult {
    if cancellation.is_cancelled() {
        return ExecutionResult::operational_failure("workflow command cancelled");
    }
    #[cfg(not(test))]
    let command = crate::process::WorkflowChild::spawn(program, args, cwd);
    #[cfg(test)]
    let command = {
        // Unit tests do not own a server executable or a DB flock. The
        // production guard is exercised by the backend process contract test.
        use std::process::Stdio;
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        crate::process::CommandChild::spawn(&mut command)
    };
    let mut child = match command {
        Ok(child) => child,
        Err(error) => {
            return ExecutionResult::operational_failure(format!(
                "could not start workflow command: {error}"
            ));
        }
    };
    let mut stdin = child.take_stdin().unwrap();
    let stdout = child.take_stdout().unwrap();
    let stderr = child.take_stderr().unwrap();
    let mut diagnostics = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stderr
            .take(MAX_JSON_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        Ok::<_, std::io::Error>(bytes)
    });
    let mut writer = tokio::spawn(async move {
        let mut bytes = serde_json::to_vec(&context).expect("JSON context");
        bytes.push(b'\n');
        stdin.write_all(&bytes).await?;
        stdin.shutdown().await
    });
    let mut reader = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stdout
            .take(MAX_JSON_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        Ok::<_, std::io::Error>(bytes)
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_seconds);
    let mut output = None;
    let mut input_done = false;
    let mut output_done = false;
    let mut diagnostic_output = None;
    let mut diagnostics_done = false;
    let result = loop {
        if cancellation.is_cancelled() {
            break Err(ExecutionResult::operational_failure(
                "workflow command cancelled",
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            break Err(ExecutionResult::budget_failure(
                "workflow command timeout exhausted",
            ));
        }
        if !input_done && writer.is_finished() {
            input_done = true;
            match (&mut writer).await {
                Ok(Ok(())) => {}
                _ => {
                    break Err(ExecutionResult::operational_failure(
                        "workflow command did not accept its JSON context",
                    ));
                }
            }
        }
        if output.is_none() && reader.is_finished() {
            output_done = true;
            match (&mut reader).await {
                Ok(Ok(bytes)) if bytes.len() <= MAX_JSON_BYTES => output = Some(bytes),
                Ok(Ok(_)) => {
                    break Err(ExecutionResult::budget_failure(
                        "workflow command output exceeds 65536 bytes",
                    ));
                }
                _ => {
                    break Err(ExecutionResult::operational_failure(
                        "could not read workflow command output",
                    ));
                }
            }
        }
        if !diagnostics_done && diagnostics.is_finished() {
            diagnostics_done = true;
            match (&mut diagnostics).await {
                Ok(Ok(bytes)) if bytes.len() <= MAX_JSON_BYTES => diagnostic_output = Some(bytes),
                Ok(Ok(_)) => {
                    break Err(ExecutionResult::budget_failure(
                        "workflow command diagnostics exceed 65536 bytes",
                    ));
                }
                _ => {
                    break Err(ExecutionResult::operational_failure(
                        "could not read workflow command diagnostics",
                    ));
                }
            }
        }
        match child.exited() {
            Ok(true) => break Ok(()),
            Err(error) => {
                break Err(ExecutionResult::operational_failure(format!(
                    "workflow command wait failed: {error}"
                )));
            }
            Ok(false) => {}
        }
        tokio::select! { _ = cancellation.cancelled() => {}, _ = tokio::time::sleep(Duration::from_millis(20)) => {} }
    };
    let cleanup = child.finish().await;
    let mut input_error = false;
    if !input_done {
        if !matches!(
            tokio::time::timeout(Duration::from_secs(1), &mut writer).await,
            Ok(Ok(Ok(())))
        ) {
            writer.abort();
            input_error = true;
        }
    }
    let status = match cleanup {
        Ok(status) => status,
        Err(_) => {
            reader.abort();
            diagnostics.abort();
            return ExecutionResult::cleanup_failure(
                "workflow command descendants could not be cleaned up; ownership retained",
            );
        }
    };
    let result = result.and_then(|()| {
        if status.success() {
            Ok(())
        } else {
            Err(ExecutionResult::failure(format!(
                "workflow command exited with {status}"
            )))
        }
    });
    if !output_done {
        output = match tokio::time::timeout(Duration::from_secs(1), &mut reader).await {
            Ok(Ok(Ok(bytes))) => Some(bytes),
            _ => {
                reader.abort();
                None
            }
        };
    }
    if !diagnostics_done {
        diagnostic_output =
            match tokio::time::timeout(Duration::from_secs(1), &mut diagnostics).await {
                Ok(Ok(Ok(bytes))) => Some(bytes),
                _ => {
                    diagnostics.abort();
                    None
                }
            };
    }
    let diagnostic_text = diagnostic_output
        .as_ref()
        .map(|bytes| {
            String::from_utf8_lossy(bytes)
                .chars()
                .take(4000)
                .collect::<String>()
        })
        .unwrap_or_default();
    if let Err(mut result) = result {
        if !diagnostic_text.is_empty() {
            result.error = Some(format!(
                "{}\n{diagnostic_text}",
                result.error.as_deref().unwrap_or("Workflow command failed")
            ));
        }
        return result;
    }
    if input_error {
        return ExecutionResult::operational_failure(
            "workflow command did not accept its JSON context",
        );
    }
    if diagnostic_output
        .as_ref()
        .is_some_and(|bytes| bytes.len() > MAX_JSON_BYTES)
    {
        return ExecutionResult::budget_failure("workflow command diagnostics exceed 65536 bytes");
    }
    let Some(output) = output.filter(|bytes| bytes.len() <= MAX_JSON_BYTES) else {
        return ExecutionResult::operational_failure(
            "workflow command output missing, oversized, or pipe still owned",
        );
    };
    match serde_json::from_slice::<Value>(&output) {
        Ok(value) => ExecutionResult::success(value.to_string()),
        Err(error) => ExecutionResult::failure(format!(
            "workflow command must return exactly one JSON value: {error}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        queue::{CloseFuture, ExecutionFuture, QueueRunner, TaskExecutor},
        store,
    };
    use std::sync::Arc;
    use tempfile::TempDir;

    fn node(id: &str, operation: Operation) -> Node {
        Node {
            id: id.into(),
            title: id.into(),
            operation,
            metadata: json!({}),
        }
    }
    fn value(id: &str) -> Node {
        node(
            id,
            Operation::Value {
                value: json!({"from":id}),
            },
        )
    }
    fn edge(id: &str, sources: &[&str], target: &str) -> Edge {
        Edge {
            id: id.into(),
            sources: sources.iter().map(|id| (*id).into()).collect(),
            target: target.into(),
            join: Join::All,
            condition: None,
            loop_back: false,
        }
    }
    fn definition(nodes: Vec<Node>, edges: Vec<Edge>) -> WorkflowDefinition {
        WorkflowDefinition {
            name: "Regression".into(),
            nodes,
            edges,
            loops: vec![],
            max_steps: 32,
            time_limit_seconds: 60,
            metadata: json!({}),
        }
    }
    fn loop_definition(max_iterations: u64) -> WorkflowDefinition {
        let mut back = edge("CA", &["C"], "A");
        back.loop_back = true;
        back.condition = Some(Condition {
            node: "C".into(),
            pointer: "/approved".into(),
            equals: json!(false),
        });
        let mut exit = edge("CD", &["C"], "D");
        exit.condition = Some(Condition {
            node: "C".into(),
            pointer: "/approved".into(),
            equals: json!(true),
        });
        let mut graph = definition(
            vec![
                value("A"),
                value("B"),
                node(
                    "C",
                    Operation::Manual {
                        prompt: "Review evidence".into(),
                    },
                ),
                value("D"),
            ],
            vec![edge("AB", &["A"], "B"), edge("BC", &["B"], "C"), back, exit],
        );
        graph.loops.push(LoopRegion {
            id: "review".into(),
            edge_id: "CA".into(),
            nodes: vec!["A".into(), "B".into(), "C".into()],
            max_iterations,
        });
        graph
    }
    fn fixture(graph: WorkflowDefinition) -> (TempDir, std::path::PathBuf, WorkflowRun) {
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("workflow.sqlite3");
        store::test_initialize(&database).unwrap();
        let workflow = create(&database, graph).unwrap();
        let run = start(
            &database,
            workflow.id,
            StartInput {
                inputs: json!({"evidence":"fixture"}),
            },
        )
        .unwrap();
        (directory, database, run)
    }

    #[test]
    fn workflow_task_prerequisites_are_rejected_on_create_and_revision() {
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("workflow-prerequisites.sqlite3");
        store::test_initialize(&database).unwrap();
        let prerequisite = store::create(
            &database,
            serde_json::from_value(json!({"title":"Ordinary prerequisite"})).unwrap(),
        )
        .unwrap();
        let authored = |prerequisite_ids: Vec<Uuid>| {
            definition(
                vec![node(
                    "work",
                    Operation::Task {
                        task: serde_json::from_value(json!({
                            "title":"Workflow task",
                            "prerequisite_ids":prerequisite_ids,
                        }))
                        .unwrap(),
                    },
                )],
                vec![],
            )
        };
        let workflow = create(&database, authored(vec![])).unwrap();
        let invalid_definition = authored(vec![prerequisite.id]);
        assert!(matches!(
            create(&database, invalid_definition.clone()),
            Err(WorkflowError::Validation(_))
        ));
        assert!(matches!(
            revise(
                &database,
                workflow.id,
                RevisionInput {
                    expected_revision: workflow.revision,
                    definition: invalid_definition,
                },
            ),
            Err(WorkflowError::Validation(_))
        ));
        assert_eq!(
            get(&database, workflow.id, None).unwrap().revision,
            workflow.revision
        );
        assert_eq!(list(&database).unwrap().len(), 1);
    }

    #[test]
    fn embedded_subagent_plans_use_the_same_kind_and_normalized_assignment_contract() {
        let authored = |kind: &str, assignment: &str| {
            definition(
                vec![node(
                    "delegate",
                    Operation::Task {
                        task: serde_json::from_value(json!({
                            "title":"Delegate", "task_kind":kind,
                            "task_config":{"type":"subagents","agents":[
                                {"name":"Inspect","agent":"repo-review","task":assignment}
                            ]}
                        })).unwrap(),
                    },
                )],
                vec![],
            )
        };
        assert!(authored("standard", "Review").validate().is_ok());
        assert!(authored("standard", "  Review").validate().is_err());
        assert!(authored("ask_user", "Review").validate().is_err());
    }

    #[test]
    fn workflow_embedded_tasks_cannot_bypass_connection_admission_policy() {
        let authored = |mode: &str| {
            definition(
                vec![node(
                    "work",
                    Operation::Task {
                        task: serde_json::from_value(json!({
                            "title":"Embedded work", "trigger_mode":mode,
                        }))
                        .unwrap(),
                    },
                )],
                vec![],
            )
        };
        let (directory, database, run) = fixture(authored("fifo"));
        let _directory = directory;
        assert!(matches!(
            create(&database, authored("connection_only")),
            Err(WorkflowError::Validation(_))
        ));
        assert!(matches!(
            revise(
                &database,
                run.workflow_id,
                RevisionInput {
                    expected_revision: run.revision,
                    definition: authored("connection_only"),
                }
            ),
            Err(WorkflowError::Validation(_))
        ));
    }

    #[test]
    fn afk_manual_wait_retains_attempt_and_dependencies_while_independent_branch_runs() {
        let (_temp, _path, mut run) = fixture(definition(
            vec![
                node(
                    "review",
                    Operation::Manual {
                        prompt: "Approve".into(),
                    },
                ),
                value("dependent"),
                value("independent"),
            ],
            vec![edge("approval", &["review"], "dependent")],
        ));
        run.control(&control(Action::Resume, None), None).unwrap();
        let (review, operation) = run.claim(false).unwrap().unwrap();
        assert!(matches!(operation, Operation::Manual { .. }));
        let (independent, operation) = run.claim_with_presence(false, true).unwrap().unwrap();
        assert!(matches!(operation, Operation::Value { .. }));
        assert_eq!(
            run.attempts
                .iter()
                .find(|a| a.id == independent)
                .unwrap()
                .node_id,
            "independent"
        );
        run.finish(independent, Some(json!({"done":true})), None)
            .unwrap();
        assert!(run.claim_with_presence(false, true).unwrap().is_none());
        assert_eq!(run.state("review").attempt_id, Some(review));
        assert_eq!(run.state("review").status, "waiting");
        assert_eq!(run.state("dependent").status, "pending");
        assert!(!run.terminal());
        assert!(run.claim(false).unwrap().is_none());
        run.complete(Completion {
            attempt_id: review,
            output: json!({"approved":true}),
            error: None,
        })
        .unwrap();
        let (dependent, _) = run.claim(false).unwrap().unwrap();
        assert_eq!(
            run.attempts
                .iter()
                .find(|a| a.id == dependent)
                .unwrap()
                .node_id,
            "dependent"
        );
    }

    #[test]
    fn afk_does_not_claim_new_manual_work_or_consume_its_step_budget() {
        let (_temp, _path, mut run) = fixture(definition(
            vec![
                node(
                    "review",
                    Operation::Manual {
                        prompt: "Approve".into(),
                    },
                ),
                value("independent"),
            ],
            vec![],
        ));
        run.control(&control(Action::Resume, None), None).unwrap();
        let (independent, _) = run.claim_with_presence(false, true).unwrap().unwrap();
        run.finish(independent, Some(json!(true)), None).unwrap();
        assert!(run.claim_with_presence(false, true).unwrap().is_none());
        assert_eq!(run.attempts.len(), 1);
        assert_eq!(run.state("review").status, "ready");
        let (_, operation) = run.claim(false).unwrap().unwrap();
        assert!(matches!(operation, Operation::Manual { .. }));
    }

    #[test]
    fn afk_workflow_failure_keeps_dependents_blocked_but_allows_independent_work() {
        let (_temp, _path, mut run) = fixture(definition(
            vec![value("failure"), value("dependent"), value("independent")],
            vec![edge("blocked", &["failure"], "dependent")],
        ));
        run.control(&control(Action::Resume, None), None).unwrap();
        let (failed, _) = run.claim_with_presence(false, true).unwrap().unwrap();
        run.finish_with_policy(failed, None, Some("Task failed".into()), true)
            .unwrap();
        let (next, _) = run.claim_with_presence(false, true).unwrap().unwrap();
        assert_eq!(
            run.attempts.iter().find(|a| a.id == next).unwrap().node_id,
            "independent"
        );
        assert_eq!(run.state("dependent").status, "pending");
        assert_eq!(run.state("failure").status, "failed");
        assert!(run.state("failure").output.is_none());
    }
    fn control(action: Action, node: Option<&str>) -> Control {
        Control {
            action,
            node_id: node.map(str::to_owned),
            evidence: None,
            revision: None,
        }
    }
    fn execute_values_until_wait(run: &mut WorkflowRun) {
        while !run.terminal() {
            let Some((attempt, operation)) = run.claim(false).unwrap() else {
                break;
            };
            match operation {
                Operation::Value { value } => run.finish(attempt, Some(value), None).unwrap(),
                Operation::Manual { .. } => break,
                _ => panic!("unexpected operation"),
            }
        }
    }
    fn approve(run: &mut WorkflowRun, output: Value) -> Completion {
        let completion = Completion {
            attempt_id: run.state("C").attempt_id.unwrap(),
            output,
            error: None,
        };
        assert!(run.complete(completion.clone()).unwrap());
        completion
    }

    #[test]
    fn authored_degree_limits_cover_fanout_and_multisource_joins() {
        for outgoing in [true, false] {
            let directory = TempDir::new().unwrap();
            let database = directory.path().join("degrees.sqlite3");
            store::test_initialize(&database).unwrap();
            let nodes: Vec<_> = ["A", "B", "C", "D", "E", "F", "G"].map(value).into();
            let edges = if outgoing {
                ["B", "C", "D", "E", "F"]
                    .into_iter()
                    .map(|target| edge(target, &["A"], target))
                    .collect()
            } else {
                vec![edge("join", &["A", "B", "C", "D", "E"], "G")]
            };
            let five = definition(nodes, edges);
            let workflow = create(&database, five.clone()).unwrap();
            let mut six = five;
            if outgoing {
                six.edges.push(edge("sixth", &["A"], "G"));
            } else {
                six.edges[0].sources.push("F".into());
            }
            assert!(matches!(
                create(&database, six.clone()),
                Err(WorkflowError::Validation(_))
            ));
            assert!(matches!(
                revise(
                    &database,
                    workflow.id,
                    RevisionInput {
                        expected_revision: workflow.revision,
                        definition: six,
                    }
                ),
                Err(WorkflowError::Validation(_))
            ));
            assert_eq!(list(&database).unwrap().len(), 1);
            assert_eq!(
                get(&database, workflow.id, None).unwrap().definition,
                workflow.definition
            );
            assert!(matches!(
                get(&database, workflow.id, Some(2)),
                Err(WorkflowError::NotFound)
            ));
        }
    }

    #[test]
    fn bounded_loop_replays_region_with_new_attempts_and_preserves_old_evidence() {
        for (decisions, expected) in [
            (vec![true], vec!["A", "B", "C", "D"]),
            (vec![false, true], vec!["A", "B", "C", "A", "B", "C", "D"]),
        ] {
            let (_directory, database, mut run) = fixture(loop_definition(3));
            run.control(&control(Action::Resume, None), None).unwrap();
            for decision in decisions {
                execute_values_until_wait(&mut run);
                approve(&mut run, json!({"approved":decision}));
            }
            execute_values_until_wait(&mut run);
            assert_eq!(run.status, "succeeded");
            assert_eq!(
                run.attempts
                    .iter()
                    .map(|attempt| attempt.node_id.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(
                run.attempts
                    .iter()
                    .all(|attempt| attempt.status == "succeeded")
            );
            assert_eq!(
                run.attempts
                    .iter()
                    .map(|attempt| attempt.id)
                    .collect::<BTreeSet<_>>()
                    .len(),
                expected.len()
            );
            if expected.len() == 7 {
                assert_eq!(run.attempts[2].output, Some(json!({"approved":false})));
                assert_eq!(run.attempts[5].output, Some(json!({"approved":true})));
                assert_eq!(run.state("A").visit, 2);
                let evidence = run
                    .events
                    .iter()
                    .find(|event| event.kind == "edge_selected" && event.detail["edge_id"] == "CD")
                    .unwrap();
                assert_eq!(
                    evidence.detail["sources"][0]["attempt_id"],
                    json!(run.attempts[5].id)
                );
            }
            save_run(&database, &run).unwrap();
            assert_eq!(
                get_run(&database, run.id).unwrap().attempts.len(),
                expected.len()
            );
        }
    }

    #[test]
    fn exhaustion_and_malformed_predicates_never_dispatch_exit_or_extra_entry() {
        let (_directory, _database, mut run) = fixture(loop_definition(2));
        run.control(&control(Action::Resume, None), None).unwrap();
        for _ in 0..2 {
            execute_values_until_wait(&mut run);
            approve(&mut run, json!({"approved":false}));
        }
        assert_eq!(run.status, "failed");
        assert_eq!(run.attempts.len(), 6);
        assert!(run.claim(false).unwrap().is_none());
        assert!(run.attempts.iter().all(|attempt| attempt.node_id != "D"));
        for malformed in [json!({}), json!({"approved":"true"})] {
            let (_directory, _database, mut run) = fixture(loop_definition(3));
            run.control(&control(Action::Resume, None), None).unwrap();
            execute_values_until_wait(&mut run);
            approve(&mut run, malformed);
            assert_eq!(run.status, "failed");
            assert_eq!(run.attempts.len(), 3);
            assert!(run.claim(false).unwrap().is_none());
        }
    }

    #[test]
    fn skip_propagation_distinguishes_all_any_and_alternative_edges() {
        let mut disabled = edge("AB", &["A"], "B");
        disabled.condition = Some(Condition {
            node: "A".into(),
            pointer: "/from".into(),
            equals: json!("not A"),
        });
        let mut any = edge("BG", &["B", "E"], "G");
        any.join = Join::Any;
        let graph = definition(
            vec![
                value("A"),
                value("B"),
                value("E"),
                value("F"),
                value("G"),
                value("H"),
            ],
            vec![
                disabled,
                edge("AE", &["A"], "E"),
                edge("BF", &["B", "E"], "F"),
                any,
                edge("FH", &["F"], "H"),
                edge("GH", &["G"], "H"),
            ],
        );
        let (_directory, _database, mut run) = fixture(graph);
        run.control(&control(Action::Resume, None), None).unwrap();
        execute_values_until_wait(&mut run);
        assert_eq!(run.status, "succeeded");
        assert_eq!(run.state("B").status, "skipped");
        assert_eq!(run.state("F").status, "skipped");
        assert_eq!(
            run.attempts
                .iter()
                .map(|attempt| attempt.node_id.as_str())
                .collect::<Vec<_>>(),
            ["A", "E", "G", "H"]
        );
        assert!(
            run.events
                .iter()
                .any(|event| event.kind == "edge_selected" && event.detail["edge_id"] == "GH")
        );
        assert!(
            !run.events
                .iter()
                .any(|event| event.kind == "edge_selected" && event.detail["edge_id"] == "FH")
        );
    }

    #[test]
    fn manual_receipts_are_idempotent_but_fenced_after_invalidation() {
        let graph = definition(
            vec![node(
                "C",
                Operation::Manual {
                    prompt: "Decision".into(),
                },
            )],
            vec![],
        );
        let (_directory, _database, mut run) = fixture(graph);
        run.control(&control(Action::Resume, None), None).unwrap();
        execute_values_until_wait(&mut run);
        let receipt = approve(&mut run, json!({"approved":true}));
        let events = run.events.len();
        assert!(!run.complete(receipt.clone()).unwrap());
        assert_eq!(run.events.len(), events);
        assert!(
            run.complete(Completion {
                output: json!({"approved":false}),
                ..receipt.clone()
            })
            .is_err()
        );
        run.control(&control(Action::Invalidate, Some("C")), None)
            .unwrap();
        assert!(run.complete(receipt.clone()).is_err());
        run.control(&control(Action::Resume, None), None).unwrap();
        execute_values_until_wait(&mut run);
        assert_ne!(run.state("C").attempt_id, Some(receipt.attempt_id));
        assert_eq!(run.attempts[0].output, Some(receipt.output));
    }

    #[test]
    fn restart_preserves_success_and_requires_reconciliation_for_claimed_attempt() {
        let (_directory, database, mut run) = fixture(definition(
            vec![value("A"), value("B")],
            vec![edge("AB", &["A"], "B")],
        ));
        run.control(&control(Action::Resume, None), None).unwrap();
        let (accepted, _) = run.claim(false).unwrap().unwrap();
        run.finish(accepted, Some(json!({"accepted":true})), None)
            .unwrap();
        let (uncertain, _) = run.claim(false).unwrap().unwrap();
        save_run(&database, &run).unwrap();
        recover(&database).unwrap();
        assert!(require_reconciled(&database).is_err());
        let mut recovered = get_run(&database, run.id).unwrap();
        assert_eq!(recovered.state("A").attempt_id, Some(accepted));
        assert_eq!(recovered.state("A").output, Some(json!({"accepted":true})));
        assert_eq!(recovered.state("B").status, "interrupted");
        assert!(
            recovered
                .control(&control(Action::Resume, None), None)
                .is_err()
        );
        let mut retry = control(Action::Retry, Some("B"));
        assert!(recovered.control(&retry, None).is_err());
        retry.evidence = Some("Verified no external effect; safe to repeat B".into());
        recovered.control(&retry, None).unwrap();
        save_run(&database, &recovered).unwrap();
        require_reconciled(&database).unwrap();
        recovered
            .control(&control(Action::Resume, None), None)
            .unwrap();
        execute_values_until_wait(&mut recovered);
        assert_eq!(recovered.status, "succeeded");
        assert_eq!(recovered.attempts[1].id, uncertain);
        assert_eq!(recovered.attempts[1].status, "interrupted");
        assert_eq!(
            recovered
                .attempts
                .iter()
                .filter(|attempt| attempt.node_id == "A")
                .count(),
            1
        );
    }

    #[test]
    fn revision_strengthens_unstarted_join_without_replaying_accepted_producer() {
        let (_directory, database, mut run) = fixture(definition(
            vec![value("A"), value("B")],
            vec![edge("AB", &["A"], "B")],
        ));
        run.control(&control(Action::Step, None), None).unwrap();
        let (accepted, _) = run.claim(true).unwrap().unwrap();
        run.finish(accepted, Some(json!({"accepted":true})), None)
            .unwrap();
        let started = run.started_at_ms;
        let mut next = run.definition.clone();
        next.nodes.push(value("X"));
        next.edges[0].sources.push("X".into());
        let revision = revise(
            &database,
            run.workflow_id,
            RevisionInput {
                expected_revision: 1,
                definition: next,
            },
        )
        .unwrap();
        let mut adopt = control(Action::Revise, None);
        adopt.revision = Some(2);
        run.control(&adopt, Some(revision)).unwrap();
        run.control(&control(Action::Resume, None), None).unwrap();
        let (extra, _) = run.claim(false).unwrap().unwrap();
        assert_eq!(run.attempts.last().unwrap().node_id, "X");
        assert_eq!(
            run.context(extra).unwrap()["outputs"]["A"]["attempt_id"],
            json!(accepted)
        );
        assert_eq!(run.context(extra).unwrap()["outputs"]["A"]["revision"], 1);
        run.finish(extra, Some(json!({"extra":true})), None)
            .unwrap();
        execute_values_until_wait(&mut run);
        assert_eq!(
            run.attempts
                .iter()
                .map(|attempt| attempt.node_id.as_str())
                .collect::<Vec<_>>(),
            ["A", "X", "B"]
        );
        assert_eq!(run.started_at_ms, started);
        assert_eq!(run.attempts[0].revision, 1);
        assert_eq!(run.attempts[1].revision, 2);
        let mut weakened = run.definition.clone();
        weakened.edges[0].sources.remove(0);
        let revision = revise(
            &database,
            run.workflow_id,
            RevisionInput {
                expected_revision: 2,
                definition: weakened,
            },
        )
        .unwrap();
        adopt.revision = Some(3);
        assert!(run.control(&adopt, Some(revision)).is_err());
    }

    #[test]
    fn invalidation_resets_transitive_descendants_not_independent_outputs() {
        let graph = definition(
            vec![value("A"), value("B"), value("C"), value("Z")],
            vec![edge("AB", &["A"], "B"), edge("BC", &["B"], "C")],
        );
        let (_directory, _database, mut run) = fixture(graph);
        run.control(&control(Action::Resume, None), None).unwrap();
        execute_values_until_wait(&mut run);
        let retained = run.state("Z").attempt_id;
        let history = serde_json::to_value(&run.attempts).unwrap();
        run.control(&control(Action::Invalidate, Some("A")), None)
            .unwrap();
        assert_eq!(run.state("Z").attempt_id, retained);
        assert_eq!(run.state("Z").status, "succeeded");
        for id in ["A", "B", "C"] {
            assert_eq!(run.state(id).visit, 2);
            assert_eq!(run.state(id).status, "pending");
            assert!(run.state(id).output.is_none());
        }
        assert_eq!(serde_json::to_value(&run.attempts).unwrap(), history);
    }

    #[test]
    fn migration_keeps_plain_task_data_and_pinned_revision_history() {
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("legacy.sqlite3");
        let id = Uuid::new_v4();
        let connection = Connection::open(&database).unwrap();
        connection.execute_batch("CREATE TABLE tasks(id TEXT PRIMARY KEY,title TEXT NOT NULL,description TEXT,status TEXT NOT NULL);").unwrap();
        connection
            .execute(
                "INSERT INTO tasks VALUES (?1,'Legacy task','Preserve me','todo')",
                [id.to_string()],
            )
            .unwrap();
        drop(connection);
        store::test_initialize(&database).unwrap();
        let workflow = create(&database, definition(vec![value("A")], vec![])).unwrap();
        let run = start(&database, workflow.id, StartInput { inputs: json!({}) }).unwrap();
        let mut next = workflow.definition.clone();
        next.nodes.push(value("B"));
        revise(
            &database,
            workflow.id,
            RevisionInput {
                expected_revision: 1,
                definition: next,
            },
        )
        .unwrap();
        store::test_initialize(&database).unwrap();
        assert_eq!(
            store::get(&database, id).unwrap().description.as_deref(),
            Some("Preserve me")
        );
        assert_eq!(get(&database, workflow.id, None).unwrap().revision, 2);
        assert_eq!(
            get_run(&database, run.id).unwrap().definition.nodes.len(),
            1
        );
        assert!(delete(&database, workflow.id).is_err());
    }

    struct NativeExecutor {
        output: &'static str,
    }
    impl TaskExecutor for NativeExecutor {
        fn ready(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn execute(&self, task: Task, _cancellation: Cancellation) -> ExecutionFuture {
            assert!(task.description.as_ref().unwrap().contains("attempt_id"));
            let output = self.output;
            Box::pin(async move { ExecutionResult::success(output) })
        }
        fn cancel(&self, _task: Task) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
    }
    async fn wait_run(queue: &QueueRunner, id: Uuid, status: &str) -> WorkflowRun {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let run = queue.workflow_run(id).await.unwrap();
                if run.status == status {
                    return run;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    async fn wait_persisted_run(database: &Path, id: Uuid, status: &str) -> WorkflowRun {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let run = get_run(database, id).unwrap();
                if run.status == status {
                    return run;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn quota_hold_preserves_workflow_step_budget_and_manual_pause() {
        let (_directory, database, run) = fixture(definition(
            vec![value("first"), value("second")],
            vec![edge("next", &["first"], "second")],
        ));
        let (usage, receiver) = tokio::sync::watch::channel(crate::usage::UsageStatus {
            paused: true,
            ..Default::default()
        });
        let queue = QueueRunner::new(
            database.clone(),
            Arc::new(NativeExecutor { output: "{}" }),
            crate::usage::UsageGuard::from_receiver(receiver),
        );
        let mut held = queue
            .control_workflow(run.id, control(Action::Step, None))
            .await
            .unwrap();
        assert!(held.attempts.is_empty());
        // Shift the persisted clock, rather than sleeping overnight.
        let overnight = 24 * 60 * 60 * 1000;
        held.started_at_ms = held.started_at_ms.map(|start| start - overnight);
        held.usage_wait_started_at_ms =
            held.usage_wait_started_at_ms.map(|start| start - overnight);
        save_run(&database, &held).unwrap();
        assert!(expired_runs(&database).unwrap().is_empty());
        usage.send_modify(|status| status.paused = false);
        let stepped = wait_run(&queue, run.id, "paused").await;
        assert_eq!(stepped.attempts.len(), 1);
        assert_eq!(stepped.nodes[0].status, "succeeded");
        assert_eq!(stepped.nodes[1].status, "ready");
        assert!(stepped.usage_wait_ms >= overnight);
        assert!(!stepped.expired());
        usage.send_modify(|status| status.paused = true);
        let held = queue
            .control_workflow(run.id, control(Action::Resume, None))
            .await
            .unwrap();
        assert_eq!(held.attempts.len(), 1);
        queue
            .control_workflow(run.id, control(Action::Pause, None))
            .await
            .unwrap();
        usage.send_modify(|status| status.paused = false);
        tokio::time::sleep(Duration::from_millis(30)).await;
        let paused = queue.workflow_run(run.id).await.unwrap();
        assert!(paused.paused);
        assert_eq!(paused.attempts.len(), 1);
        queue
            .control_workflow(run.id, control(Action::Resume, None))
            .await
            .unwrap();
        let finished = wait_run(&queue, run.id, "succeeded").await;
        assert_eq!(finished.attempts.len(), 2);
        assert_eq!(finished.attempts[0].id, stepped.attempts[0].id);
        queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn actor_restart_preserves_manual_receipt_and_requires_resume_without_replay() {
        for abrupt in [false, true] {
            let effects = TempDir::new().unwrap();
            let marker = effects.path().join("effects");
            let command = |id: &str| {
                node(
                id,
                Operation::Command {
                    program: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "read context; printf '%s\\n' \"$2\" >> \"$1\"; printf '%s' \"$context\"".into(),
                        "record-effect".into(),
                        marker.to_string_lossy().into_owned(),
                        id.into(),
                    ],
                    cwd: None,
                    timeout_seconds: 5,
                },
            )
            };
            let (_directory, database, run) = fixture(definition(
                vec![
                    command("before"),
                    node(
                        "review",
                        Operation::Manual {
                            prompt: "Review".into(),
                        },
                    ),
                    command("after"),
                ],
                vec![
                    edge("before-review", &["before"], "review"),
                    edge("review-after", &["review"], "after"),
                ],
            ));
            let other =
                start(&database, run.workflow_id, StartInput { inputs: json!({}) }).unwrap();
            let queue = QueueRunner::new(
                database.clone(),
                Arc::new(NativeExecutor { output: "{}" }),
                crate::usage::UsageGuard::disabled(),
            );
            queue
                .control_workflow(run.id, control(Action::Resume, None))
                .await
                .unwrap();
            let waiting = wait_run(&queue, run.id, "waiting").await;
            let receipt = Completion {
                attempt_id: waiting.state("review").attempt_id.unwrap(),
                output: json!({"approved":true}),
                error: None,
            };
            queue.shutdown().await.unwrap();
            if abrupt {
                // The last committed pre-shutdown image is exactly what crash
                // recovery sees; no live worker or external process is retained.
                save_run(&database, &waiting).unwrap();
            }
            let queue = QueueRunner::new(
                database.clone(),
                Arc::new(NativeExecutor { output: "{}" }),
                crate::usage::UsageGuard::disabled(),
            );
            let recovered = queue.workflow_run(run.id).await.unwrap();
            assert!(recovered.paused);
            assert_eq!(recovered.state("review").status, "waiting");
            assert_eq!(
                recovered.state("review").attempt_id,
                Some(receipt.attempt_id)
            );
            assert_eq!(
                recovered.state("review").visit,
                waiting.state("review").visit
            );
            assert_eq!(recovered.started_at_ms, waiting.started_at_ms);
            assert_eq!(recovered.attempts[1].revision, waiting.attempts[1].revision);
            assert!(recovered.attempts[1].finished_at_ms.is_none());
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), "before\n");
            assert!(queue.set_playing(true).await.is_err());
            assert!(
                queue
                    .control_workflow(other.id, control(Action::Resume, None))
                    .await
                    .is_err()
            );
            assert!(
                queue
                    .control_workflow(run.id, control(Action::Resume, None))
                    .await
                    .is_err()
            );
            assert!(
                queue
                    .control_workflow(run.id, control(Action::Step, None))
                    .await
                    .is_err()
            );
            let accepted = queue
                .complete_workflow(run.id, receipt.clone())
                .await
                .unwrap();
            assert!(accepted.paused);
            assert_eq!(accepted.status, "paused");
            assert_eq!(accepted.attempts.len(), 2);
            assert_eq!(
                accepted.state("review").output,
                Some(receipt.output.clone())
            );
            assert!(accepted.state("after").attempt_id.is_none());
            queue.shutdown().await.unwrap();

            let queue = QueueRunner::new(
                database,
                Arc::new(NativeExecutor { output: "{}" }),
                crate::usage::UsageGuard::disabled(),
            );
            let duplicate = queue
                .complete_workflow(run.id, receipt.clone())
                .await
                .unwrap();
            assert_eq!(duplicate.attempts.len(), 2);
            assert!(duplicate.paused);
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), "before\n");
            queue
                .control_workflow(run.id, control(Action::Resume, None))
                .await
                .unwrap();
            let finished = wait_run(&queue, run.id, "succeeded").await;
            assert_eq!(finished.attempts.len(), 3);
            assert_eq!(finished.started_at_ms, waiting.started_at_ms);
            assert_eq!(
                finished.state("after").output.as_ref().unwrap()["outputs"]["review"]["output"],
                receipt.output,
            );
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), "before\nafter\n");
            queue.shutdown().await.unwrap();
        }
    }

    #[test]
    fn dense_provenance_exhaustion_never_leaves_an_unpersistable_completion() {
        let roots: Vec<_> = (0..64).map(|index| format!("r{index:02}")).collect();
        let mut nodes: Vec<_> = roots
            .iter()
            .map(|id| {
                node(
                    id,
                    Operation::Value {
                        value: json!({"approved":false}),
                    },
                )
            })
            .collect();
        nodes.extend((0..64).map(|index| value(&format!("s{index:02}"))));
        let edges = (0..440)
            .map(|index| Edge {
                id: format!("e{index:03}"),
                sources: roots.clone(),
                target: format!("s{:02}", index % 64),
                join: Join::All,
                condition: Some(Condition {
                    node: roots[0].clone(),
                    pointer: "/approved".into(),
                    equals: json!(true),
                }),
                loop_back: false,
            })
            .collect();
        let mut graph = definition(nodes, edges);
        graph.max_steps = 128;
        // This retained pre-limit graph must remain executable/inspectable. New
        // authoring rejects its degree, so seed the historical revision directly.
        let _directory = TempDir::new().unwrap();
        let database = _directory.path().join("legacy-dense.sqlite3");
        store::test_initialize(&database).unwrap();
        let id = Uuid::new_v4();
        connect(&database)
            .unwrap()
            .execute(
                "INSERT INTO workflow_definitions (id,revision,definition) VALUES (?1,1,?2)",
                params![id.to_string(), serde_json::to_string(&graph).unwrap()],
            )
            .unwrap();
        assert_eq!(get(&database, id, None).unwrap().definition, graph);
        let mut run = start(
            &database,
            id,
            StartInput {
                inputs: json!({"evidence":"fixture"}),
            },
        )
        .unwrap();
        let mut exhausted = false;
        for round in 0..8 {
            if round > 0
                && run
                    .control(&control(Action::Invalidate, Some("r00")), None)
                    .is_err()
            {
                exhausted = true;
                break;
            }
            if run.control(&control(Action::Resume, None), None).is_err() {
                exhausted = true;
                break;
            }
            loop {
                let previous = run.attempts.len();
                let Some((attempt, operation)) = run.claim(false).unwrap() else {
                    assert_eq!(run.attempts.len(), previous);
                    exhausted = run.status == "failed";
                    save_run(&database, &run).unwrap();
                    break;
                };
                save_run(&database, &run).unwrap();
                let Operation::Value { value } = operation else {
                    panic!("unexpected operation")
                };
                run.finish(attempt, Some(value), None).unwrap();
                // The accepted result and all graph provenance must fit together.
                save_run(&database, &run).unwrap();
                if run.terminal() {
                    break;
                }
            }
            if exhausted {
                break;
            }
        }
        assert!(exhausted);
        let durable = get_run(&database, run.id).unwrap();
        assert!(
            durable
                .attempts
                .iter()
                .all(|attempt| attempt.finished_at_ms.is_some())
        );
        assert!(durable.nodes.iter().all(|node| node.status != "running"));
        assert_eq!(durable.attempts[0].output, Some(json!({"approved":false})));
        assert!(
            durable
                .attempts
                .iter()
                .all(|attempt| attempt.status == "succeeded")
        );
        assert!(
            durable
                .nodes
                .iter()
                .filter(|node| node.id.starts_with('s'))
                .all(|node| node.attempt_id.is_none())
        );
    }

    #[tokio::test]
    async fn actor_rearms_earlier_paused_deadline_after_cancellation_without_requests() {
        let graph = definition(
            vec![value("first"), value("second")],
            vec![edge("next", &["first"], "second")],
        );
        let (_directory, database, later) = fixture(graph.clone());
        let queue = QueueRunner::new(
            database.clone(),
            Arc::new(NativeExecutor { output: "{}" }),
            crate::usage::UsageGuard::disabled(),
        );
        queue
            .control_workflow(later.id, control(Action::Step, None))
            .await
            .unwrap();
        let later = wait_persisted_run(&database, later.id, "paused").await;
        assert_eq!(later.nodes[0].status, "succeeded");

        let mut earlier_graph = graph;
        earlier_graph.time_limit_seconds = 1;
        let earlier_workflow = queue.create_workflow(earlier_graph).await.unwrap();
        let cancelled = queue
            .start_workflow(earlier_workflow.id, StartInput { inputs: json!({}) })
            .await
            .unwrap();
        queue
            .control_workflow(cancelled.id, control(Action::Step, None))
            .await
            .unwrap();
        wait_persisted_run(&database, cancelled.id, "paused").await;
        queue
            .control_workflow(cancelled.id, control(Action::Cancel, None))
            .await
            .unwrap();
        let earlier = queue
            .start_workflow(earlier_workflow.id, StartInput { inputs: json!({}) })
            .await
            .unwrap();
        queue
            .control_workflow(earlier.id, control(Action::Step, None))
            .await
            .unwrap();
        let paused = wait_persisted_run(&database, earlier.id, "paused").await;
        assert!(paused.deadline_ms().unwrap() < later.deadline_ms().unwrap());
        assert_eq!(paused.nodes[0].status, "succeeded");
        assert!(paused.nodes[1].attempt_id.is_none());

        // Observe storage, not actor requests: no read request can accidentally
        // rearm the deadline or provide the only wakeup after Step released ownership.
        let failed = wait_persisted_run(&database, earlier.id, "failed").await;
        assert!(failed.paused);
        assert_eq!(failed.attempts.len(), 1);
        assert_eq!(failed.nodes[0].output, paused.nodes[0].output);
        assert!(failed.nodes[1].attempt_id.is_none());
        assert_eq!(
            get_run(&database, cancelled.id).unwrap().status,
            "cancelled"
        );
        assert_eq!(get_run(&database, later.id).unwrap().status, "paused");
        queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn actor_recovered_manual_deadline_releases_exclusivity_and_rejects_late_receipt() {
        let mut graph = definition(
            vec![node(
                "C",
                Operation::Manual {
                    prompt: "Decision".into(),
                },
            )],
            vec![],
        );
        graph.time_limit_seconds = 1;
        let (_directory, database, run) = fixture(graph);
        let queue = QueueRunner::new(
            database.clone(),
            Arc::new(NativeExecutor { output: "{}" }),
            crate::usage::UsageGuard::disabled(),
        );
        queue
            .control_workflow(run.id, control(Action::Resume, None))
            .await
            .unwrap();
        let waiting = wait_run(&queue, run.id, "waiting").await;
        assert!(queue.set_playing(true).await.is_err());
        queue.shutdown().await.unwrap();
        let queue = QueueRunner::new(
            database.clone(),
            Arc::new(NativeExecutor { output: "{}" }),
            crate::usage::UsageGuard::disabled(),
        );
        let failed = wait_persisted_run(&database, run.id, "failed").await;
        assert!(failed.attempts[0].finished_at_ms.is_some());
        assert_eq!(failed.attempts[0].id, waiting.attempts[0].id);
        assert_eq!(failed.started_at_ms, waiting.started_at_ms);
        assert!(
            queue
                .complete_workflow(
                    run.id,
                    Completion {
                        attempt_id: waiting.attempts[0].id,
                        output: json!(true),
                        error: None
                    }
                )
                .await
                .is_err()
        );
        queue.set_playing(true).await.unwrap();
        queue.shutdown().await.unwrap();
    }

    #[test]
    fn workflow_authoring_rejects_missing_foreign_and_conflicting_agent_assignments() {
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("named-workflow.sqlite3");
        store::test_initialize(&database).unwrap();
        let project = crate::types::DEFAULT_PROJECT_ID;
        let owner = store::create_managed_agent_in(
            &database,
            project,
            serde_json::from_value(json!({
                "name":"Reviewer", "model":"provider/model", "color":"#123abc",
            }))
            .unwrap(),
        )
        .unwrap();
        let foreign_project = store::test_create_project(&database, "Other".into()).unwrap();
        let foreign_owner = store::create_managed_agent_in(
            &database,
            foreign_project.id,
            serde_json::from_value(json!({
                "name":"Foreign reviewer", "model":"provider/model", "color":"#abcdef",
            }))
            .unwrap(),
        )
        .unwrap();
        let authored = |agent_id, model: Option<&str>| {
            definition(
                vec![node(
                    "review",
                    Operation::Task {
                        task: serde_json::from_value(json!({
                            "title":"Review", "agent_id":agent_id, "model":model,
                        }))
                        .unwrap(),
                    },
                )],
                vec![],
            )
        };
        let workflow = create_in(&database, project, authored(owner.id, None)).unwrap();
        let Operation::Task { task } = &workflow.definition.nodes[0].operation else {
            panic!("expected authored task");
        };
        assert_eq!(task.agent_id, Some(owner.id));
        assert_eq!(task.model.as_deref(), Some(owner.model.as_str()));
        for invalid_definition in [
            authored(Uuid::new_v4(), None),
            authored(foreign_owner.id, None),
            authored(owner.id, Some("provider/other")),
        ] {
            assert!(matches!(
                create_in(&database, project, invalid_definition.clone()),
                Err(WorkflowError::Validation(_))
            ));
            assert!(matches!(
                revise_in(
                    &database,
                    project,
                    workflow.id,
                    RevisionInput {
                        expected_revision: workflow.revision,
                        definition: invalid_definition,
                    }
                ),
                Err(WorkflowError::Validation(_))
            ));
        }
        assert_eq!(
            get_in(&database, project, workflow.id, None)
                .unwrap()
                .revision,
            1
        );
        assert_eq!(list_in(&database, project).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn native_executor_requires_json_not_success_prose() {
        for (output, expected) in [
            ("{\"domain_accepted\":false}", "succeeded"),
            ("Everything looks good", "failed"),
        ] {
            let task: CreateTask =
                serde_json::from_value(json!({"title":"Evaluate","description":"Return evidence"}))
                    .unwrap();
            let (_directory, database, run) = fixture(definition(
                vec![node("native", Operation::Task { task })],
                vec![],
            ));
            let queue = QueueRunner::new(
                database,
                Arc::new(NativeExecutor { output }),
                crate::usage::UsageGuard::disabled(),
            );
            queue
                .control_workflow(run.id, control(Action::Resume, None))
                .await
                .unwrap();
            let completed = wait_run(&queue, run.id, expected).await;
            if expected == "succeeded" {
                assert_eq!(
                    completed.nodes[0].output,
                    Some(json!({"domain_accepted":false}))
                );
            } else {
                assert!(completed.nodes[0].output.is_none());
            }
            queue.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn command_uses_typed_context_and_cancellation_reaps_its_process_group() {
        let directory = TempDir::new().unwrap();
        let marker = directory.path().join("child.pid");
        let operation = Operation::Command {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "read context; printf '%s' \"$context\"".into()],
            cwd: None,
            timeout_seconds: 5,
        };
        let (_fixture, database, run) =
            fixture(definition(vec![node("command", operation)], vec![]));
        let queue = QueueRunner::new(
            database,
            Arc::new(NativeExecutor { output: "{}" }),
            crate::usage::UsageGuard::disabled(),
        );
        queue
            .control_workflow(run.id, control(Action::Resume, None))
            .await
            .unwrap();
        let completed = wait_run(&queue, run.id, "succeeded").await;
        let output = completed.nodes[0].output.as_ref().unwrap();
        assert_eq!(output["attempt_id"], json!(completed.attempts[0].id));
        assert_eq!(output["run_id"], json!(run.id));
        assert_eq!(output["inputs"], json!({"evidence":"fixture"}));
        let graph = definition(
            vec![node(
                "owned",
                Operation::Command {
                    program: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "read context; sleep 60 & echo \"$!\" > \"$1\"; wait".into(),
                        "workflow-child".into(),
                        marker.to_string_lossy().into_owned(),
                    ],
                    cwd: None,
                    timeout_seconds: 30,
                },
            )],
            vec![],
        );
        let workflow = queue.create_workflow(graph).await.unwrap();
        let run = queue
            .start_workflow(workflow.id, StartInput { inputs: json!({}) })
            .await
            .unwrap();
        queue
            .control_workflow(run.id, control(Action::Resume, None))
            .await
            .unwrap();
        let child = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(&marker) {
                    if let Ok(pid) = pid.trim().parse::<u32>() {
                        break pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(queue.set_playing(true).await.is_err());
        let cancelled = queue
            .control_workflow(run.id, control(Action::Cancel, None))
            .await
            .unwrap();
        assert_eq!(cancelled.status, "cancelled");
        assert!(crate::process::ProcessIdentity::read(child).is_none());
        queue.set_playing(true).await.unwrap();
        queue.shutdown().await.unwrap();
    }
}

#[cfg(test)]
mod null_output_regression {
    use super::*;

    #[test]
    fn persisted_null_is_a_typed_result_not_a_missing_predicate() {
        let directory = tempfile::TempDir::new().unwrap();
        let database = directory.path().join("null.sqlite3");
        crate::store::test_initialize(&database).unwrap();
        let definition: WorkflowDefinition = serde_json::from_value(json!({
            "name":"Null result","nodes":[
                {"id":"A","title":"Null","operation":{"type":"value","value":null},"metadata":{}},
                {"id":"B","title":"Consume null","operation":{"type":"value","value":true},"metadata":{}}
            ],"edges":[{"id":"AB","sources":["A"],"target":"B","join":"all",
                "condition":{"node":"A","pointer":"","equals":null},"loop_back":false}],
            "loops":[],"max_steps":2,"time_limit_seconds":60,"metadata":{}
        })).unwrap();
        let workflow = create(&database, definition).unwrap();
        let mut run = start(&database, workflow.id, StartInput { inputs: json!({}) }).unwrap();
        let control = Control {
            action: Action::Resume,
            node_id: None,
            evidence: None,
            revision: None,
        };
        run.control(&control, None).unwrap();
        let (attempt, _) = run.claim(false).unwrap().unwrap();
        run.finish(attempt, Some(Value::Null), None).unwrap();
        save_run(&database, &run).unwrap();
        let mut reloaded = get_run(&database, run.id).unwrap();
        let (attempt, _) = reloaded.claim(false).unwrap().unwrap();
        assert_eq!(reloaded.attempts.last().unwrap().node_id, "B");
        reloaded.finish(attempt, Some(json!(true)), None).unwrap();
        assert_eq!(reloaded.status, "succeeded");
    }
}
