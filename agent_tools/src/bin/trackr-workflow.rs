use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::Value;
use trackr_agent_tools::{ApiClient, parse_id, print_json, read_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-workflow",
    about = "Author and execute persisted conditional workflows; uses TASK_TRACKER_API_URL",
    after_help = "All execution inherits the project's bound workspace and cwd. Standard native task nodes may specify task_config.type=subagents with 1..16 named children, exact native agent roles and assignments; authoring a workflow never dispatches them. Omit workspace fields from native task operations and cwd from command operations. Retained historical values are not authoring authority. Non-ready bindings block execution; reconcile the project rather than changing a node's workspace."
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List current workflow definitions.
    List,
    /// Read a current definition and its revision.
    Get {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Validate a definition without persisting it. JSON_SOURCE is a file or - for stdin.
    /// Every node allows five incoming and five outgoing authored arrows, including saved choices, not gate plumbing.
    Validate { json_source: String },
    /// Create an immutable first revision from a definition JSON object.
    /// Each source-to-target branch counts toward the five-in/five-out limit.
    Create { json_source: String },
    /// Publish a new revision: {expected_revision,definition}. Existing runs stay pinned.
    /// Original edges and compiled connection choices share the five-in/five-out limit; rejection is atomic.
    Revise {
        #[arg(value_parser = parse_id)]
        id: String,
        json_source: String,
    },
    /// Delete the exact definition UUID; retained runs protect its history.
    Delete {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Create a paused run: {inputs: ...}. Does not execute until resume or step.
    Start {
        #[arg(value_parser = parse_id)]
        id: String,
        json_source: String,
    },
    /// List durable workflow runs.
    Runs,
    /// Inspect a run, its pinned definition, node states, attempts and events.
    Run {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Apply {action:resume|pause|step|cancel|retry|invalidate|revise, ...}.
    /// Retry requires node_id and reconciliation evidence; revise requires revision.
    ///
    /// On Linux resume/step requests best-effort idle-lock/sleep inhibition,
    /// including quota waits. Pause/cancel/completion releases it only when no
    /// other workspace has queue playback, workflow playback or unpaused managed
    /// orchestration/routing work. D-Bus failures log diagnostics without changing
    /// playback; system timeouts and explicit user locking are unchanged.
    Control {
        #[arg(value_parser = parse_id)]
        id: String,
        json_source: String,
    },
    /// Resolve a manual wait with {attempt_id,output,error}; stale/conflicting receipts fail.
    /// Uses the same first-winner question broker as trackr-question; identical replay succeeds.
    /// ID is the workflow run UUID and attempt_id is the exact immutable waiting attempt UUID.
    Complete {
        #[arg(value_parser = parse_id)]
        id: String,
        json_source: String,
    },
}

fn execute(command: Command) -> Result<Value> {
    let client = ApiClient::from_env()?;
    Ok(match command {
        Command::List => client.get("/api/workflows")?,
        Command::Get { id } => client.get(&format!("/api/workflows/{id}"))?,
        Command::Validate { json_source } => {
            client.post("/api/workflows/validate", &read_json(&json_source)?)?
        }
        Command::Create { json_source } => {
            client.post("/api/workflows", &read_json(&json_source)?)?
        }
        Command::Revise { id, json_source } => {
            client.put(&format!("/api/workflows/{id}"), &read_json(&json_source)?)?
        }
        Command::Delete { id } => client.delete(&format!("/api/workflows/{id}"))?,
        Command::Start { id, json_source } => client.post(
            &format!("/api/workflows/{id}/runs"),
            &read_json(&json_source)?,
        )?,
        Command::Runs => client.get("/api/workflow-runs")?,
        Command::Run { id } => client.get(&format!("/api/workflow-runs/{id}"))?,
        Command::Control { id, json_source } => client.post(
            &format!("/api/workflow-runs/{id}/control"),
            &read_json(&json_source)?,
        )?,
        Command::Complete { id, json_source } => client.post(
            &format!("/api/workflow-runs/{id}/complete"),
            &read_json(&json_source)?,
        )?,
    })
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    print_json(&execute(Arguments::parse().command)?)
}
