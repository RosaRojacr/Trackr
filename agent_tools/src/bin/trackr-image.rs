use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::types::TaskImageImportRequest;
use trackr_agent_tools::{ApiClient, print_json};

#[derive(Parser)]
#[command(
    name = "trackr-image",
    about = "Import explicit local image files as ordered OMP image content blocks",
    after_help = "Uses TASK_TRACKER_API_URL (intentional default http://127.0.0.1:8000). TASK_TRACKER_PROJECT_ID is ignored; project selectors are not accepted. FILE paths refer to the backend host, not a remote CLI host. Use absolute paths, ~/ paths (intentional backend HOME expansion) or local file:// URLs; relative paths reject. Imports are atomic: 1..20 regular files, PNG/JPEG/GIF/WebP magic, 10 MiB each and 32 MiB decoded total. Exact bytes are returned as {images:[{type:\"image\",data:\"BASE64\",mimeType:\"...\"}]}. No URL fetching, writes, task creation, model execution or receipts."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read image files on the backend host; return one {images:[...]} envelope.
    Import {
        #[arg(value_name = "FILE", required = true, num_args = 1..=20)]
        files: Vec<String>,
    },
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let client = ApiClient::global_from_env()?;
    let result = match Cli::parse().command {
        Command::Import { files } => client.post(
            "/api/task-images/import",
            &serde_json::to_value(TaskImageImportRequest { paths: files })?,
        )?,
    };
    print_json(&result)
}
