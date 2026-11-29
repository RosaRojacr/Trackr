//! Durable backend-wide human availability and ownership-safe human execution boundaries.
use std::{path::Path, time::Duration};

use rusqlite::{Connection, TransactionBehavior, params};
use uuid::Uuid;

use crate::{
    store::StoreError,
    types::{AgenticLoopPattern, Task, TaskConfig, TaskKind, UserMode, UserPresence},
};

pub(crate) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS user_presence (
        id INTEGER PRIMARY KEY CHECK(id=1), mode TEXT NOT NULL CHECK(mode IN ('active','afk'))
    );
    INSERT OR IGNORE INTO user_presence(id,mode) VALUES(1,'active');
    CREATE TABLE IF NOT EXISTS presence_deferred_tasks (
        task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
        reason TEXT NOT NULL CHECK(reason IN ('human','failure'))
    );
    DELETE FROM presence_deferred_tasks WHERE reason='human'
        AND task_id IN (SELECT id FROM tasks WHERE task_kind IN ('prompt_user_to_complete_task','ask_user'));",
    )
}

fn connect(path: &Path) -> Result<Connection, StoreError> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

pub(crate) fn get_db(db: &Connection) -> rusqlite::Result<UserPresence> {
    let mode: String = db.query_row("SELECT mode FROM user_presence WHERE id=1", [], |row| {
        row.get(0)
    })?;
    Ok(UserPresence {
        mode: match mode.as_str() {
            "active" => UserMode::Active,
            "afk" => UserMode::Afk,
            _ => return Err(rusqlite::Error::InvalidQuery),
        },
    })
}

pub fn get(path: &Path) -> Result<UserPresence, StoreError> {
    Ok(get_db(&connect(path)?)?)
}

/// Queue owners reconcile their live claims after this atomic global admission boundary.
/// Public mutations go through ProjectQueues::set_user_presence, not this storage helper.
pub(crate) fn set(path: &Path, presence: UserPresence) -> Result<UserPresence, StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if tx.execute(
        "UPDATE user_presence SET mode=?1 WHERE id=1",
        [match presence.mode {
            UserMode::Active => "active",
            UserMode::Afk => "afk",
        }],
    )? != 1
    {
        return Err(StoreError::Conflict(
            "Persisted user presence is missing; playback must remain paused.".into(),
        ));
    }
    tx.commit()?;
    Ok(presence)
}

pub(crate) fn ordinary_human(task: &Task) -> bool {
    matches!(
        task.task_kind,
        TaskKind::PromptUserToCompleteTask | TaskKind::AskUser
    )
}

pub(crate) fn human_dependent(task: &Task) -> bool {
    ordinary_human(task)
        || matches!(
            task.task_config,
            Some(TaskConfig::AgenticLoop {
                loop_pattern: AgenticLoopPattern::HumanCheckpoint,
                ..
            })
        )
}

pub(crate) fn require_task_eligible(path: &Path, task: &Task) -> Result<(), StoreError> {
    crate::store::require_managed_task(task)?;
    let db = connect(path)?;
    if get_db(&db)?.mode == UserMode::Afk
        && ((human_dependent(task) && !ordinary_human(task))
            || !crate::routing::eligible_while_afk_db(&db, task.project_id, task.id)?)
    {
        return Err(StoreError::Conflict("AFK defers human-dependent work; return to Active and resolve its human dependency before starting this task.".into()));
    }
    Ok(())
}

/// Retain attempt identity, question data, output and ordering; this is not completion.
pub(crate) fn defer_owned(
    path: &Path,
    project: Uuid,
    task: Uuid,
    expected_attempt: Uuid,
    subtasks: Option<&[String]>,
) -> Result<(), StoreError> {
    let mut db = connect(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = crate::store::get_connection_in(&tx, project, task)?;
    crate::store::require_managed_task(&current)?;
    if ordinary_human(&current) {
        return Err(StoreError::Conflict(
            "Ordinary prompt user to complete tasks must be deleted at the AFK execution boundary, not deferred.".into(),
        ));
    }
    if tx.execute("UPDATE tasks SET status='todo',execution_state='idle',subtasks_json=COALESCE(?3,subtasks_json)
        WHERE id=?1 AND project_id=?2 AND native_source_json IS NULL AND status='doing' AND execution_state='running'
          AND EXISTS(SELECT 1 FROM connection_task_attempts WHERE task_id=tasks.id AND attempt_id=?4)",
        params![task.to_string(),project.to_string(),subtasks.map(|s| serde_json::json!(s).to_string()),expected_attempt.to_string()])? != 1 {
        return Err(StoreError::RunningConflict);
    }
    tx.execute("INSERT INTO presence_deferred_tasks(task_id,reason) VALUES(?1,'human') ON CONFLICT(task_id) DO UPDATE SET reason='human'", [task.to_string()])?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_migrates_active_and_survives_reinitialization() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("presence.sqlite3");
        crate::store::test_initialize(&path).unwrap();
        assert_eq!(get(&path).unwrap().mode, UserMode::Active);
        connect(&path)
            .unwrap()
            .execute("DROP TABLE user_presence", [])
            .unwrap();
        crate::store::test_initialize(&path).unwrap();
        assert_eq!(get(&path).unwrap().mode, UserMode::Active);
        set(
            &path,
            UserPresence {
                mode: UserMode::Afk,
            },
        )
        .unwrap();
        crate::store::test_initialize(&path).unwrap();
        assert_eq!(get(&path).unwrap().mode, UserMode::Afk);
    }

    #[test]
    fn presence_requires_explicit_exact_mode_and_rejects_scope() {
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"mode":null}),
            serde_json::json!({"mode":"AFK"}),
            serde_json::json!({"mode":"away"}),
            serde_json::json!({"mode":"active","project_id":Uuid::nil()}),
        ] {
            assert!(serde_json::from_value::<UserPresence>(invalid).is_err());
        }
    }
}
