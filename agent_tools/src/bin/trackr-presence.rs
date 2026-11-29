use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use herdr_trackr::types::{UserMode, UserPresence};
use trackr_agent_tools::{ApiClient, print_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-presence",
    about = "Inspect or set backend-wide Active/AFK mode",
    after_help = "Uses TASK_TRACKER_API_URL (default http://127.0.0.1:8000). TASK_TRACKER_PROJECT_ID is ignored. AFK deletes eligible ordinary Ask User and Prompt User to Complete Task tasks at execution after safe cleanup, without inventing answers; other human gates defer. Explicit Pause/Stop, hard provider limits and execution budgets remain authoritative. Active neither presses Play nor restores deleted tasks. No automatic retries: use show after an uncertain write."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show the persisted global presence mode.
    Show,
    /// Persist an explicit mode for all projects and connected sessions.
    Set {
        #[arg(value_enum)]
        mode: Mode,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Mode {
    Active,
    Afk,
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let client = ApiClient::global_from_env()?;
    let response = match cli.command {
        Command::Show => client.get_user_presence()?,
        Command::Set { mode } => client.set_user_presence(UserPresence {
            mode: match mode {
                Mode::Active => UserMode::Active,
                Mode::Afk => UserMode::Afk,
            },
        })?,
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
