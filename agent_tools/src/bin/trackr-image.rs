use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::types::TaskImageImportRequest;
use trackr_agent_tools::{ApiClient, print_json};

#[derive(Parser)]
#[command(
    name = "trackr-image",
    about = "Import local images as OMP image blocks in the order given",
    after_help = "Uses TASK_TRACKER_API_URL (default http://127.0.0.1:8000). TASK_TRACKER_PROJECT_ID is ignored. Project selectors aren't accepted.\n\nFILE refers to the backend host, which may differ from the CLI host. Use an absolute path, a ~/ path (expanded using the backend's HOME) or a local file:// URL. Relative paths aren't supported.\n\nImport 1–20 regular files. The file signature must match PNG, JPEG, GIF or WebP. Limits: 10 MiB each and 32 MiB decoded in total. Either all files import or none do. The result contains the original bytes: {images:[{type:\"image\",data:\"BASE64\",mimeType:\"...\"}]}. This command doesn't fetch URLs, write files, create tasks, run models or issue receipts."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read image files on the backend host and return one {images:[...]} object.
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
