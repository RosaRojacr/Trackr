use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::project_saves::LoadProject;
use herdr_trackr::types::{CreateProject, NativeSourceChoice, ProjectAgentLimit, ProjectParallelism, UpdateProject};
use serde_json::{Value, json};
use trackr_agent_tools::{ApiClient, parse_id, print_json};
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "trackr-project",
    about = "Manage projects and their Herdr workspaces, snapshots and imported history",
    after_help = "Create needs no workspace identity or directory: the backend creates the matching Herdr workspace and derives its configuration. Omitting NAME requests Workspace N. Without --native-source, create uses the historical primary. Create generates an operation UUID unless --operation-id is supplied, and prints the exact request to stderr before sending it. Retain that evidence; an explicit retry must use the same API origin, source choice, name choice and operation UUID. Never use a fresh UUID to retry an unknown outcome. Rename requires the observed binding revision and your retained operation UUID. For a disconnected workspace, restore its exact configured directory then reconcile ID. Reconcile refreshes the same durable workspace and can reopen a safely closed queue paused; it never creates a workspace or executes a task. Project selection never focuses Herdr."
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List projects with binding status, revision, errors and operation receipts.
    List,
    /// Create a project and matching Herdr workspace; omit NAME for Workspace N.
    Create {
        name: Option<String>,
        /// Reuse the original UUID for an exact retry; generated when omitted.
        #[arg(long, value_parser = parse_id)]
        operation_id: Option<String>,
        /// Select a source for this NEW workspace. private_editor requires configured coexistence.
        #[arg(long, value_enum)]
        native_source: Option<NativeSourceChoice>,
    },
    /// Inspect a project's source and editor capability; never an edit grant.
    NativeSource {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Rename the bound project/workspace using the last observed binding revision.
    /// Workspace-tab Rename opens a cursor-anchored compact overlay with Name, Save and Cancel.
    Rename {
        #[arg(value_parser = parse_id)]
        id: String,
        name: String,
        #[arg(long)]
        expected_binding_revision: u64,
        #[arg(long, value_parser = parse_id)]
        operation_id: String,
    },
    /// Set concurrency even while active (1 = serial default, 2..16 = independent owners); never presses Play.
    /// Raising admits eligible work when same-owner, physical-agent, prerequisite and exclusive barriers permit.
    /// Lowering holds new admissions above the cap without cancelling or restarting active work; Pause stays paused.
    Parallelism {
        #[arg(value_parser = parse_id)]
        id: String,
        #[arg(value_parser = clap::value_parser!(u16).range(1..=16))]
        limit: u16,
    },
    /// Set managed roster capacity (1..65535, project default 16), not task concurrency.
    /// A limit below the current roster rejects with 409; existing agents are never removed.
    AgentLimit {
        #[arg(long, value_parser = parse_id)]
        id: String,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=65535))]
        limit: u16,
    },
    /// Delete this project and its native workspace after owned-work cleanup; the last project is allowed.
    /// Workspace-tab right-click menus follow the cursor and contain only Rename/Delete; recovery/history remain separate.
    Delete {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Reconnect the exact workspace after restoring its directory; safely closed queues reopen paused.
    /// Exact Ready readback wakes an existing queue for guarded attempt reconciliation.
    /// The wake does not advance watchdog evidence, change Play/Pause intent or release holds.
    Reconcile {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Save the selected or pinned project without changing its execution.
    Save {
        /// Override TASK_TRACKER_PROJECT_ID for this save.
        #[arg(long, value_parser = parse_id)]
        project_id: Option<String>,
    },
    /// List valid project save filenames and the backend's saves directory globally.
    ListSaves,
    /// Create and select a NEW paused project from a save; ignore pinned scope.
    /// Validate the save before workspace discovery or import writes.
    /// Imported managed Doing stays Doing/Idle. Archived native failures appear as Done/Failed; neither restores execution authority.
    /// On 201 the returned project UUID is committed. If workspace_binding.status is not ready, inspect this exact UUID with list; do not repeat Load.
    Load {
        /// Single .json filename from list-saves, never a path.
        #[arg(value_parser = parse_filename)]
        filename: String,
    },
    /// Read imported historical evidence, never live execution claims.
    History {
        /// Override TASK_TRACKER_PROJECT_ID for this history read.
        #[arg(long, value_parser = parse_id)]
        project_id: Option<String>,
    },
}

fn parse_filename(value: &str) -> Result<String, String> {
    herdr_trackr::project_saves::validate_filename(value).map_err(|error| error.to_string())?;
    Ok(value.to_owned())
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let arguments = Arguments::parse();
    let response = execute(ApiClient::from_env()?, arguments.command)?;
    print_json(&response)
}

fn execute(client: ApiClient, command: Command) -> Result<Value> {
    match command {
        Command::List => Ok(client.get("/api/projects")?),
        Command::NativeSource { id } => Ok(client.get(&format!("/api/project-native-source?project_id={id}"))?),
        Command::Create { name, operation_id, native_source } => {
            let operation_id = match operation_id {
                Some(id) => id.parse()?,
                None => Uuid::new_v4(),
            };
            let input = CreateProject { name, operation_id }.normalize()?;
            let body = serde_json::to_value(input)?;
            let path = match native_source {
                None => "/api/projects",
                Some(NativeSourceChoice::Legacy) => "/api/projects?native_source=legacy",
                Some(NativeSourceChoice::PrivateEditor) => "/api/projects?native_source=private_editor",
            };
            eprintln!(
                "Project creation request (retain for exact retry): {}",
                json!({
                    "api_url": client.base_url(),
                    "method": "POST",
                    "path": path,
                    "body": body,
                })
            );
            Ok(client.post(path, &body)?)
        }
        Command::Rename {
            id,
            name,
            expected_binding_revision,
            operation_id,
        } => {
            let input = UpdateProject {
                name,
                expected_binding_revision,
                operation_id: operation_id.parse()?,
            }
            .normalize()?;
            Ok(client.patch(
                &format!("/api/projects/{id}"),
                &serde_json::to_value(input)?,
            )?)
        }
        Command::Parallelism { id, limit } => {
            let input = ProjectParallelism {
                max_parallel_tasks: limit,
            };
            input.validate()?;
            Ok(client.put(
                &format!("/api/projects/{id}/parallelism"),
                &serde_json::to_value(input)?,
            )?)
        }
        Command::AgentLimit { id, limit } => {
            let input = ProjectAgentLimit { max_agents: limit };
            input.validate()?;
            Ok(client.put(
                &format!("/api/projects/{id}/agent-limit"),
                &serde_json::to_value(input)?,
            )?)
        }
        Command::Delete { id } => Ok(client.delete(&format!("/api/projects/{id}"))?),
        Command::Reconcile { id } => {
            Ok(client.post(&format!("/api/projects/{id}/reconcile"), &json!({}))?)
        }
        Command::Save { project_id } => {
            let client = match project_id {
                Some(id) => client.with_project_id(&id)?,
                None => client,
            };
            Ok(client.post("/api/project-saves", &json!({}))?)
        }
        Command::ListSaves => Ok(client.get("/api/project-saves")?),
        Command::Load { filename } => {
            let input = LoadProject { filename };
            input.validate()?;
            Ok(client.post("/api/project-load", &serde_json::to_value(input)?)?)
        }
        Command::History { project_id } => {
            let client = match project_id {
                Some(id) => client.with_project_id(&id)?,
                None => client,
            };
            Ok(client.get("/api/project-history")?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_source_is_an_exact_create_only_choice() {
        for choice in ["legacy", "private_editor"] {
            let cli = Arguments::try_parse_from(["trackr-project", "create", "--native-source", choice]).unwrap();
            assert!(matches!(cli.command, Command::Create { native_source: Some(source), .. } if source.as_str() == choice));
        }
        for choice in ["single", "private-editor", "/tmp/receiver", ""] {
            assert!(Arguments::try_parse_from(["trackr-project", "create", "--native-source", choice]).is_err());
        }
        assert!(Arguments::try_parse_from(["trackr-project", "native-source"]).is_err());
    }

    #[test]
    fn agent_limit_requires_explicit_valid_identity_and_integer_limit() {
        let id = "123e4567-e89b-42d3-a456-426614174000";
        for limit in ["0", "-1", "65536", "2.0", "true", "null"] {
            assert!(
                Arguments::try_parse_from([
                    "trackr-project",
                    "agent-limit",
                    "--id",
                    id,
                    "--limit",
                    limit
                ])
                .is_err()
            );
        }
        assert!(Arguments::try_parse_from(["trackr-project", "agent-limit", "--id", id]).is_err());
        assert!(
            Arguments::try_parse_from([
                "trackr-project",
                "agent-limit",
                "--id",
                "../queue",
                "--limit",
                "2"
            ])
            .is_err()
        );
        for limit in ["1", "65535"] {
            assert!(matches!(
                Arguments::try_parse_from([
                    "trackr-project",
                    "agent-limit",
                    "--id",
                    id,
                    "--limit",
                    limit
                ])
                .unwrap()
                .command,
                Command::AgentLimit { .. }
            ));
        }
    }

    #[test]
    fn parallelism_rejects_invalid_limits_and_scope_overrides() {
        let id = "123e4567-e89b-42d3-a456-426614174000";
        for limit in ["0", "17", "-1", "65536", "2.0", "true", "null"] {
            assert!(
                Arguments::try_parse_from(["trackr-project", "parallelism", id, limit]).is_err()
            );
        }
        assert!(
            Arguments::try_parse_from([
                "trackr-project",
                "parallelism",
                id,
                "2",
                "--project-id",
                id,
            ])
            .is_err()
        );
        assert!(
            Arguments::try_parse_from(["trackr-project", "parallelism", "../queue", "2",]).is_err()
        );
    }

    #[test]
    fn rejects_paths_and_destination_scopes_before_loading() {
        for filename in [
            "../project.json",
            "/tmp/project.json",
            "a\\b.json",
            ".",
            "project.txt",
        ] {
            assert!(Arguments::try_parse_from(["trackr-project", "load", filename]).is_err());
        }
        assert!(
            Arguments::try_parse_from([
                "trackr-project",
                "load",
                "project.json",
                "--project-id",
                "123e4567-e89b-42d3-a456-426614174000",
            ])
            .is_err()
        );
        assert!(
            Arguments::try_parse_from(["trackr-project", "save", "--project-id", "not-a-uuid"])
                .is_err()
        );
        assert!(
            Arguments::try_parse_from(["trackr-project", "history", "--project-id", "../queue"])
                .is_err()
        );
        let arguments =
            Arguments::try_parse_from(["trackr-project", "load", "my saved project.json"]).unwrap();
        assert!(
            matches!(arguments.command, Command::Load { filename } if filename == "my saved project.json")
        );
    }
}
