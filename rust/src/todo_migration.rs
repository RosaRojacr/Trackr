//! Persistence-only legacy task-kind conversion. Never traverse arbitrary user JSON or raw evidence.
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::types::{TaskConfig, TodoItemDefinition, TodoItemExecution, TodoPhaseDefinition};

type Result<T, E = serde_json::Error> = std::result::Result<T, E>;

fn invalid(message: &str) -> serde_json::Error {
    <serde_json::Error as serde::de::Error>::custom(message)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyConfig {
    #[serde(rename = "type")]
    kind: String,
    steps: Vec<TodoItemExecution>,
}

enum Owner<'a> {
    Task(Uuid),
    Node(Uuid, &'a str),
}

// Length-delimited components and sorted object keys make identity independent of
// JSON whitespace/key ordering, but sensitive to the entire ordered definition.
fn component(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}
fn canonical(value: &Value, hash: &mut Sha256) {
    match value {
        Value::Object(object) => {
            hash.update(b"object");
            hash.update((object.len() as u64).to_be_bytes());
            let mut keys: Vec<_> = object.keys().collect();
            keys.sort_unstable();
            for key in keys {
                component(hash, key.as_bytes());
                canonical(&object[key], hash);
            }
        }
        Value::Array(array) => {
            hash.update(b"array");
            hash.update((array.len() as u64).to_be_bytes());
            for value in array {
                canonical(value, hash);
            }
        }
        _ => component(hash, value.to_string().as_bytes()),
    }
}
fn identity(seed: &Sha256, discriminator: &[u8], index: usize) -> Uuid {
    let mut hash = seed.clone();
    component(&mut hash, discriminator);
    hash.update((index as u64).to_be_bytes());
    let digest = hash.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}
fn config(value: &mut Value, owner: Owner<'_>) -> Result<bool> {
    if value.get("type").and_then(Value::as_str) != Some("meta_task") {
        return Ok(false);
    }
    let legacy: LegacyConfig = serde_json::from_value(value.clone())?;
    if legacy.kind != "meta_task" {
        return Err(invalid("Invalid legacy configuration kind"));
    }
    let mut seed = Sha256::new();
    component(&mut seed, b"herdr-trackr/meta-to-todo/v4");
    match owner {
        Owner::Task(id) => {
            component(&mut seed, b"task");
            component(&mut seed, id.as_bytes());
        }
        Owner::Node(id, node) => {
            component(&mut seed, b"workflow-node");
            component(&mut seed, id.as_bytes());
            component(&mut seed, node.as_bytes());
        }
    }
    canonical(value, &mut seed);
    let phases = if legacy.steps.is_empty() {
        vec![]
    } else {
        let items = legacy
            .steps
            .into_iter()
            .enumerate()
            .map(|(index, execution)| {
                let mut content = format!("{}. {}", index + 1, execution.instructions);
                // Native selectors reject NUL, although legacy execution instructions allowed it.
                if content.contains('\0') {
                    content = content.replace('\0', "\\u0000");
                }
                TodoItemDefinition {
                    id: identity(&seed, b"item", index),
                    content,
                    execution: Some(execution),
                }
            })
            .collect();
        vec![TodoPhaseDefinition {
            id: identity(&seed, b"phase", 0),
            title: "Configured work".into(),
            items,
        }]
    };
    // Preserve instructions/model byte-for-byte; normalization is an authoring operation,
    // not a persistence migration. Existing ingress validation still checks the result.
    *value = serde_json::to_value(TaskConfig::TodoList { phases })?;
    Ok(true)
}
fn uuid(value: Option<&Value>) -> Result<Uuid> {
    value
        .and_then(Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| invalid("Legacy Todo configuration is missing its owner UUID"))
}
fn is_legacy_task(value: &Value) -> bool {
    matches!(
        value.get("task_kind").and_then(Value::as_str),
        Some("meta_task" | "todo_list")
    ) || value
        .get("task_config")
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str)
        == Some("meta_task")
}
fn owned_task(value: &mut Value, owner: Owner<'_>) -> Result<bool> {
    if !is_legacy_task(value) {
        return Ok(false);
    }
    if value["task_kind"] == "todo_list" {
        let configuration = value
            .get("task_config")
            .ok_or_else(|| invalid("Missing legacy checklist configuration"))?;
        if !matches!(
            serde_json::from_value::<TaskConfig>(configuration.clone())?,
            TaskConfig::TodoList { .. }
        ) {
            return Err(invalid("Inconsistent legacy checklist configuration"));
        }
        value["task_kind"] = json!("standard");
        return Ok(true);
    }
    let configuration = value
        .get_mut("task_config")
        .ok_or_else(|| invalid("Missing legacy task configuration"))?;
    if !config(configuration, owner)? {
        return Err(invalid("Inconsistent legacy task configuration"));
    }
    value["task_kind"] = json!("standard");
    Ok(true)
}
fn task(value: &mut Value) -> Result<bool> {
    if !is_legacy_task(value) {
        return Ok(false);
    }
    let owner = uuid(value.get("id"))?;
    owned_task(value, Owner::Task(owner))
}
fn node(value: &mut Value, workflow: Option<Uuid>) -> Result<bool> {
    let Some(operation) = value.get("operation") else {
        return Ok(false);
    };
    if operation.get("type").and_then(Value::as_str) != Some("task")
        || !operation.get("task").is_some_and(is_legacy_task)
    {
        return Ok(false);
    }
    let workflow = workflow
        .ok_or_else(|| invalid("Legacy node configuration is missing its workflow UUID"))?;
    let node = value
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("Legacy node configuration is missing its scoped node ID"))?
        .to_owned();
    owned_task(
        &mut value["operation"]["task"],
        Owner::Node(workflow, &node),
    )
}
fn definition(value: &mut Value, workflow: Option<Uuid>) -> Result<bool> {
    let mut changed = false;
    if let Some(nodes) = value.get_mut("nodes").and_then(Value::as_array_mut) {
        for item in nodes {
            changed |= node(item, workflow)?;
        }
    }
    Ok(changed)
}
fn run(value: &mut Value) -> Result<bool> {
    let workflow = value
        .get("workflow_id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok());
    match value.get_mut("definition") {
        Some(value) => definition(value, workflow),
        None => Ok(false),
    }
}
fn decision(value: &mut Value) -> Result<bool> {
    let workflow = value
        .get("context")
        .and_then(|value| value.get("workflow_id"))
        .or_else(|| {
            value
                .get("source")
                .and_then(|value| value.get("workflow_id"))
        })
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok());
    let Some(context) = value.get_mut("context") else {
        return Ok(false);
    };
    let mut changed = false;
    if let Some(source) = context.get_mut("source") {
        changed |= task(source)?;
        changed |= node(source, workflow)?;
    }
    if let Some(progress) = context.get_mut("progress").and_then(Value::as_array_mut) {
        for item in progress {
            changed |= task(item)?;
        }
    }
    if let Some(targets) = context.get_mut("targets").and_then(Value::as_array_mut) {
        for item in targets {
            changed |= node(item, workflow)?;
        }
    }
    Ok(changed)
}
fn data(value: &mut Value) -> Result<bool> {
    let mut changed = false;
    for (collection, payload, migrate) in [
        ("tasks", "task", task as fn(&mut Value) -> Result<bool>),
        ("task_history", "snapshot", task),
        ("decisions", "snapshot", decision),
        ("decision_events", "snapshot", decision),
        ("runs", "snapshot", run),
    ] {
        if let Some(rows) = value.get_mut(collection).and_then(Value::as_array_mut) {
            for row in rows {
                if let Some(item) = row.get_mut(payload) {
                    changed |= migrate(item)?;
                }
            }
        }
    }
    if let Some(rows) = value.get_mut("workflows").and_then(Value::as_array_mut) {
        for row in rows {
            let workflow = row
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok());
            if let Some(value) = row.get_mut("definition") {
                changed |= definition(value, workflow)?;
            }
        }
    }
    Ok(changed)
}
fn archive(value: &mut Value) -> Result<bool> {
    match value.get_mut("data") {
        Some(value) => data(value),
        None => Ok(false),
    }
}

pub(crate) fn saved_project(value: &mut Value) -> Result<()> {
    if value.get("format").and_then(Value::as_str) != Some("herdr-trackr-project")
        || !matches!(value.get("version").and_then(Value::as_u64), Some(3..=5))
    {
        return Ok(());
    }
    archive(value)?;
    if let Some(archives) = value.get_mut("archives").and_then(Value::as_array_mut) {
        for item in archives {
            archive(item)?;
        }
    }
    value["version"] = json!(6);
    Ok(())
}
fn sql_error(error: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(error))
}

/// Validate while the retired scalar kind still distinguishes a missing plan
/// from ordinary Standard work. Return only the configurations to rewrite.
pub(crate) fn legacy_task_configs(db: &Connection) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut query = db.prepare(
        "SELECT rowid,id,task_kind,task_config_json FROM tasks
         WHERE task_kind IN ('meta_task','todo_list') ORDER BY rowid",
    )?;
    let mut rows = query.query([])?;
    let mut rewrites = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(1)?;
        let kind: String = row.get(2)?;
        let raw: Option<String> = row.get(3)?;
        let parsed = (|| -> Result<Option<String>> {
            let raw = raw.as_deref().ok_or_else(|| invalid("missing task configuration"))?;
            if kind == "todo_list" {
                if !matches!(serde_json::from_str::<TaskConfig>(raw)?, TaskConfig::TodoList { .. }) {
                    return Err(invalid("expected a Todo list configuration"));
                }
                return Ok(None);
            }
            let mut value = serde_json::from_str(raw)?;
            let owner = Uuid::parse_str(&id).map_err(|_| invalid("invalid owner UUID"))?;
            if !config(&mut value, Owner::Task(owner))? {
                return Err(invalid("expected a Meta task configuration"));
            }
            Ok(Some(value.to_string()))
        })()
        .map_err(|error| sql_error(invalid(&format!("Legacy {kind} task {id}: {error}"))))?;
        if let Some(rewritten) = parsed {
            rewrites.push((row.get(0)?, rewritten));
        }
    }
    Ok(rewrites)
}

/// Called inside store's IMMEDIATE transaction, after legacy authority evidence is captured.
/// The tasks CHECK and scalar kind have already been replaced in this same transaction.
pub(crate) fn stored_json(db: &Connection) -> rusqlite::Result<()> {
    for (table, column, owner_column) in [
        ("tasks", "task_config_json", "id"),
        ("workflow_definitions", "definition", "id"),
        ("workflow_runs", "snapshot", "NULL"),
        ("afk_task_deletions", "task_json", "NULL"),
        ("connection_task_history", "snapshot", "NULL"),
        ("connection_decisions", "snapshot", "NULL"),
        ("connection_decision_events", "snapshot", "NULL"),
        ("project_import_archives", "snapshot", "NULL"),
    ] {
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )?;
        if !exists {
            continue;
        }
        let rows = db.prepare(&format!("SELECT rowid,{column},{owner_column} FROM {table} WHERE instr({column},'meta_task')>0 OR instr({column},'todo_list')>0"))?
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (rowid, raw, owner) in rows {
            let mut value: Value = serde_json::from_str(&raw).map_err(sql_error)?;
            let changed = match table {
                "tasks" if value["type"] == "todo_list" =>
                    serde_json::from_value::<TaskConfig>(value.take()).map(|_| false),
                "tasks" => config(
                    &mut value,
                    Owner::Task(
                        Uuid::parse_str(owner.as_deref().unwrap_or("")).map_err(sql_error)?,
                    ),
                ),
                "workflow_definitions" => definition(
                    &mut value,
                    owner.as_deref().and_then(|id| Uuid::parse_str(id).ok()),
                ),
                "workflow_runs" => run(&mut value),
                "afk_task_deletions" | "connection_task_history" => task(&mut value),
                "connection_decisions" | "connection_decision_events" => decision(&mut value),
                "project_import_archives" => archive(&mut value),
                _ => unreachable!(),
            }
            .map_err(sql_error)?;
            if changed {
                db.execute(
                    &format!("UPDATE {table} SET {column}=?1 WHERE rowid=?2"),
                    params![value.to_string(), rowid],
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ExecutionState, MAX_TODO_ITEM_BYTES, Status, Task};

    fn legacy_task(id: Uuid, instructions: &str) -> Value {
        json!({
            "id":id,"title":"Legacy work","description":"meta_task","model":"provider/root",
            "task_kind":"meta_task","task_config":{"type":"meta_task","steps":[
                {"instructions":instructions,"agent":"scout","model":"provider/exact"},
                {"instructions":instructions,"agent":"security_reviewer","model":"provider/second"}
            ]},
            "status":"doing","execution_state":"running","execution_output":"{\"type\":\"meta_task\",\"steps\":[]}",
            "subtasks":["MetaStep01"],"context_spaces":[]
        })
    }
    fn legacy_node(instructions: &str) -> Value {
        let mut task = legacy_task(Uuid::new_v4(), instructions);
        for key in [
            "id",
            "status",
            "execution_state",
            "execution_output",
            "subtasks",
            "context_spaces",
        ] {
            task.as_object_mut().unwrap().remove(key);
        }
        json!({"id":"scoped/node-文字","title":"Work","operation":{"type":"task","task":task},"metadata":{}})
    }
    fn task_config(value: &Value) -> TaskConfig {
        serde_json::from_value(value["task_config"].clone()).unwrap()
    }

    #[test]
    fn retired_todo_kind_migrates_without_losing_plan_or_native_provenance() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("todo-kind.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE tasks (
            id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT,
            task_kind TEXT NOT NULL CHECK(task_kind IN ('standard','todo_list','agentic_loop','prompt_user_to_complete_task','ask_user')),
            task_config_json TEXT, status TEXT NOT NULL, execution_state TEXT NOT NULL,
            execution_output TEXT, subtasks_json TEXT NOT NULL, ordering_position INTEGER NOT NULL,
            native_source_json TEXT
        );").unwrap();
        let configured = Uuid::new_v4();
        let observed = Uuid::new_v4();
        let plan = json!({"type":"todo_list","phases":[{
            "id":Uuid::new_v4(),"title":"Existing work","items":[{
                "id":Uuid::new_v4(),"content":"Keep  exact\ninstructions","execution":null
            }]
        }]});
        let source = crate::types::NativeTaskSource {
            agent_deleted: false,
            endpoint: "/disposable/native.sock".into(),
            workspace_durable_id: Uuid::new_v4(),
            session_id: "session".into(),
            prompt_id: "prompt".into(),
            session_file: "/disposable/native.jsonl".into(),
            agent_id: "pane".into(),
            tab_id: "tab".into(),
            agent_name: "Native OMP".into(),
            activity: crate::types::NativeTaskActivity::Idle,
            diagnostic: None,
            todo: None,
            steering: false,
            parent_prompt_id: None,
        };
        let mut legacy_source = serde_json::to_value(&source).unwrap();
        let legacy_source = legacy_source.as_object_mut().unwrap();
        legacy_source.remove("steering");
        legacy_source.remove("parent_prompt_id");
        db.execute("INSERT INTO tasks VALUES (?1,'Existing plan','Exact plan','todo_list',?2,'todo','idle',NULL,'[]',7,NULL)",
            params![configured.to_string(), plan.to_string()]).unwrap();
        db.execute("INSERT INTO tasks VALUES (?1,'OMP Prompt - Nov 4, 14:32','Exact native prompt','standard',NULL,'done','succeeded','Native result','[]',8,?2)",
            params![observed.to_string(), serde_json::to_string(&legacy_source).unwrap()]).unwrap();
        crate::store::initialize(&path).unwrap();
        let task = crate::store::get(&path, configured).unwrap();
        assert_eq!(task.task_kind, crate::types::TaskKind::Standard);
        assert_eq!(serde_json::to_value(&task.task_config).unwrap(), plan);
        let native = crate::store::get(&path, observed).unwrap();
        assert_eq!(native.native_source, Some(source));
        assert_eq!(native.execution_output.as_deref(), Some("Native result"));
        assert_eq!(
            crate::store::list(&path)
                .unwrap()
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            [configured, observed]
        );
        crate::store::initialize(&path).unwrap();
        assert_eq!(crate::store::get(&path, configured).unwrap(), task);
        assert_eq!(crate::store::get(&path, observed).unwrap(), native);
        assert!(
            db.execute(
                "UPDATE tasks SET task_kind='todo_list' WHERE id=?1",
                [configured.to_string()]
            )
            .is_err()
        );
    }

    #[test]
    fn v5_save_converts_owned_task_kinds_without_rewriting_checklists_or_evidence() {
        let mut task = legacy_task(Uuid::new_v4(), "Retain exact assignment");
        super::task(&mut task).unwrap();
        task["task_kind"] = json!("todo_list");
        let mut node = legacy_node("Retain node plan");
        let workflow = Uuid::new_v4();
        super::node(&mut node, Some(workflow)).unwrap();
        node["operation"]["task"]["task_kind"] = json!("todo_list");
        let mut snapshot = json!({
            "format":"herdr-trackr-project","version":5,
            "data":{"tasks":[{"task":task}],
                "workflows":[{"id":workflow,"definition":{"nodes":[node],"metadata":task}}],
                "task_history":[{"snapshot":task}],
                "todos":{"raw_evidence":task}},
            "archives":[{"data":{"tasks":[{"task":task}]}}]
        });
        saved_project(&mut snapshot).unwrap();
        let converted = &snapshot["data"]["tasks"][0]["task"];
        assert_eq!(converted["task_kind"], "standard");
        assert_eq!(converted["task_config"], task["task_config"]);
        assert_eq!(
            snapshot["data"]["workflows"][0]["definition"]["nodes"][0]["operation"]["task"]["task_kind"],
            "standard"
        );
        assert_eq!(
            snapshot["data"]["workflows"][0]["definition"]["metadata"],
            task
        );
        assert_eq!(snapshot["data"]["todos"]["raw_evidence"], task);
        assert_eq!(snapshot["data"]["task_history"][0]["snapshot"], *converted);
        assert_eq!(
            snapshot["archives"][0]["data"]["tasks"][0]["task"],
            *converted
        );
        let once = snapshot.clone();
        saved_project(&mut snapshot).unwrap();
        assert_eq!(snapshot, once);
    }

    #[test]
    fn duplicate_unicode_instructions_are_lossless_bounded_and_identity_stable() {
        let instructions = "𐐷".repeat(5000);
        let original = legacy_task(Uuid::new_v4(), &instructions);
        let mut first = original.clone();
        assert!(task(&mut first).unwrap());
        let config = task_config(&first);
        config.clone().normalize().unwrap();
        let TaskConfig::TodoList { phases } = config else {
            panic!()
        };
        assert_eq!(phases[0].items.len(), 2);
        assert_ne!(phases[0].items[0].id, phases[0].items[1].id);
        for (index, item) in phases[0].items.iter().enumerate() {
            assert_eq!(item.content, format!("{}. {instructions}", index + 1));
            assert!(item.content.len() <= MAX_TODO_ITEM_BYTES);
            assert_eq!(
                serde_json::to_value(item.execution.as_ref().unwrap()).unwrap(),
                original["task_config"]["steps"][index]
            );
        }
        let mut same = original.clone();
        task(&mut same).unwrap();
        assert_eq!(first, same);
        assert!(!task(&mut same).unwrap());
        let mut changed = original.clone();
        changed["task_config"]["steps"][1]["model"] = json!("provider/different");
        task(&mut changed).unwrap();
        assert_ne!(
            changed["task_config"]["phases"][0]["id"],
            first["task_config"]["phases"][0]["id"]
        );
        let mut other_owner = original;
        other_owner["id"] = json!(Uuid::new_v4());
        task(&mut other_owner).unwrap();
        assert_ne!(other_owner["task_config"], first["task_config"]);

        let nul = "\0".repeat(5000);
        let mut nul_task = legacy_task(Uuid::new_v4(), &nul);
        task(&mut nul_task).unwrap();
        let TaskConfig::TodoList { phases } = task_config(&nul_task) else {
            panic!()
        };
        assert_eq!(
            phases[0].items[0].content,
            format!("1. {}", "\\u0000".repeat(5000))
        );
        assert_eq!(
            phases[0].items[0].execution.as_ref().unwrap().instructions,
            nul
        );
        assert!(phases[0].items[0].content.len() <= MAX_TODO_ITEM_BYTES);
        let mut empty = legacy_task(Uuid::new_v4(), "Unused");
        empty["task_config"]["steps"] = json!([]);
        task(&mut empty).unwrap();
        assert_eq!(
            empty["task_config"],
            json!({"type":"todo_list","phases":[]})
        );
    }

    #[test]
    fn expanded_workflow_definitions_keep_full_text_without_expanding_arbitrary_values() {
        let instructions = "x".repeat(5000);
        let nodes: Vec<_> = (0..18)
            .map(|index| {
                let mut node = legacy_node(&instructions);
                node["id"] = json!(format!("work-{index}"));
                node
            })
            .collect();
        let mut value = json!({"name":"Expanded legacy workflow","nodes":nodes,"edges":[],"loops":[],
            "max_steps":18,"time_limit_seconds":60,"metadata":{}});
        assert!(
            crate::types::serialized_json_size(&value).unwrap()
                < crate::workflow::MAX_CONTEXT_BYTES
        );
        definition(&mut value, Some(Uuid::new_v4())).unwrap();
        assert!(
            crate::types::serialized_json_size(&value).unwrap()
                > crate::workflow::MAX_CONTEXT_BYTES
        );
        let mut migrated: crate::workflow::WorkflowDefinition =
            serde_json::from_value(value).unwrap();
        migrated.validate().unwrap();
        for node in &migrated.nodes {
            let crate::workflow::Operation::Task { task } = &node.operation else {
                panic!()
            };
            let Some(TaskConfig::TodoList { phases }) = &task.task_config else {
                panic!()
            };
            assert_eq!(
                phases[0].items[0].execution.as_ref().unwrap().instructions,
                instructions
            );
        }
        migrated.nodes[0].operation = crate::workflow::Operation::Value {
            value: json!("x".repeat(crate::workflow::MAX_JSON_BYTES)),
        };
        assert!(migrated.validate().is_err());
    }

    #[test]
    fn saves_convert_only_owned_fields_with_corresponding_historical_identity() {
        let task = legacy_task(Uuid::new_v4(), "Repeat exactly");
        let workflow = Uuid::new_v4();
        let node = legacy_node("Workflow instructions");
        let raw = json!({"task_kind":"meta_task","task_config":{"type":"meta_task","steps":[]}});
        let definition = json!({"nodes":[node,{"id":"raw","operation":{"type":"value","value":raw},"metadata":raw}],"metadata":raw});
        let data = json!({
            "tasks":[{"task":task}],"task_history":[{"snapshot":task}],
            "workflows":[{"id":workflow,"revision":1,"definition":definition},{"id":workflow,"revision":2,"definition":definition}],
            "runs":[{"snapshot":{"workflow_id":workflow,"definition":definition,"status":"running","inputs":raw,"attempts":[{"output":raw}]}}],
            "decisions":[{"snapshot":{"context":{"source":task,"progress":[task],"outputs":raw},"message":raw.to_string()}}],
            "decision_events":[{"snapshot":{"context":{"workflow_id":workflow,"source":node,"targets":[node],"inputs":raw}},"evidence":raw.to_string()}],
            "binding_history":{"audit":raw},"todos":raw
        });
        let mut snapshot = json!({"format":"herdr-trackr-project","version":3,"data":data,"archives":[{"data":data}]});
        saved_project(&mut snapshot).unwrap();
        let data = &snapshot["data"];
        let task_config = &data["tasks"][0]["task"]["task_config"];
        assert_eq!(
            &data["task_history"][0]["snapshot"]["task_config"],
            task_config
        );
        assert_eq!(
            &data["decisions"][0]["snapshot"]["context"]["source"]["task_config"],
            task_config
        );
        assert_eq!(
            &data["decisions"][0]["snapshot"]["context"]["progress"][0]["task_config"],
            task_config
        );
        let workflow_config =
            &data["workflows"][0]["definition"]["nodes"][0]["operation"]["task"]["task_config"];
        for config in [
            &data["workflows"][1]["definition"]["nodes"][0]["operation"]["task"]["task_config"],
            &data["runs"][0]["snapshot"]["definition"]["nodes"][0]["operation"]["task"]["task_config"],
            &data["decision_events"][0]["snapshot"]["context"]["source"]["operation"]["task"]["task_config"],
            &data["decision_events"][0]["snapshot"]["context"]["targets"][0]["operation"]["task"]["task_config"],
        ] {
            assert_eq!(config, workflow_config);
        }
        assert_eq!(snapshot["archives"][0]["data"], *data);
        assert_eq!(
            data["workflows"][0]["definition"]["nodes"][1]["operation"]["value"],
            raw
        );
        assert_eq!(data["workflows"][0]["definition"]["metadata"], raw);
        assert_eq!(data["runs"][0]["snapshot"]["inputs"], raw);
        assert_eq!(data["runs"][0]["snapshot"]["attempts"][0]["output"], raw);
        assert_eq!(data["decisions"][0]["snapshot"]["context"]["outputs"], raw);
        assert_eq!(data["decision_events"][0]["evidence"], raw.to_string());
        assert_eq!(data["binding_history"]["audit"], raw);
        assert_eq!(data["todos"], raw);
        let migrated: Task = serde_json::from_value(data["tasks"][0]["task"].clone()).unwrap();
        assert_eq!(migrated.execution_state, ExecutionState::Running);
        assert_eq!(migrated.status, Status::Doing);
        assert_eq!(migrated.subtasks, ["MetaStep01"]);
        assert_eq!(
            migrated.execution_output,
            task["execution_output"].as_str().map(str::to_owned)
        );
        let once = snapshot.clone();
        saved_project(&mut snapshot).unwrap();
        assert_eq!(snapshot, once);
    }

    #[test]
    fn startup_migrates_all_owned_rows_atomically_without_rewriting_audit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("legacy.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE tasks (
            id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT, task_kind TEXT NOT NULL CHECK(task_kind IN ('standard','meta_task')),
            task_config_json TEXT, status TEXT NOT NULL, execution_state TEXT NOT NULL, execution_output TEXT, subtasks_json TEXT NOT NULL
        ); CREATE TABLE afk_task_deletions (
            task_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, task_json TEXT NOT NULL, position INTEGER NOT NULL, deleted_at_ms INTEGER NOT NULL
        );").unwrap();
        crate::workflow::initialize(&db).unwrap();
        crate::routing::initialize(&db).unwrap();
        crate::project_saves::initialize(&db).unwrap();
        let id = Uuid::new_v4();
        let task = legacy_task(id, "Exact repeated work");
        let raw = task.to_string();
        db.execute("INSERT INTO tasks(id,title,task_kind,task_config_json,status,execution_state,execution_output,subtasks_json) VALUES (?1,'Legacy work','meta_task',?2,'doing','running',?3,'[\"MetaStep01\"]')",
            params![id.to_string(), task["task_config"].to_string(), task["execution_output"].as_str()]).unwrap();
        db.execute(
            "INSERT INTO afk_task_deletions VALUES (?1,?2,?3,0,1)",
            params![id.to_string(), Uuid::nil().to_string(), raw],
        )
        .unwrap();
        db.execute(
            "INSERT INTO connection_task_history VALUES (1,?1,?2,?3)",
            params![Uuid::new_v4().to_string(), id.to_string(), raw],
        )
        .unwrap();
        let workflow = Uuid::new_v4();
        let definition = json!({"nodes":[legacy_node("Workflow copy")]});
        for revision in [1, 2] {
            db.execute(
                "INSERT INTO workflow_definitions(id,revision,definition) VALUES (?1,?2,?3)",
                params![workflow.to_string(), revision, definition.to_string()],
            )
            .unwrap();
        }
        let run = json!({"workflow_id":workflow,"definition":definition,"status":"running","outputs":task});
        db.execute("INSERT INTO workflow_runs(id,workflow_id,revision,status,snapshot) VALUES (?1,?2,1,'running',?3)",
            params![Uuid::new_v4().to_string(), workflow.to_string(), run.to_string()]).unwrap();
        let decision = json!({"context":{"workflow_id":workflow,"source":definition["nodes"][0],"targets":[definition["nodes"][0]],"progress":[task]},"message":raw});
        db.execute("INSERT INTO connection_decisions(id,connection_id,status,snapshot) VALUES (?1,?2,'evaluating',?3)",
            params![Uuid::new_v4().to_string(), Uuid::new_v4().to_string(), decision.to_string()]).unwrap();
        db.execute(
            "INSERT INTO connection_decision_events VALUES (1,?1,?2,?3)",
            params![Uuid::new_v4().to_string(), decision.to_string(), raw],
        )
        .unwrap();
        let archive = json!({"data":{"tasks":[{"task":task}],"workflows":[{"id":workflow,"definition":definition}],"binding_history":task}});
        db.execute(
            "INSERT INTO project_import_archives VALUES (?1,1,?2)",
            params![Uuid::nil().to_string(), archive.to_string()],
        )
        .unwrap();
        crate::store::initialize(&path).unwrap();
        let live = crate::store::get(&path, id).unwrap();
        assert_eq!(live.execution_state, ExecutionState::Running);
        assert_eq!(live.status, Status::Doing);
        assert_eq!(live.subtasks, ["MetaStep01"]);
        let migrated_config = serde_json::to_value(live.task_config).unwrap();
        for (table, column) in [
            ("afk_task_deletions", "task_json"),
            ("connection_task_history", "snapshot"),
        ] {
            let value: String = db
                .query_row(&format!("SELECT {column} FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            let value: Value = serde_json::from_str(&value).unwrap();
            assert_eq!(value["task_config"], migrated_config);
            assert_eq!(value["execution_output"], task["execution_output"]);
        }
        let read_value = |sql: &str| -> Value {
            let raw: String = db.query_row(sql, [], |row| row.get(0)).unwrap();
            serde_json::from_str(&raw).unwrap()
        };
        let definition = read_value("SELECT definition FROM workflow_definitions WHERE revision=1");
        assert_eq!(
            definition,
            read_value("SELECT definition FROM workflow_definitions WHERE revision=2")
        );
        assert_eq!(
            definition,
            read_value("SELECT snapshot FROM workflow_runs")["definition"]
        );
        for table in ["connection_decisions", "connection_decision_events"] {
            let decision = read_value(&format!("SELECT snapshot FROM {table}"));
            assert_eq!(decision["context"]["source"], definition["nodes"][0]);
            assert_eq!(decision["context"]["targets"][0], definition["nodes"][0]);
            assert_eq!(
                decision["context"]["progress"][0]["task_config"],
                migrated_config
            );
        }
        let archived = read_value("SELECT snapshot FROM project_import_archives");
        assert_eq!(
            archived["data"]["tasks"][0]["task"]["task_config"],
            migrated_config
        );
        assert_eq!(archived["data"]["binding_history"], task);
        let audit: String = db
            .query_row("SELECT audit FROM project_workspace_bindings", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(audit.contains("meta_task"));
        let evidence: String = db
            .query_row(
                "SELECT evidence FROM connection_decision_events",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(evidence, raw);
        let before: String = db
            .query_row("SELECT task_config_json FROM tasks", [], |row| row.get(0))
            .unwrap();
        crate::store::initialize(&path).unwrap();
        let after: String = db
            .query_row("SELECT task_config_json FROM tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(after, before);
        assert_eq!(
            db.query_row("SELECT audit FROM project_workspace_bindings", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
            audit
        );
        assert!(
            db.execute("UPDATE tasks SET task_kind='meta_task'", [])
                .is_err()
        );
    }

    #[test]
    fn malformed_conversion_rolls_back_schema_and_earlier_rows() {
        for (kind, config) in [
            ("meta_task", Some(r#"{"type":"meta_task","steps":[{"instructions":"Keep","agent":"scout"}]}"#)),
            ("meta_task", None),
            ("todo_list", Some(r#"{"type":"standard"}"#)),
            ("todo_list", Some(r#"{"type":"todo_list"}"#)),
        ] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("rollback.db");
            let db = Connection::open(&path).unwrap();
            db.execute_batch("CREATE TABLE tasks (
                id TEXT PRIMARY KEY,title TEXT NOT NULL,description TEXT,
                task_kind TEXT CHECK(task_kind IN ('meta_task','todo_list')),task_config_json TEXT,status TEXT NOT NULL
            );").unwrap();
            let valid_id = Uuid::new_v4();
            let valid = legacy_task(valid_id, "Keep before failure")["task_config"].to_string();
            let bad_id = Uuid::new_v4();
            db.execute(
                "INSERT INTO tasks VALUES (?1,'Valid',NULL,'meta_task',?2,'todo'),(?3,'Malformed',NULL,?4,?5,'todo')",
                params![valid_id.to_string(), valid, bad_id.to_string(), kind, config],
            ).unwrap();
            let schema = || {
                db.prepare("SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name").unwrap()
                    .query_map([], |row| row.get::<_, String>(0)).unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>().unwrap()
            };
            let before = schema();
            let error = crate::store::initialize(&path).unwrap_err().to_string();
            assert!(error.contains(&format!("Legacy {kind} task {bad_id}:")), "{error}");
            assert_eq!(schema(), before);
            assert_eq!(db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0)).unwrap(), 0);
            let rows = db.prepare("SELECT task_kind,task_config_json FROM tasks ORDER BY rowid").unwrap()
                .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))).unwrap()
                .collect::<rusqlite::Result<Vec<_>>>().unwrap();
            assert_eq!(rows, [("meta_task".into(), Some(valid)), (kind.into(), config.map(str::to_owned))]);
        }
    }
}
