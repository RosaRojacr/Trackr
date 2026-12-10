use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use trackr_agent_tools::{ApiClient, print_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-queue",
    about = "Inspect and control Trackr queue playback"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show the current queue state.
    /// A managed completion or cleanup hold can block admission without clearing Play intent.
    /// With Play armed and no eligible work, idle_wait identifies the observed task,
    /// named owner (if recorded), stage, first-observed time and next readback.
    /// Inspect trackr-task goal-attempts TASK_UUID in the same project; neither read grants admission.
    /// A missing outcome may schedule read-only reconciliation. Check the linked
    /// attempt and effect checkpoint before considering any further action.
    Show,
    /// Arm playback, resuming automatically after any quota hold clears.
    /// A maintenance hold also blocks new admission: Play arms intent without
    /// bypassing the hold. Existing active turns are not paused by maintenance.
    /// Play is not retry permission: it does not release a waiting or escalated goal,
    /// change owners, answer a decision or authorize replay of uncertain effects.
    /// Startup restores recorded intent; explicit Pause stays paused.
    ///
    /// On Linux the backend best-effort inhibits idle lock and sleep while any
    /// ordinary QueueState.playing is true (including quota waits), or any
    /// orchestration/routing work is active and unpaused, across all workspaces
    /// regardless of Active/AFK
    /// or dashboard visibility. D-Bus failures log backend diagnostics without
    /// changing playback. No system timeout changes or forced unlock; explicit
    /// user lock remains allowed.
    ///
    /// Pause, cancel, terminal completion, failure or project closure releases
    /// handles only when no other project/scope requests playback; backend
    /// shutdown releases them too.
    Play,
    /// Pause playback, preventing automatic resumption after a quota reset.
    ///
    /// Pause also holds an active agent's continuation. For an upgrade that must
    /// let current work finish, use trackr-promote's admission-only maintenance
    /// handoff rather than Pause.
    ///
    /// On Linux this releases best-effort idle-lock/sleep inhibition only when no
    /// project/scope in this backend still requests playback: ordinary playing
    /// or active unpaused orchestration/routing work. Cancel, terminal completion, failure
    /// and project closure have the same aggregate release boundary; backend
    /// shutdown releases all handles. Active/AFK and dashboard visibility do not
    /// affect inhibition. D-Bus failures log backend diagnostics without changing
    /// playback. No system timeout changes or forced unlock; explicit user lock
    /// remains allowed.
    Pause,
    /// Show backend-wide quota usage and the automatic reset schedule.
    Usage,
    /// Persist usage guard settings; does not change manual Play/Pause intent.
    UsagePolicy {
        #[arg(long, action = clap::ArgAction::Set, required = true)]
        enabled: bool,
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
        five_hour_percent: u8,
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
        weekly_percent: u8,
    },
}

#[derive(Debug, PartialEq)]
enum QueueRequest {
    Get(&'static str),
    Post(&'static str, Value),
    Put(&'static str, Value),
}

fn request_for(command: Command) -> QueueRequest {
    match command {
        Command::Show => QueueRequest::Get("/api/queue"),
        Command::Play => QueueRequest::Post("/api/queue", json!({ "playing": true })),
        Command::Pause => QueueRequest::Post("/api/queue", json!({ "playing": false })),
        Command::Usage => QueueRequest::Get("/api/usage"),
        Command::UsagePolicy {
            enabled,
            five_hour_percent,
            weekly_percent,
        } => QueueRequest::Put(
            "/api/usage/policy",
            json!({
                "enabled": enabled,
                "five_hour_percent": five_hour_percent,
                "weekly_percent": weekly_percent
            }),
        ),
    }
}

fn run() -> Result<()> {
    let request = request_for(Cli::parse().command);
    let client = ApiClient::from_env()?;
    let response = match request {
        QueueRequest::Get(path) => client.get(path)?,
        QueueRequest::Post(path, body) => client.post(path, &body)?,
        QueueRequest::Put(path, body) => client.put(path, &body)?,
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
