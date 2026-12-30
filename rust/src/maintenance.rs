//! Durable, owner-scoped admission hold. This never pauses an active executor turn.
use std::{path::Path, time::Duration};

use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::store::StoreError;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct MaintenanceState {
    pub operation_id: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct MaintenanceRequest {
    pub operation_id: Uuid,
}

#[derive(Debug, thiserror::Error)]
pub enum MaintenanceError {
    #[error("{0}")]
    Conflict(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub(crate) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS maintenance (
             id INTEGER PRIMARY KEY CHECK(id=1), operation_id TEXT
         );
         INSERT OR IGNORE INTO maintenance(id,operation_id) VALUES(1,NULL);",
    )
}

fn connect(path: &Path) -> Result<Connection, StoreError> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

pub(crate) fn get_db(db: &Connection) -> rusqlite::Result<MaintenanceState> {
    let owner: Option<String> = db.query_row(
        "SELECT operation_id FROM maintenance WHERE id=1",
        [],
        |row| row.get(0),
    )?;
    Ok(MaintenanceState {
        operation_id: owner
            .map(|owner| Uuid::parse_str(&owner).map_err(|_| rusqlite::Error::InvalidQuery))
            .transpose()?,
    })
}

pub fn get(path: &Path) -> Result<MaintenanceState, MaintenanceError> {
    Ok(get_db(&connect(path)?).map_err(StoreError::from)?)
}

pub(crate) fn require_available_db(db: &Connection) -> Result<(), StoreError> {
    if let Some(owner) = get_db(db)?.operation_id {
        return Err(StoreError::Conflict(format!(
            "New work is on hold until maintenance operation {owner} finishes."
        )));
    }
    Ok(())
}

/// Only ProjectQueues may mutate this state: it also fences every live actor.
pub(crate) fn set(
    path: &Path,
    operation_id: Uuid,
    acquire: bool,
) -> Result<MaintenanceState, MaintenanceError> {
    let mut db = connect(path)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    let state = get_db(&tx).map_err(StoreError::from)?;
    if let Some(owner) = state.operation_id {
        if owner != operation_id {
            return Err(MaintenanceError::Conflict(format!(
                "Maintenance is owned by operation {owner}."
            )));
        }
    }
    let state = MaintenanceState {
        operation_id: acquire.then_some(operation_id),
    };
    tx.execute(
        "UPDATE maintenance SET operation_id=?1 WHERE id=1",
        [state.operation_id.map(|owner| owner.to_string())],
    )
    .map_err(StoreError::from)?;
    tx.commit().map_err(StoreError::from)?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ownership_survives_reopen_and_only_its_owner_can_clear_it() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("maintenance.sqlite3");
        crate::store::test_initialize(&database).unwrap();
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        assert_eq!(get(&database).unwrap(), MaintenanceState::default());
        let held = set(&database, owner, true).unwrap();
        assert_eq!(set(&database, owner, true).unwrap(), held);
        crate::store::test_initialize(&database).unwrap();
        assert_eq!(get(&database).unwrap(), held);
        assert!(matches!(
            set(&database, other, true),
            Err(MaintenanceError::Conflict(_))
        ));
        assert!(matches!(
            set(&database, other, false),
            Err(MaintenanceError::Conflict(_))
        ));
        assert_eq!(get(&database).unwrap(), held);
        assert_eq!(
            set(&database, owner, false).unwrap(),
            MaintenanceState::default()
        );
        assert_eq!(
            set(&database, other, false).unwrap(),
            MaintenanceState::default()
        );
    }
}
