use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use trackr_agent_tools::{ApiClient, parse_id, print_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-models",
    about = "Print credential-available models with canonical provider/model selectors",
    after_help = "With --project-id, query only that project's configured model catalog through the Rust backend. Without it, use shared local OMP discovery without calling the backend. TRACKR_OMP_BIN must be an absolute existing executable path; an invalid override fails without fallback. Otherwise searches inherited PATH, then ~/.local/bin, ~/.bun/bin, ~/.local/share/bun/bin and ~/.local/share/npm/bin. Preserves HOME/provider configuration; OMP performs credential filtering. Available preferred selectors lead in order: openai-codex/gpt-6-luna, openai-codex/gpt-6.1-sol, openai-codex/gpt-6.1-terra, openai-codex/gpt-6-astra. Available legacy entries remain selectable; unavailable models are never fabricated. Copy selector verbatim into task.model or trackr-hierarchy create-agent --model; name is display-only. OpenAI Codex models use the openai-codex provider through OMP, not a separate Codex CLI."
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
