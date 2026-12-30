use std::process;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use herdr_trackr::types::{CreateAgent, CreateTab, FocusNativeAgent, NativeAgentTarget, UpdateNativeAgent};
use serde_json::Value;
use trackr_agent_tools::{ApiClient, parse_id, print_json};

#[derive(Debug, Parser)]
#[command(
    about = "Inspect Herdr workspaces and manage native agents in verified project workspaces (excluding Trace Helper)",
    after_help = "Create uses the verified workspace and the project's working directory. For --model, copy an available selector exactly. There's no session default. Herdr uses names as given and rejects duplicate live names across all projects. It won't add a suffix or reuse an existing agent.\n\nFor focus, rename and delete, supply --project-id, --workspace-id, --tab-id and --expected-name. Use the native pane ID as the positional ID, not a managed UUID. native_mutable applies only to renaming a live pane. You can't edit the native model, color or playback.\n\nBefore deleting a managed or shared pane, Trackr checks its owner with the queue, cancels that owner's work and waits for cleanup. It closes only the verified pane. For a historical pane, a fresh authenticated snapshot of the same scope must confirm it's gone. Unknown ownership, a different or changed scope, an unreachable target or an uncertain result all fail the check. Trackr won't retry automatically or close unrelated panes or workspaces.\n\nTasks, results and conversations remain. Trackr records the deleted endpoint, workspace, pane, tab and session file to keep that owner out of the roster and prevent restoration. A new journal on a reused pane stays visible. For historical checks, use the scoped native_source and its required agent_deleted flag. Deleting the last pane leaves an empty Terminal tab without taking focus, so the workspace stays open."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show the workspace hierarchy. Without a project, use the original primary source.
    /// Native Context pickers require context_eligible:true for the selected pane occupant.
    /// Bare Herdr agents appear with false. Treat a missing field on older backends as false.
    /// Named managed agents follow separate roster rules. This flag doesn't grant access.
    List(SourceScope),
    /// Show the selected workspace. Without a project, list workspaces on the original primary source.
    Spaces(SourceScope),
    /// Create a tab in the project's verified workspace, using its configured working directory.
    CreateTab {
        #[command(flatten)]
        scope: SourceScope,
        #[arg(value_name = "WORKSPACE_ID")]
        workspace_id: String,
        name: String,
    },
    /// Create an agent in a free pane of the project's verified workspace, using the project's working directory.
    /// With paired sources, connect both in the standard Herdr viewer and choose an Editable workspace. This native launch doesn't register an editor owner.
    CreateAgent {
        #[command(flatten)]
        scope: SourceScope,
        #[arg(value_name = "PANE_ID")]
        pane_id: String,
        /// Name: 1–512 Unicode characters, no control characters or leading or trailing whitespace.
        name: String,
        /// Copy an available provider/model selector exactly from trackr-models.
        #[arg(long, value_name = "PROVIDER/MODEL")]
        model: String,
    },
    /// Focus a live agent in Herdr and Trackr. Does not send input, start work or change playback.
    FocusAgent {
        #[command(flatten)]
        target: NativeTarget,
        /// Required occupancy_id from the original hierarchy selection; never refresh it at submission.
        #[arg(long)]
        expected_occupancy_id: uuid::Uuid,
    },
    /// Rename a live native pane without changing its model, color, playback or session.
    /// Herdr must verify that the same agent still occupies the pane when you rename it.
    /// Graph-header right-click Rename uses these same guards in the compact Rename Agent dialog.
    RenameAgent {
        #[command(flatten)]
        target: NativeTarget,
        /// Exact occupancy_id UUID from the originally selected hierarchy row.
        #[arg(long)]
        expected_occupancy_id: uuid::Uuid,
        /// New name: 1–512 Unicode characters, no control characters or leading or trailing whitespace.
        name: String,
    },
    /// Force-delete the selected native, managed or shared pane. Cancel its work and wait for cleanup. History is kept.
    /// Herdr must verify the same occupant or returned idle shell before closing.
    /// Graph-header right-click Delete and Delete on a selected live native lane use these same guards.
    /// Deleting the last pane leaves an empty Terminal tab without taking focus, preserving the workspace and project.
    /// For retained tasks, Play, restart and import can't recreate a deleted shared worker.
    /// To allow a replacement, requeue a task as Todo or Doing, assign it or change its model.
    DeleteAgent {
        #[command(flatten)]
        target: NativeTarget,
        /// Required for live deletion; omit only to verify historical absence.
        #[arg(long)]
        expected_occupancy_id: Option<uuid::Uuid>,
    },
}

#[derive(Debug, Args)]
struct SourceScope {
    /// Address this project instead of TASK_TRACKER_PROJECT_ID. Raw creation requires scope in coexistence.
    #[arg(long, value_parser = parse_id)]
    project_id: Option<String>,
}

#[derive(Debug, Args)]
struct NativeTarget {
    /// Exact opaque pane ID from live hierarchy or scoped historical native_source, not a managed UUID.
    #[arg(value_name = "PANE_ID")]
    id: String,
    /// Explicit project UUID; never inferred from selection or environment.
    #[arg(long, value_parser = parse_id)]
    project_id: String,
    #[arg(long)]
    workspace_id: String,
    #[arg(long)]
    tab_id: String,
    /// Copy the original native name exactly. If it has changed, the command fails rather than targeting another agent.
    #[arg(long)]
    expected_name: String,
}

fn native_agent_url(client: &ApiClient, target: &NativeTarget) -> Result<reqwest::Url> {
    anyhow::ensure!(
        !target.id.is_empty() && !matches!(target.id.as_str(), "." | ".."),
        "id must be an exact native pane ID"
    );
    let mut url = reqwest::Url::parse(client.base_url())?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("API URL cannot contain a hierarchy path"))?
        .extend(["api", "hierarchy", "agents", target.id.as_str()]);
    url.query_pairs_mut()
        .append_pair("project_id", &target.project_id);
    Ok(url)
}

fn request_path<'a>(client: &ApiClient, url: &'a reqwest::Url) -> &'a str {
    // native_agent_url starts with this client's validated, normalized origin.
    &url.as_str()[client.base_url().len()..]
}

fn tab_payload(workspace_id: String, name: String) -> serde_json::Result<Value> {
    serde_json::to_value(CreateTab { workspace_id, name })
}

fn agent_payload(pane_id: String, name: String, model: String) -> serde_json::Result<Value> {
    serde_json::to_value(CreateAgent {
        pane_id,
        name,
        model,
    })
}

fn run(cli: Cli) -> Result<()> {
    let client = match &cli.command {
        Command::List(scope) | Command::Spaces(scope) | Command::CreateTab { scope, .. }
        | Command::CreateAgent { scope, .. } => match &scope.project_id {
            Some(id) => ApiClient::global_from_env()?.with_project_id(id)?,
            None => ApiClient::from_env()?,
        },
        Command::FocusAgent { .. } | Command::RenameAgent { .. } | Command::DeleteAgent { .. } =>
            ApiClient::global_from_env()?,
    };
    let response = match cli.command {
        Command::List(_) => client.get("/api/hierarchy")?,
        Command::Spaces(_) => client.get("/api/spaces")?,
        Command::CreateTab { workspace_id, name, .. } => {
            client.post("/api/hierarchy/tabs", &tab_payload(workspace_id, name)?)?
        }
        Command::CreateAgent {
            pane_id,
            name,
            model,
            ..
        } => client.post(
            "/api/hierarchy/agents",
            &agent_payload(pane_id, name, model)?,
        )?,
        Command::FocusAgent { target, expected_occupancy_id } => {
            let mut url = native_agent_url(&client, &target)?;
            url.path_segments_mut().expect("validated HTTP origin").push("focus");
            client.post(
                request_path(&client, &url),
                &serde_json::to_value(FocusNativeAgent {
                    workspace_id: target.workspace_id,
                    tab_id: target.tab_id,
                    expected_name: target.expected_name,
                    expected_occupancy_id,
                })?,
            )?
        }
        Command::RenameAgent { target, expected_occupancy_id, name } => {
            let url = native_agent_url(&client, &target)?;
            client.put(
                request_path(&client, &url),
                &serde_json::to_value(UpdateNativeAgent {
                    workspace_id: target.workspace_id,
                    tab_id: target.tab_id,
                    expected_name: target.expected_name,
                    expected_occupancy_id,
                    name,
                })?,
            )?
        }
        Command::DeleteAgent { target, expected_occupancy_id } => {
            let mut url = native_agent_url(&client, &target)?;
            let guard = NativeAgentTarget {
                workspace_id: target.workspace_id,
                tab_id: target.tab_id,
                expected_name: target.expected_name,
            };
            url.query_pairs_mut()
                .append_pair("workspace_id", &guard.workspace_id)
                .append_pair("tab_id", &guard.tab_id)
                .append_pair("expected_name", &guard.expected_name);
            if let Some(occupancy) = expected_occupancy_id {
                url.query_pairs_mut().append_pair("expected_occupancy_id", &occupancy.to_string());
            }
            client.delete(request_path(&client, &url))?
        }
    };
    print_json(&response)
}

fn main() {
    if let Err(error) = herdr_trackr::set_process_name().and_then(|()| run(Cli::parse())) {
        eprintln!("{error:#}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_requires_original_occupancy() {
        let args = ["trackr-hierarchy", "focus-agent", "pane", "--project-id",
            "00000000-0000-4000-8000-000000000001", "--workspace-id", "w", "--tab-id", "t",
            "--expected-name", "Agent"];
        assert!(Cli::try_parse_from(args).is_err());
        let selected = "00000000-0000-4000-8000-000000000002";
        let cli = Cli::try_parse_from(args.into_iter().chain(["--expected-occupancy-id", selected])).unwrap();
        let Command::FocusAgent { expected_occupancy_id, .. } = cli.command else { panic!() };
        assert_eq!(expected_occupancy_id.to_string(), selected);
    }

    #[test]
    fn agent_creation_requires_and_preserves_the_exact_model_selector() {
        assert!(
            Cli::try_parse_from(["trackr-hierarchy", "create-agent", "pane", "agent"]).is_err()
        );
        let cli = Cli::try_parse_from([
            "trackr-hierarchy",
            "create-agent",
            "pane",
            "agent",
            "--model",
            "openai-codex/gpt-5.6-luna",
        ])
        .unwrap();
        let Command::CreateAgent {
            pane_id,
            name,
            model,
            ..
        } = cli.command
        else {
            panic!("agent creation expected");
        };
        assert_eq!(
            agent_payload(pane_id, name, model).unwrap(),
            serde_json::json!({
                "pane_id": "pane",
                "name": "agent",
                "model": "openai-codex/gpt-5.6-luna",
            })
        );
    }
}
