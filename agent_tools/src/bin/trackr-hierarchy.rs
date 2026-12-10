use std::process;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use herdr_trackr::types::{CreateAgent, CreateTab, FocusNativeAgent, NativeAgentTarget, UpdateNativeAgent};
use serde_json::Value;
use trackr_agent_tools::{ApiClient, parse_id, print_json};

#[derive(Debug, Parser)]
#[command(
    about = "Inspect Herdr hierarchy and manage native agents in verified project workspaces (excluding Trace Helper)",
    after_help = "Creation requires the exact verified workspace and project cwd; --model is an exact credential-available selector, never a session default. Names are passed exactly; installed Herdr rejects duplicate live names globally, without suffixing or adopting an existing agent. Focus/rename/delete require explicit --project-id, --workspace-id, --tab-id and --expected-name; positional ID is an opaque native pane ID, not a managed UUID. native_mutable controls direct live rename only. Delete queue-resolves exact owned managed/shared slots, cancels/drains owned work and closes the exact witnessed pane, or confirms a historically witnessed pane genuinely absent with a fresh authenticated snapshot in the same scope. Unknown ownership, foreign/changed scopes and unreachable/unknown outcomes reject, never implying absence or success. Tasks, results and conversations remain; endpoint/workspace/pane/tab/session-file tombstones exclude deleted owners from the roster and restoration without hiding a reused pane's different journal. Historical guards come from scoped native_source; required agent_deleted marks deleted projections. Final-pane deletion keeps one empty no-focus Terminal tab to preserve the workspace. No unrelated pane/workspace closes or automatic mutation retry. Native model/color/playback are not editable."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List the addressed workspace hierarchy. Without project scope, read the historical primary.
    /// Native Context pickers require context_eligible:true on the exact selected occupation.
    /// Bare Herdr agents stay listed with false; missing on older backends means false.
    /// Named managed owners use separate roster rules. This hint grants no access.
    List(SourceScope),
    /// List the addressed workspace. Without project scope, list the historical primary's workspaces.
    Spaces(SourceScope),
    /// Create a tab in an exact verified project-bound workspace using its configured cwd.
    CreateTab {
        #[command(flatten)]
        scope: SourceScope,
        #[arg(value_name = "WORKSPACE_ID")]
        workspace_id: String,
        name: String,
    },
    /// Create an agent in a free pane of a verified project-bound workspace using project cwd.
    /// Paired sources require the connected normal two-source Herdr viewer and an Editable workspace. This bare native launch does not enroll an editor owner.
    CreateAgent {
        #[command(flatten)]
        scope: SourceScope,
        #[arg(value_name = "PANE_ID")]
        pane_id: String,
        /// Nonempty, exactly trimmed name; up to 512 Unicode characters, no controls.
        name: String,
        /// Exact credential-available provider/model selector from trackr-models.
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
    /// Rename an exact live native pane in place; no model/color/playback or session change.
    /// Requires Herdr to verify the same live occupancy at mutation; otherwise rejects.
    /// Graph-header right-click Rename uses these same guards in the compact Rename Agent dialog.
    RenameAgent {
        #[command(flatten)]
        target: NativeTarget,
        /// Exact occupancy_id UUID from the originally selected hierarchy row.
        #[arg(long)]
        expected_occupancy_id: uuid::Uuid,
        /// Nonempty, exactly trimmed new name; up to 512 Unicode characters, no controls.
        name: String,
    },
    /// Force-delete an exact native/owned managed/shared pane; cancel/drain owned work and preserve history.
    /// Herdr must verify the same occupant or returned idle shell before closing.
    /// Graph-header right-click Delete and Delete on a selected live native lane use these same guards.
    /// A final-pane deletion first keeps one empty no-focus Terminal tab, preserving its workspace/project.
    /// Retained shared-worker tasks cannot recreate it on Play, restart or import.
    /// Explicit task Todo/Doing requeue, assignment or model change authorizes replacement.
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
    /// Exact witnessed native name; stale guards reject rather than retarget.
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
