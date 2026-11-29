use rusqlite::{Connection, params};
use serde_json::Value;

// Legacy spellings are accepted only at versioned persistence boundaries, never
// as aliases in the current HTTP, MCP, CLI, or task configuration contracts.
fn rename_kind(value: &mut Value) -> bool {
    let replacement = match value.as_str() {
        Some("human_task") => "prompt_user_to_complete_task",
        Some("human_dialog") => "ask_user",
        _ => return false,
    };
    *value = Value::String(replacement.into());
    true
}

fn field(value: &mut Value, key: &str) -> bool {
    value.get_mut(key).is_some_and(rename_kind)
}

fn task(value: &mut Value) -> bool {
    let mut changed = field(value, "task_kind");
    if let Some(config) = value.get_mut("task_config") {
        changed |= field(config, "type");
    }
    changed
}

fn decision(value: &mut Value) -> bool {
    let Some(context) = value.get_mut("context") else {
        return false;
    };
    let mut changed = context.get_mut("source").is_some_and(task);
    if let Some(progress) = context.get_mut("progress").and_then(Value::as_array_mut) {
        for item in progress {
            changed |= task(item);
        }
    }
    changed
}

fn question(value: &mut Value) -> bool {
    let mut changed = value.get_mut("source").is_some_and(|v| field(v, "kind"));
    if let Some(answer) = value.get_mut("answer") {
        changed |= field(answer, "kind");
    }
    changed
}

fn data(value: &mut Value) -> bool {
    let mut changed = false;
    for (collection, payload, migrate) in [
        ("tasks", "task", task as fn(&mut Value) -> bool),
        ("task_history", "snapshot", task),
        ("decisions", "snapshot", decision),
        ("decision_events", "snapshot", decision),
    ] {
        if let Some(rows) = value.get_mut(collection).and_then(Value::as_array_mut) {
            for row in rows {
                if let Some(item) = row.get_mut(payload) {
                    changed |= migrate(item);
                }
            }
        }
    }
    changed
}

fn archive(value: &mut Value) -> bool {
    value.get_mut("data").is_some_and(data)
}

/// Upgrade the old save envelope in memory; the user's original file is untouched.
pub(crate) fn saved_project(value: &mut Value) {
    if value.get("format").and_then(Value::as_str) != Some("herdr-trackr-project")
        || value.get("version").and_then(Value::as_u64) != Some(1)
    {
        return;
    }
    archive(value);
    if let Some(archives) = value.get_mut("archives").and_then(Value::as_array_mut) {
        for item in archives {
            archive(item);
        }
    }
    value["version"] = Value::from(2);
}

/// Only known schema-owned fields are rewritten. User titles, descriptions,
/// output JSON, source code, and arbitrary metadata are never traversed.
pub(crate) fn stored_json(db: &Connection) -> rusqlite::Result<()> {
    for (table, column, migrate) in [
        (
            "tasks",
            "task_config_json",
            (|v: &mut Value| field(v, "type")) as fn(&mut Value) -> bool,
        ),
        ("afk_task_deletions", "task_json", task),
        ("connection_task_history", "snapshot", task),
        ("connection_decisions", "snapshot", decision),
        ("connection_decision_events", "snapshot", decision),
        ("shared_questions", "snapshot", question),
        ("shared_questions", "source_key", |v| field(v, "kind")),
        ("shared_questions", "proposal_json", |v| field(v, "kind")),
        ("project_import_archives", "snapshot", archive),
    ] {
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )?;
        if !exists {
            continue;
        }
        let rows = db.prepare(&format!(
            "SELECT rowid,{column} FROM {table} WHERE instr({column},'human_task')>0 OR instr({column},'human_dialog')>0"
        ))?.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (rowid, raw) in rows {
            let mut value: Value = serde_json::from_str(&raw)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            if migrate(&mut value) {
                let encoded = if table == "shared_questions" && column == "source_key" {
                    // Identity lookups use the tagged enum's field order, not
                    // serde_json::Value's alphabetically ordered object keys.
                    serde_json::from_value::<crate::questions::QuestionSource>(value)
                        .and_then(|source| serde_json::to_string(&source))
                        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?
                } else {
                    value.to_string()
                };
                db.execute(
                    &format!("UPDATE {table} SET {column}=?1 WHERE rowid=?2"),
                    params![encoded, rowid],
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn old_save_migrates_task_kinds_without_rewriting_user_data() {
        let authored = json!({"task_kind":"human_task","type":"human_dialog"});
        let mut snapshot = json!({
            "format":"herdr-trackr-project","version":1,
            "data":{"tasks":[{"task":{
                "task_kind":"human_dialog","task_config":{"type":"human_dialog"},
                "title":"Human Dialog","description":"human_task",
                "execution_output":authored.to_string()
            }}],"decisions":[{"snapshot":{"context":{
                "source":{"task_kind":"human_task"},
                "progress":[{"task_kind":"human_dialog"}],
                "outputs":authored.clone()
            }}}]},"archives":[]
        });
        saved_project(&mut snapshot);
        assert_eq!(snapshot["version"], 2);
        let migrated = &snapshot["data"]["tasks"][0]["task"];
        assert_eq!(migrated["task_kind"], "ask_user");
        assert_eq!(migrated["task_config"]["type"], "ask_user");
        assert_eq!(migrated["title"], "Human Dialog");
        assert_eq!(migrated["description"], "human_task");
        assert_eq!(migrated["execution_output"], authored.to_string());
        let context = &snapshot["data"]["decisions"][0]["snapshot"]["context"];
        assert_eq!(
            context["source"]["task_kind"],
            "prompt_user_to_complete_task"
        );
        assert_eq!(context["progress"][0]["task_kind"], "ask_user");
        assert_eq!(context["outputs"], authored);
        let once = snapshot.clone();
        saved_project(&mut snapshot);
        assert_eq!(snapshot, once);
    }
}
