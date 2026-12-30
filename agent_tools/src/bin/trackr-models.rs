use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use trackr_agent_tools::{ApiClient, parse_id, print_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-models",
    about = "List models available with your credentials and their provider/model selectors",
    after_help = "Copy selector exactly into task.model or trackr-hierarchy create-agent --model. The name field is for display only. OMP uses the openai-codex provider for OpenAI Codex models, not a separate Codex CLI.\n\nWith --project-id, the Rust backend returns only that project's configured catalog. Without it, OMP looks up models locally without contacting the backend. OMP uses your existing HOME and provider settings to check credentials.\n\nIf you set TRACKR_OMP_BIN, use an absolute path to an existing executable. An invalid path stops the command. Otherwise it searches PATH, then ~/.local/bin, ~/.bun/bin, ~/.local/share/bun/bin and ~/.local/share/npm/bin.\n\nWhen available, these selectors appear first, in order: openai-codex/gpt-6-luna, openai-codex/gpt-6.1-sol, openai-codex/gpt-6.1-terra, openai-codex/gpt-6-astra. You can still select available legacy models. Unavailable models are omitted."
)]
struct Arguments {
    /// Directory in which omp should discover project configuration.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Read the backend catalog for this exact project. Local --cwd is not used in this mode.
    #[arg(long, value_parser = parse_id, conflicts_with = "cwd")]
    project_id: Option<String>,
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let arguments = Arguments::parse();
    if let Some(id) = arguments.project_id {
        let client = ApiClient::global_from_env()?.with_project_id(&id)?;
        return print_json(&client.get("/api/models")?);
    }
    let value = tokio::runtime::Builder::new_current_thread().enable_all().build()?
        .block_on(herdr_trackr::model_catalog::discover(arguments.cwd.as_deref()))
        .map_err(anyhow::Error::msg)?;
    print_json(&value)
}
