//! Private contract between the workspace actor and its read-only assessor.
use std::{future::Future, pin::Pin};
use uuid::Uuid;
use crate::types::CreateTask;

#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    Empty,
    Finished,
    Idle,
    /// One independent, repair-only assessment for a quiescent held scope.
    AfterHold,
    Hourly { task: Uuid, attempt: Uuid, hour: u64 },
    LoopHourly { task: Uuid, attempt: Uuid, iteration: u32, hour: u64 },
    /// Checker evidence is data for remainder planning, never a model vote on
    /// whether the external checker was right, nor permission to replay work.
    CheckFailed { candidate_sha256: String, findings: String },
    Plan { remaining: String, tasks: Vec<CreateTask> },
}

#[derive(Debug)]
pub enum Outcome {
    Met(String),
    Repair { remaining: String, model: String },
    Hold(String),
    Continue(String),
    Approve(String),
}

pub type ReviewFuture = Pin<Box<dyn Future<Output = Result<Outcome, String>> + Send>>;
