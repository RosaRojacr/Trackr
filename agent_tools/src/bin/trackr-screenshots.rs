use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::screenshots::ScreenshotPrompt;
use serde_json::json;
use trackr_agent_tools::{ApiClient, print_json, read_json};

#[derive(Parser)]
#[command(about = "Capture Trackr Screenshots, send them to an agent or archive them", after_help = "Uses TASK_TRACKER_API_URL (default http://127.0.0.1:8000) and ignores TASK_TRACKER_PROJECT_ID. Screenshots are stored in backend-workdir/Screenshots/{Armed,Archived}.\n\ntake uses grim to capture the entire Wayland desktop at its native default resolution, without cropping or resizing.\n\nprompt FILE|- expects exactly {project_id,owner}. Use {kind:\"managed\",id:UUID} or {kind:\"native\",pane_id,workspace_id,tab_id,expected_name} for owner. The command pastes all Armed images into that existing agent as an image-only native prompt, then archives the accepted batch. The selected root must have this Screenshots connector, an image-capable model and an empty composer. It won't create a task, switch agents or change the model or playback. Limits: 20 PNGs, 10 MiB each, 32 MiB total. Originals are never resized.\n\nclear archives images without deleting or sending them. There's no automatic retry. If the result is unclear, run show and inspect the native agent.\n\nTUI and browser shortcuts: Alt+Shift+Z captures, Alt+Shift+X sends to the agent selected in the header, and Alt+Shift+C archives. F10 still toggles the checklist. No desktop shortcuts are installed.")]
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
    /// Send the Armed images to the project and agent specified in JSON, then archive the accepted batch.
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
