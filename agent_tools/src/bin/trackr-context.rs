use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use trackr_agent_tools::{ApiClient, parse_id, print_json, read_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-context",
    about = "Manage shared file-backed context spaces and task assignments"
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List every shared context space in stable creation order.
    List,
    /// Read one shared context space.
    Get {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Create a context space from an unmodified JSON object.
    Create {
        /// JSON file, or - to read from stdin.
        json_source: String,
    },
    /// Save or explicitly reload a context space from an unmodified JSON object.
    Update {
        #[arg(value_parser = parse_id)]
        id: String,
        /// JSON file, or - to read from stdin.
        json_source: String,
    },
    /// Delete an unassigned context space without deleting its file.
    Delete {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// List context spaces assigned to one task in the selected project.
    Assignments {
        #[arg(value_parser = parse_id)]
        task_id: String,
    },
    /// Assign one shared context space to one task in the selected project.
    /// Missing/foreign task: 404. Running task or native observation: 409. Idle Ask User: 422.
    Assign {
        #[arg(value_parser = parse_id)]
        task_id: String,
        #[arg(value_parser = parse_id)]
        context_space_id: String,
    },
    /// Remove one exact context assignment from one task in the selected project.
    /// Missing/foreign task, context or assignment: 404. Running task or native observation: 409.
    CancelAssignment {
        #[arg(value_parser = parse_id)]
        task_id: String,
        #[arg(value_parser = parse_id)]
        context_space_id: String,
    },
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let response = execute(Arguments::parse().command)?;
    print_json(&response)
}

fn execute(command: Command) -> Result<Value> {
    let client = ApiClient::from_env()?;
    match command {
        Command::List => client.get("/api/context-spaces").map_err(Into::into),
        Command::Get { id } => client
            .get(&format!("/api/context-spaces/{id}"))
            .map_err(Into::into),
        Command::Create { json_source } => client
            .post("/api/context-spaces", &read_json(&json_source)?)
            .map_err(Into::into),
        Command::Update { id, json_source } => client
            .put(
                &format!("/api/context-spaces/{id}"),
                &read_json(&json_source)?,
            )
            .map_err(Into::into),
        Command::Delete { id } => client
            .delete(&format!("/api/context-spaces/{id}"))
            .map_err(Into::into),
        Command::Assignments { task_id } => client
            .get(&format!("/api/tasks/{task_id}/context-spaces"))
            .map_err(Into::into),
        Command::Assign {
            task_id,
            context_space_id,
        } => client
            .post(
                &format!("/api/tasks/{task_id}/context-spaces"),
                &json!({"context_space_id": context_space_id}),
            )
            .map_err(Into::into),
        Command::CancelAssignment {
            task_id,
            context_space_id,
        } => client
            .delete(&format!(
                "/api/tasks/{task_id}/context-spaces/{context_space_id}"
            ))
            .map_err(Into::into),
    }
}
