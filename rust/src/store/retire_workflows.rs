//! One-time v1 → v2 cutover. Preserve removed records offline, without letting
//! old node identities enter task routing, pending requests or native projections.
use rusqlite::Transaction;

use super::{StoreError, column_exists, table_exists};

// All identifiers and predicates below are program constants, not external input.
fn isolate(tx: &Transaction<'_>, table: &str, predicate: &str) -> Result<(), StoreError> {
    if tx.prepare(&format!("SELECT 1 FROM {table} WHERE {predicate} LIMIT 1"))?.exists([])? {
        tx.execute_batch(&format!(
            "CREATE TABLE retired_{table} AS SELECT * FROM {table} WHERE {predicate};
             DELETE FROM {table} WHERE {predicate};"
        ))?;
    }
    Ok(())
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), StoreError> {
    // A source could not change across revisions. Inspect structured endpoint
    // fields only: arbitrary execution output may itself contain a `kind: node`.
    const NODE_CONFIG: &str = "json_extract(snapshot,'$.configuration.source.kind')='node'
        OR EXISTS(SELECT 1 FROM json_each(snapshot,'$.configuration.options')
                  WHERE json_extract(value,'$.target.kind')='node')";
    tx.execute_batch(&format!(
        "CREATE TEMP TABLE retired_connection_ids (id TEXT PRIMARY KEY);
         INSERT INTO retired_connection_ids SELECT id FROM connections WHERE json_extract(source,'$.kind')='node'
             UNION SELECT id FROM connection_revisions WHERE {NODE_CONFIG};
         CREATE TEMP TABLE retired_decision_ids (id TEXT PRIMARY KEY);
         INSERT INTO retired_decision_ids SELECT id FROM connection_decisions
           WHERE connection_id IN retired_connection_ids OR json_extract(snapshot,'$.source.kind')='node'
              OR json_extract(snapshot,'$.run_id') IS NOT NULL;
         CREATE TEMP TABLE retired_list_ids (id TEXT PRIMARY KEY);
         INSERT INTO retired_list_ids SELECT id FROM todo_lists WHERE json_extract(snapshot,'$.workflow') IS NOT NULL;"
    ))?;
    for column in ["run_id", "gate_attempt"] {
        if column_exists(tx, "connection_decisions", column)? {
            tx.execute_batch(&format!(
                "INSERT OR IGNORE INTO retired_decision_ids SELECT id FROM connection_decisions WHERE {column} IS NOT NULL;"
            ))?;
        }
    }
    for table in ["connection_decision_events", "connection_task_history", "connection_queue_skips", "connection_task_admissions"] {
        isolate(tx, table, "decision_id IN retired_decision_ids")?;
    }
    isolate(tx, "shared_questions", "json_extract(snapshot,'$.source.kind')='manual' OR (json_extract(snapshot,'$.source.kind')='routing' AND json_extract(snapshot,'$.source.decision_id') IN retired_decision_ids)")?;
    isolate(tx, "connection_decisions", "id IN retired_decision_ids")?;
    isolate(tx, "connection_revisions", "id IN retired_connection_ids")?;
    isolate(tx, "connections", "id IN retired_connection_ids")?;
    isolate(tx, "connection_generations", NODE_CONFIG)?;
    for table in ["todo_transitions", "todo_history"] {
        isolate(tx, table, "list_id IN retired_list_ids")?;
    }
    isolate(tx, "todo_lists", "id IN retired_list_ids")?;
    tx.execute_batch("DROP TABLE temp.retired_connection_ids; DROP TABLE temp.retired_decision_ids; DROP TABLE temp.retired_list_ids;")?;
    // Null fields were emitted even on ordinary records; remove precisely those
    // fields, never identically named keys in user task data or native messages.
    for (table, field) in [
        ("todo_lists", "$.workflow"), ("todo_history", "$.projection.workflow"),
        ("connection_revisions", "$.workflow_revision"), ("connection_decisions", "$.run_id"),
        ("connection_decision_events", "$.run_id"),
    ] {
        tx.execute_batch(&format!("UPDATE {table} SET snapshot=json_remove(snapshot,'{field}') WHERE json_type(snapshot,'{field}')='null';"))?;
    }
    for column in ["run_id", "gate_attempt"] {
        if column_exists(tx, "connection_decisions", column)? {
            tx.execute_batch(&format!("ALTER TABLE connection_decisions DROP COLUMN {column};"))?;
        }
    }
    for table in ["workflow_runs", "workflow_definitions"] {
        if table_exists(tx, table)? {
            if tx.prepare(&format!("SELECT 1 FROM {table} LIMIT 1"))?.exists([])? {
                tx.execute_batch(&format!("ALTER TABLE {table} RENAME TO retired_{table};"))?;
            } else {
                tx.execute_batch(&format!("DROP TABLE {table};"))?;
            }
        }
    }
    Ok(())
}
