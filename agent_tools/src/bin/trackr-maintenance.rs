use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::maintenance::MaintenanceRequest;
use trackr_agent_tools::{ApiClient, print_json};
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "trackr-maintenance",
    about = "Manage maintenance across all projects without interrupting active work",
    after_help = "Uses TASK_TRACKER_API_URL (default http://127.0.0.1:8000) and ignores TASK_TRACKER_PROJECT_ID.\n\nA maintenance hold persists across restarts. Current work can finish, but queued work waits. Play records your choice without bypassing the hold. Queue Pause is separate.\n\nAcquire succeeds only once new work is blocked. You can repeat it with the same operation UUID. A different UUID conflicts. Release requires the original UUID and is safe to repeat after the hold clears. Only eligible work can resume. Release doesn't press Play or retry failed tasks.\n\nThe CLI never retries automatically. If you're unsure whether a change took effect, run show."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show the operation holding maintenance across all projects, or null if there's no hold.
    Show,
    /// Block new work for this operation. Current work can finish.
    Acquire {
        #[arg(value_name = "OP_UUID")]
        operation_id: Uuid,
    },
    /// Release only this operation's hold. Keep the current Play/Pause setting.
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
