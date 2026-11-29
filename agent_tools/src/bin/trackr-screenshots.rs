use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::screenshots::ScreenshotPrompt;
use serde_json::json;
use trackr_agent_tools::{ApiClient, print_json, read_json};

#[derive(Parser)]
#[command(about = "Capture, prompt with, or archive Trackr Screenshots", after_help = "Uses TASK_TRACKER_API_URL (intentional default http://127.0.0.1:8000). TASK_TRACKER_PROJECT_ID is ignored: storage is backend-workdir/Screenshots/{Armed,Archived}. take captures the entire Wayland output layout at native default resolution using grim, without crop/resize. prompt FILE|- reads exactly {project_id,owner}; owner is {kind:\"managed\",id:UUID} or {kind:\"native\",pane_id,workspace_id,tab_id,expected_name}. It pastes all Armed images as an image-only native prompt to that exact existing agent, then archives the accepted batch. Requires this Screenshots connector in the selected root, an image-capable model and empty composer. No task, owner fallback, model or playback change. Prompt supports at most 20 PNGs, 10 MiB each / 32 MiB total; originals are never resized. clear archives without deleting/sending. No automatic retries: show and inspect the native agent after any unconfirmed outcome. TUI/browser keys: Alt+Shift+Z take, Alt+Shift+X prompt header-selected agent, Alt+Shift+C clear; plain F10 retains checklist disclosure. Desktop bindings are not installed.")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Read Armed filenames, Archived count and any unresolved native paste.
    Show,
    /// Capture the full desktop output layout into Armed; never asks for a region.
    Take,
    /// Paste one explicit project/owner JSON target's Armed images, then archive.
    Prompt { file: String },
    /// Move Armed PNGs to Archived; never delete or send them.
    Clear,
}
fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let client = ApiClient::global_from_env()?;
    let result = match Cli::parse().command {
        Command::Show => client.get("/api/screenshots")?,
        Command::Take => client.post("/api/screenshots/take", &json!({}))?,
        Command::Clear => client.post("/api/screenshots/clear", &json!({}))?,
        Command::Prompt { file } => {
            let target: ScreenshotPrompt = serde_json::from_value(read_json(&file)?)?;
            client.post("/api/screenshots/prompt", &serde_json::to_value(target)?)?
        }
    };
    print_json(&result)
}
