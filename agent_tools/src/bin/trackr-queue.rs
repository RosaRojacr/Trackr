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
    /// A completion or cleanup hold can prevent new work while Play is on.
    /// If nothing can run, idle_wait shows the task, named owner (if recorded),
    /// stage, when the wait was first seen and when Trackr will check again.
    /// Run trackr-task goal-attempts TASK_UUID in the same project for details.
    /// Neither command lets work start. A missing outcome may trigger a read-only
    /// check. Inspect the linked attempt and effect checkpoint before taking action.
    Show,
    /// Turn on playback. Work resumes automatically when quota allows.
    /// During maintenance, Play saves your choice but won't start new work.
    /// Active turns can finish. Play doesn't release a waiting or escalated goal,
    /// change owners, answer a decision or authorize a retry when the result is unknown.
    /// Trackr remembers Play and Pause across restarts.
    ///
    /// On Linux, Trackr tries to prevent idle lock and sleep while QueueState.playing
    /// is true in any workspace (including quota waits) or while orchestration or
    /// routing is active and unpaused. This applies in Active and AFK modes, even
    /// with the dashboard closed. The backend logs D-Bus errors without changing
    /// playback. Trackr won't change system timeouts, unlock your screen or prevent
    /// you from locking it manually.
    ///
    /// After Pause, cancellation, completion, failure or project closure, Trackr
    /// releases the lock and sleep inhibitors only if no other work requests playback.
    /// Shutting down the backend releases them all.
    Play,
    /// Pause playback, preventing automatic resumption after a quota reset.
    ///
    /// Pause also prevents an active agent from continuing. For upgrades that must
    /// let current work finish, use an admission-only maintenance hold instead.
    /// The legacy trackr-promote handoff uses this kind of hold and can publish to GitHub.
    ///
    /// On Linux, Trackr stops trying to prevent idle lock and sleep only when
    /// playback is off and no orchestration or routing is active and unpaused
    /// anywhere on this backend. This also applies after cancellation, completion,
    /// failure or project closure. Shutting down the backend releases all inhibitors.
    /// Active/AFK mode and dashboard visibility don't affect this behavior.
    /// The backend logs D-Bus errors without changing playback. Trackr won't change
    /// system timeouts, unlock your screen or prevent you from locking it manually.
    Pause,
    /// Show backend-wide quota usage and the automatic reset schedule.
    Usage,
    /// Save usage guard settings without changing Play or Pause.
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
