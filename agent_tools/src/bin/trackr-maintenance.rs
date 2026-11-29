use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::maintenance::MaintenanceRequest;
use trackr_agent_tools::{ApiClient, print_json};
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "trackr-maintenance",
    about = "Inspect or own backend-wide admission-only maintenance",
    after_help = "Uses TASK_TRACKER_API_URL (default http://127.0.0.1:8000). TASK_TRACKER_PROJECT_ID is ignored. A durable hold lets current work finish while queued work waits; it never pauses active agent turns. Play records desired intent and cannot bypass maintenance. Acquire acknowledges only after new admissions are fenced. Reusing the same operation UUID is replay-safe; another owner conflicts. Release requires that exact UUID, is idempotent when already clear, and wakes only eligible dispatch without fabricating Play or retrying failed tasks. No automatic retries: use show after an uncertain write. Ordinary queue Pause remains a separate dispatch pause."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show the persisted global maintenance owner, or null when clear.
    Show,
    /// Acquire the durable admission hold for this operation; current work can finish.
    Acquire {
        #[arg(value_name = "OP_UUID")]
        operation_id: Uuid,
    },
    /// Release only this operation's hold without changing desired Play/Pause.
    Release {
        #[arg(value_name = "OP_UUID")]
        operation_id: Uuid,
    },
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let client = ApiClient::global_from_env()?;
    let response = match cli.command {
        Command::Show => client.get_maintenance()?,
        Command::Acquire { operation_id } => {
            client.acquire_maintenance(MaintenanceRequest { operation_id })?
        }
        Command::Release { operation_id } => {
            client.release_maintenance(MaintenanceRequest { operation_id })?
        }
    };
    print_json(&response)
}

fn main() -> ExitCode {
    match herdr_trackr::set_process_name().and_then(|()| run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}
