use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::project_saves::LoadProject;
use herdr_trackr::types::{CreateProject, ProjectAgentLimit, ProjectParallelism, UpdateProject};
use serde_json::{Value, json};
use trackr_agent_tools::{ApiClient, parse_id, print_json, read_json};
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "trackr-project",
    about = "Manage projects and their Herdr workspaces, snapshots and imported history",
    after_help = "Create needs no workspace identity or directory. The backend creates the workspace on Editable in coexistence, or on the sole source in a single-source installation. Paired creation requires the connected normal two-source Herdr viewer. It never falls back. Omitting NAME requests Workspace N. Create generates an operation UUID unless --operation-id is supplied, and prints the exact request to stderr before sending it. Retain that evidence; retry only the same API origin, path, name and operation UUID. Do not resubmit a pre-upgrade primary request on Editable; inspect the original workspace first. Never use a fresh UUID to retry an unknown outcome. Rename requires the observed binding revision and your retained operation UUID. For a disconnected workspace, restore its exact configured directory then reconcile ID. Reconcile refreshes the same durable workspace and can reopen a safely closed queue paused; it never creates a workspace or executes a task. Project selection never focuses Herdr."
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
    },
    /// Inspect an enrolled project's source and editor capability; never an edit grant.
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
    /// Read this workspace's optional plain-text goals and independent revision.
    GetGoals {
        id: Uuid,
    },
    /// Inspect a revision-bound Rewrite or Auto-fill decision (reason is null if none).
    GetGoalsReview {
        id: Uuid,
    },
    /// Replace goals using {"goals":"plain text","expected_revision":N} from FILE or - (stdin).
    /// Up to 10000 Unicode scalar values, verbatim. Empty requests fresh inference from the graph.
    /// Resolve a decision by rewriting the goals or submitting empty text at its revision. Never presses Play.
    /// A project enrolled in a completion check rejects all goals writes, even identical text.
    SetGoals {
        id: Uuid,
        #[arg(value_name = "FILE|-")]
        json_source: String,
    },
    /// Read trusted criteria, candidate SHA-256, check status and findings for this explicit project.
    GetCompletionCheck {
        id: Uuid,
    },
    /// Submit an artifact digest from the checker's store, not a file to execute or a verdict.
    /// Read get-completion-check first. FILE or - contains expected_goals_revision,
    /// expected_candidate_sha256 (explicit null if none), and candidate_sha256 (64 lowercase hex).
    /// Stale or unconfigured submissions conflict; submission never presses Play.
    SubmitCompletionCandidate {
        id: Uuid,
        #[arg(value_name = "FILE|-")]
        json_source: String,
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
    /// A project enrolled in a completion check rejects deletion before cleanup or native close.
    /// Workspace-tab menus offer Rename, Delete and Set Workspace Goals; recovery/history remain separate.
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
    /// Validate the save, then verify Editable in coexistence (otherwise the sole source) before import. Paired creation requires the connected normal two-source Herdr viewer.
    /// Imported managed Doing stays Doing/Idle. Archived native failures appear as Done/Failed; neither restores execution authority.
    /// A save cannot restore a completion-check enrollment, candidate or verdict.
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
        Command::Create { name, operation_id } => {
            let operation_id = match operation_id {
                Some(id) => id.parse()?,
                None => Uuid::new_v4(),
            };
            let input = CreateProject { name, operation_id }.normalize()?;
            let body = serde_json::to_value(input)?;
            let path = "/api/projects";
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
        Command::GetGoals { id } => Ok(client.get_project_goals(id)?),
        Command::GetGoalsReview { id } => Ok(client.get_project_goals_review(id)?),
        Command::SetGoals { id, json_source } => {
            let body = read_json(&json_source)?;
            herdr_trackr::types::validate_authoring_scope("UpdateProjectGoals", &body)?;
            let update = serde_json::from_value(body)?;
            Ok(client.set_project_goals(id, update)?)
        }
        Command::GetCompletionCheck { id } => Ok(client.get(&format!("/api/projects/{id}/completion-check"))?),
        Command::SubmitCompletionCandidate { id, json_source } => {
            let body = read_json(&json_source)?;
            Ok(client.put(&format!("/api/projects/{id}/completion-check/candidate"), &body)?)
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
    fn goals_commands_require_explicit_id_and_write_body() {
        let id = "123e4567-e89b-42d3-a456-426614174000";
        assert!(matches!(Arguments::try_parse_from(["trackr-project", "get-goals", id]).unwrap().command,
            Command::GetGoals { .. }));
        assert!(matches!(Arguments::try_parse_from(["trackr-project", "get-goals-review", id]).unwrap().command,
            Command::GetGoalsReview { id: parsed } if parsed == Uuid::parse_str(id).unwrap()));
        assert!(matches!(Arguments::try_parse_from(["trackr-project", "set-goals", id, "-"]).unwrap().command,
            Command::SetGoals { json_source, .. } if json_source == "-"));
        for args in [vec!["get-goals"], vec!["get-goals", "../queue"], vec!["set-goals", id],
            vec!["get-goals", id, "--project-id", id], vec!["get-goals-review"],
            vec!["get-goals-review", "../queue"], vec!["get-goals-review", id, "--project-id", id]] {
            assert!(Arguments::try_parse_from(std::iter::once("trackr-project").chain(args)).is_err());
        }
    }

    #[test]
    fn completion_check_commands_require_an_explicit_project_and_only_take_candidate_json() {
        let id = "123e4567-e89b-42d3-a456-426614174000";
        assert!(matches!(Arguments::try_parse_from(["trackr-project", "get-completion-check", id]).unwrap().command,
            Command::GetCompletionCheck { id: parsed } if parsed == Uuid::parse_str(id).unwrap()));
        assert!(matches!(Arguments::try_parse_from(["trackr-project", "submit-completion-candidate", id, "-"]).unwrap().command,
            Command::SubmitCompletionCandidate { id: parsed, json_source } if parsed == Uuid::parse_str(id).unwrap() && json_source == "-"));
        for args in [vec!["get-completion-check"], vec!["get-completion-check", "../queue"],
            vec!["submit-completion-candidate", id], vec!["get-completion-check", id, "--project-id", id],
            vec!["submit-completion-candidate", id, "-", "--verdict", "passed"]] {
            assert!(Arguments::try_parse_from(std::iter::once("trackr-project").chain(args)).is_err());
        }
    }

    #[test]
    fn create_uses_installation_policy_and_rejects_source_selectors() {
        let cli = Arguments::try_parse_from(["trackr-project", "create"]).unwrap();
        assert!(matches!(cli.command, Command::Create { name: None, operation_id: None }));
        for choice in ["legacy", "private_editor", "/tmp/receiver"] {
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
