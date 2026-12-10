use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::types::{ControlManagedAgent, CreateManagedAgent, UpdateManagedAgent};
use serde_json::Value;
use trackr_agent_tools::{ApiClient, parse_id, print_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-agent",
    about = "Manage durable named agents in a Trackr project",
    after_help = "Uses TASK_TRACKER_PROJECT_ID or the selected project; --project-id overrides scope. Managed UUID owners are distinct from native pane IDs. Create immediately provisions the exact configured name and model in the verified workspace/cwd: no project prefix, sequence suffix, word splitting, prompt, Play or existing-session adoption. Installed Herdr rejects duplicate live names globally; collisions surface visibly without a suffix or adoption. Retained metadata identities never merge by name. A confirmed native exit or close retires the corresponding owner instead of relaunching it. An unreachable server or incomplete snapshot does not prove deletion. Assign task agent_id or --agent-id; omission/null uses Shared model agent, update omission preserves assignment. Update requires name, color and exact model; confirmed model switches preserve identity and conversation. Delete cancels/drains exact owned work and removes owned native runtimes and roster projection despite task/history references. Tasks, results and conversations remain under a paused nonadmissible tombstone excluded from lists, capacity, new assignments and restoration; retained tasks need explicit reassignment. Cleanup errors and unknown outcomes are not success; read back rather than replaying mutations. Agent Play grants permission only; project Play and quota remain authoritative. Agent Pause holds managed boundaries without cancellation. Guarded trackr-hierarchy deletion also queue-resolves exact owned managed/shared panes; unknown ownership, changed scopes and unreachable native targets reject."
)]
struct Arguments {
    #[arg(long, global = true, value_parser = parse_id)]
    project_id: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List the reconciled named roster. Confirmed missing owners and legacy orphans retire even while paused; a failed Herdr read does not retire an owner.
    List,
    /// Read one roster identity; another project's ID is not accessible.
    Get {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Create an identity and its idle workspace runtime using an exact available model; no prompt or Play.
    /// With paired sources, open the normal two-source Herdr viewer and select an Editable workspace; new owners are not created in legacy workspaces.
    /// A full project roster returns 409 before model discovery; nothing is provisioned.
    Create {
        /// Authored name only; UI labels add the model automatically, e.g. Architecture (Astra).
        #[arg(long)]
        name: String,
        #[arg(long)]
        model: String,
        /// Lowercase #rrggbb (quote the value in your shell).
        #[arg(long)]
        color: String,
    },
    /// Replace name, color and exact model, preserving identity and native conversation/context.
    /// Active switches apply to subsequent model boundaries and retain current-call provenance.
    /// Agents places Edit (E keycap) between Details and Delete; mouse or keyboard opens the full editor.
    /// Right-click anywhere in an agent header for this operation with current color/model unchanged.
    /// Context menus and compact rename dialogs follow the cursor, clamped to the viewport.
    Update {
        #[arg(value_parser = parse_id)]
        id: String,
        /// Authored name only; UI labels add the model automatically, e.g. Architecture (Astra).
        #[arg(long)]
        name: String,
        /// Exact credential-available provider/model selector from trackr-models.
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
    /// Hold this agent at managed model/tool boundaries without cancellation.
    /// At serial limit 1 an ordinary paused FIFO head waits. If this owner has a pending
    /// goal retry or repair, independent eligible work may use the free slot without
    /// changing that retry's owner or bypassing prerequisites or ordered route barriers.
    Pause {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Force-delete this owner and exact owned runtimes; cancel work, retain task/session history.
    /// Whole-header right-click Delete and Delete on a selected named lane perform this same operation.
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
