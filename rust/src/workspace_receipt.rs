//! Shared receipt format used to distinguish an auxiliary workspace from a project.
//! Discovery must check the same receipt the owner writes, even when built without it.
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::process::ProcessIdentity;

pub(crate) const MAX_FILE: u64 = 2 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Owner {
    pub(crate) version: u8,
    pub(crate) owner: Uuid,
    pub(crate) database: PathBuf,
    pub(crate) evidence: PathBuf,
    pub(crate) endpoint: String,
    pub(crate) incarnation: String,
    pub(crate) operation: Uuid,
    pub(crate) workspace: Option<String>,
    pub(crate) durable: Option<Uuid>,
    pub(crate) pane: Option<String>,
    pub(crate) tab: Option<String>,
    pub(crate) terminal: Option<String>,
    pub(crate) session: Option<Value>,
    pub(crate) process: Option<ProcessIdentity>,
    pub(crate) shell: Option<ProcessIdentity>,
    pub(crate) phase: String,
    pub(crate) session_id: Option<String>,
    pub(crate) session_file: Option<String>,
    pub(crate) directory: PathBuf,
    pub(crate) model: String,
}

/// A receipt can predate the first native acknowledgement. Until a durable ID
/// is recorded, only the same create operation on the same incarnation matches.
/// A workspace name alone is never an identity.
pub(crate) fn owns_workspace(record: &Value, endpoint: &str, incarnation: &str) -> bool {
    let Some(operation) = record["creation_operation_id"].as_str() else {
        return false;
    };
    let Some(cwd) = record["cwd"].as_str().map(Path::new).filter(|p| p.is_absolute()) else {
        return false;
    };
    let Ok(owner) = read_json::<Owner>(&cwd.join("Agent/identity.json")) else {
        return false;
    };
    owner.version == 1
        && owner.endpoint == endpoint
        && operation.parse::<Uuid>().ok() == Some(owner.operation)
        && owner.evidence.parent() == Some(cwd)
        && match owner.durable {
            Some(durable) => {
                record["durable_id"].as_str().and_then(|s| s.parse().ok()) == Some(durable)
            }
            None => owner.incarnation == incarnation,
        }
}

pub(crate) fn private_open(path: &Path, create: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.nlink() == 1
            && metadata.mode() & 0o077 == 0
            && metadata.len() <= MAX_FILE,
        "Trace Helper file must be a private owned regular file: {}",
        path.display()
    );
    Ok(file)
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_reader(private_open(path, false)?)?)
}
