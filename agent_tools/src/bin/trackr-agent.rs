use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::types::{ControlManagedAgent, CreateManagedAgent, UpdateManagedAgent};
use serde_json::Value;
use trackr_agent_tools::{ApiClient, parse_id, print_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-agent",
    about = "Manage named agents in a Trackr project",
    after_help = "Use --project-id to override TASK_TRACKER_PROJECT_ID or the selected project. Managed agents have UUIDs, not native pane IDs.\n\nCreate starts an idle agent in the verified workspace and working directory. It uses the name and model exactly as supplied, without adding a project prefix or suffix, splitting words, sending a prompt or pressing Play. Herdr rejects duplicate live names across all projects. Trackr won't reuse an existing session or merge records by name.\n\nA confirmed exit or close retires the agent instead of restarting it. An unreachable server or incomplete snapshot doesn't prove the agent is gone.\n\nAssign tasks with agent_id or --agent-id. On creation, omitting agent_id or setting it to null uses Shared model agent mode. On update, omission keeps the assignment. Updating an agent requires name, color and the exact model. A confirmed model change keeps its identity and conversation.\n\nPlay allows the agent to run only when project Play and quota permit. Pause holds it between model or tool calls without cancelling work.\n\nDelete cancels the agent's work, waits for cleanup and removes its native runtimes and roster entry even if tasks or history still reference it. Trackr keeps tasks, results and conversations under a paused, deleted record. It won't list, count, restore or assign work to that agent. Reassign retained tasks explicitly. If cleanup fails or the outcome is unclear, check the current state instead of repeating the change.\n\ntrackr-hierarchy also checks the queue before deleting managed or shared panes. It rejects a deletion if ownership is unknown, the scope changed or the native target is unreachable."
)]
struct Arguments {
    #[arg(long, global = true, value_parser = parse_id)]
    project_id: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List named agents after checking Herdr. Confirmed missing agents and legacy orphans retire even while paused. A failed check doesn't retire an agent.
    List,
    /// Show one named agent in this project. IDs from other projects aren't accessible.
    Get {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Create an idle agent with an available model. This doesn't send a prompt or press Play.
    /// For paired sources, open the standard two-source Herdr viewer and select an Editable workspace.
    /// You can't create agents in legacy workspaces. A full roster returns 409 before Trackr looks up models or creates anything.
    Create {
        /// Enter the name only. Trackr adds the model to the label, for example Architecture (Astra).
        #[arg(long)]
        name: String,
        #[arg(long)]
        model: String,
        /// Lowercase #rrggbb (quote the value in your shell).
        #[arg(long)]
        color: String,
    },
    /// Change the name, color and model without losing the agent's identity, conversation or context.
    /// If a call is in progress, it stays attributed to its original model. Later calls use the new model.
    /// Trackr also picks up Herdr /model changes when it refreshes the roster, even while the agent is active.
    /// Agents, Kanban and Graph show the current model and its label (Luna, Terra, Sol or Astra).
    ///
    /// In Agents, choose Edit between Details and Delete or press E to open the full editor.
    /// To rename without changing color or model, right-click anywhere in the agent header.
    /// The menu and compact rename dialog open near the pointer and stay on screen.
    Update {
        #[arg(value_parser = parse_id)]
        id: String,
        /// Enter the name only. Trackr adds the model to the label, for example Architecture (Astra).
        #[arg(long)]
        name: String,
        /// Copy an available provider/model selector exactly from trackr-models.
        #[arg(long, value_name = "PROVIDER/MODEL")]
        model: String,
        /// Lowercase #rrggbb (quote the value in your shell).
        #[arg(long)]
        color: String,
    },
    /// Permit this agent to run; project Play is still required.
    Play {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Pause between model or tool calls without cancelling work.
    /// With a concurrency limit of 1, a paused task normally waits at the front of the queue.
    /// If this agent has a pending goal retry or repair, eligible independent work can use the
    /// free slot. The retry keeps its owner, and prerequisites and route order still apply.
    Pause {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Force-delete this agent and its runtimes. This cancels its work but keeps task and session history.
    /// Right-click anywhere in the header and choose Delete, or press Delete on a selected named lane, for the same result.
    Delete {
        #[arg(value_parser = parse_id)]
        id: String,
    },
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let arguments = Arguments::parse();
    let mut client = ApiClient::from_env()?;
    if let Some(project_id) = arguments.project_id {
        client = client.with_project_id(&project_id)?;
    }
    print_json(&execute(client, arguments.command)?)
}

fn execute(client: ApiClient, command: Command) -> Result<Value> {
    match command {
        Command::List => Ok(client.get("/api/managed-agents")?),
        Command::Get { id } => Ok(client.get(&format!("/api/managed-agents/{id}"))?),
        Command::Create { name, model, color } => {
            let input = CreateManagedAgent { name, model, color }.normalize()?;
            Ok(client.post("/api/managed-agents", &serde_json::to_value(input)?)?)
        }
        Command::Update {
            id,
            name,
            color,
            model,
        } => {
            let input = UpdateManagedAgent { name, color, model }.normalize()?;
            Ok(client.put(
                &format!("/api/managed-agents/{id}"),
                &serde_json::to_value(input)?,
            )?)
        }
        Command::Play { id } => control(client, &id, true),
        Command::Pause { id } => control(client, &id, false),
        Command::Delete { id } => Ok(client.delete(&format!("/api/managed-agents/{id}"))?),
    }
}

fn control(client: ApiClient, id: &str, playing: bool) -> Result<Value> {
    Ok(client.post(
        &format!("/api/managed-agents/{id}/playback"),
        &serde_json::to_value(ControlManagedAgent { playing })?,
    )?)
}
