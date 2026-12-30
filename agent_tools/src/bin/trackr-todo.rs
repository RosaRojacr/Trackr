use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use trackr_agent_tools::{ApiClient, ApiError, parse_id, print_json, read_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-todo",
    about = "Inspect native OMP todos, link sources to projects and submit native operations",
    after_help = "Uses TASK_TRACKER_API_URL (default http://127.0.0.1:8000). For project commands, always pass --project-id. The CLI ignores TASK_TRACKER_PROJECT_ID and the backend's selected project. Sources are global and read-only here. The CLI doesn't accept or generate publication tokens or enrollment credentials.\n\nThe CLI prints the full backend JSON, including HTTP errors, and exits with an error on HTTP or transport failures. Neither HTTP success nor a pending transition confirms a native change. Check outcome and transitions until you see a committed native receipt. Closed includes both completed and abandoned items. It doesn't mean they all succeeded.\n\nKeep the exact operation JSON, UUID and guards. The CLI doesn't retry, refresh guards, generate UUIDs or mark work complete on its own. After a rejection or stale request, refresh sources, bindings and lists before deciding what to submit. If the result is unclear, inspect transitions and history before resending the identical UUID and body."
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List public snapshots for all native sources and show which are live, stale or offline.
    Sources,
    /// List explicit source bindings for one project, including capability and revision.
    Bindings(ProjectArguments),
    /// Create a binding for a source you've inspected. Sends expected_revision:null and never updates a binding.
    BindingCreate(BindingArguments),
    /// Update an existing binding using the todo binding revision you read, not the workspace revision.
    BindingUpdate {
        #[command(flatten)]
        binding: BindingArguments,
        #[arg(long)]
        expected_revision: u64,
    },
    /// Deactivate an exact binding without deleting native todo or transition history.
    BindingDelete {
        #[command(flatten)]
        project: ProjectArguments,
        #[arg(value_parser = parse_id)]
        binding_id: String,
        #[arg(long)]
        expected_revision: u64,
        #[arg(long, value_parser = parse_id)]
        operation_id: String,
    },
    /// List current and historical checklists, including phases, items and blockers, oldest first.
    ///
    /// For ordinary tasks, Graph uses the last exact task_id match, even if it's historical or marked
    /// absent. Never match by title or shared agent. Native data takes precedence over the saved preview
    /// without changing task_kind or adding tasks. Grouping shows nesting and order, not parallel work.
    /// Keep present, current, synchronization and identity_ambiguous. Closed includes abandoned items
    /// and doesn't imply success.
    ///
    /// In Kanban and Graph, a chevron beside the title points right when collapsed and down when expanded.
    /// Tasks without checklist items reserve no space for it. F10 toggles a checklist in the TUI only.
    /// Clicking the chevron in Graph keeps it under the pointer, even for Loop checklists at fractional zoom.
    /// Active unfinished lists open automatically. Others start collapsed. Your choice survives refreshes
    /// and view switches until activity, completion or generation changes. Expanding a list doesn't edit it.
    ///
    /// Standard tasks with checklist items turn teal (#2dd4bf) in both views and the inspector.
    /// Native initialization updates the color without changing task_kind. The color stays after
    /// collapse or completion and resets when the latest list is empty or absent.
    /// Graph connects the first and last item edges without crossing phase borders. There's no outgoing
    /// line after the final task. In ordinary Graph, parents and indented steps stack vertically.
    /// Scroll to see all steps. Zoom and window height never split them into columns.
    Lists(ProjectArguments),
    /// Read one page of immutable history. This won't fetch more pages or restore items.
    History {
        #[command(flatten)]
        list: ListArguments,
        /// Explicit page size, from 1 through 100.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: u32,
        /// Exact u64 next_cursor returned by the backend; omit for the first page.
        #[arg(long)]
        cursor: Option<u64>,
    },
    /// Show saved transitions and their status: pending, applied, replayed, rejected or uncertain.
    Transitions(ListArguments),
    /// Submit one native operation, not a local status edit; requires an explicit edit binding.
    #[command(
        after_help = "Choose exactly one: --operation-json JSON or --operation-file FILE (- reads stdin). Native operations: init, start, done, rm, drop, block, unblock, append. The CLI passes the object unchanged to Rust and the native runtime for validation. It doesn't trim text, remap statuses or drop fields.\n\nSupply all guards and keep the operation UUID. For --expected-generation-id-json, copy the observed generation as a quoted JSON string or explicit null. This flag is required.\n\nYou can edit only the current, live, committed list in its matching ready workspace, and only if its identity is unambiguous. Each source can have only one unresolved transition. The backend may report pending, rejected or uncertain. Only a native receipt confirms the change."
    )]
    Transition {
        #[command(flatten)]
        list: ListArguments,
        #[arg(long, value_parser = parse_id)]
        operation_id: String,
        /// Exact opaque native_revision from the accepted list snapshot.
        #[arg(long)]
        expected_revision: String,
        #[arg(long, value_parser = parse_id)]
        expected_source_instance_id: String,
        #[arg(long)]
        expected_branch_id: String,
        /// Required JSON string or null, copied from generation_id; never inferred.
        #[arg(long, value_name = "JSON_STRING_OR_NULL", value_parser = parse_generation)]
        expected_generation_id_json: Value,
        #[command(flatten)]
        operation: OperationArguments,
    },
}

#[derive(Debug, Args)]
struct ProjectArguments {
    /// Exact project UUID; no selected-project or environment fallback.
    #[arg(long, value_parser = parse_id)]
    project_id: String,
}

#[derive(Debug, Args)]
struct ListArguments {
    #[command(flatten)]
    project: ProjectArguments,
    /// Canonical list UUID, not a task ID, label, generation ID or display position.
    #[arg(value_parser = parse_id)]
    list_id: String,
}

#[derive(Debug, Args)]
struct BindingArguments {
    #[command(flatten)]
    project: ProjectArguments,
    #[arg(value_parser = parse_id)]
    source_id: String,
    /// Exact source sequence accepted from public source discovery.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    expected_source_sequence: u64,
    /// Exact project.workspace_binding.revision from the accepted ready workspace.
    #[arg(long)]
    expected_workspace_revision: u64,
    /// Explicit observe (read-only) or edit (guarded native writes) capability.
    #[arg(long, value_parser = ["observe", "edit"])]
    capability: String,
    #[arg(long, value_parser = parse_id)]
    operation_id: String,
}

#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
struct OperationArguments {
    /// Serialized native operation object; preserve the original for explicit retries.
    #[arg(long, value_name = "JSON")]
    operation_json: Option<String>,
    /// File containing the native operation object, or - for stdin; never rewritten.
    #[arg(long, value_name = "FILE")]
    operation_file: Option<String>,
}

fn parse_generation(value: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(value).map_err(|error| error.to_string())?;
    if value.is_null() || value.is_string() {
        Ok(value)
    } else {
        Err("generation must be a JSON string or explicit null".into())
    }
}

fn binding_request(binding: BindingArguments, expected_revision: Option<u64>) -> (String, Value) {
    (
        format!("/api/projects/{}/todo-bindings", binding.project.project_id),
        json!({
            "source_id": binding.source_id,
            "expected_source_sequence": binding.expected_source_sequence,
            "expected_workspace_revision": binding.expected_workspace_revision,
            "expected_revision": expected_revision,
            "capability": binding.capability,
            "operation_id": binding.operation_id,
        }),
    )
}

fn list_path(list: &ListArguments) -> String {
    format!(
        "/api/projects/{}/todo-lists/{}",
        list.project.project_id, list.list_id
    )
}

fn execute(client: &ApiClient, command: Command) -> Result<Value> {
    Ok(match command {
        Command::Sources => client.get("/api/todo-sources")?,
        Command::Bindings(project) => client.get(&format!(
            "/api/projects/{}/todo-bindings",
            project.project_id
        ))?,
        Command::BindingCreate(binding) => {
            let (path, body) = binding_request(binding, None);
            client.post(&path, &body)?
        }
        Command::BindingUpdate {
            binding,
            expected_revision,
        } => {
            let (path, body) = binding_request(binding, Some(expected_revision));
            client.post(&path, &body)?
        }
        Command::BindingDelete {
            project,
            binding_id,
            expected_revision,
            operation_id,
        } => client.delete_json(
            &format!(
                "/api/projects/{}/todo-bindings/{binding_id}",
                project.project_id
            ),
            &json!({"expected_revision": expected_revision, "operation_id": operation_id}),
        )?,
        Command::Lists(project) => {
            client.get(&format!("/api/projects/{}/todo-lists", project.project_id))?
        }
        Command::History {
            list,
            limit,
            cursor,
        } => {
            let path = match cursor {
                Some(cursor) => {
                    format!("{}/history?limit={limit}&cursor={cursor}", list_path(&list))
                }
                None => format!("{}/history?limit={limit}", list_path(&list)),
            };
            client.get(&path)?
        }
        Command::Transitions(list) => client.get(&format!("{}/transitions", list_path(&list)))?,
        Command::Transition {
            list,
            operation_id,
            expected_revision,
            expected_source_instance_id,
            expected_branch_id,
            expected_generation_id_json,
            operation,
        } => {
            let operation = match (operation.operation_json, operation.operation_file) {
                (Some(raw), None) => serde_json::from_str::<Value>(&raw)
                    .context("Invalid --operation-json; expected a native operation object")?,
                (None, Some(path)) => read_json(&path)?,
                _ => anyhow::bail!("Choose exactly one of --operation-json or --operation-file"),
            };
            anyhow::ensure!(
                operation.is_object(),
                "Native operation must be a JSON object"
            );
            client.post(
                &format!("{}/transitions", list_path(&list)),
                &json!({
                    "operation_id": operation_id,
                    "expected_revision": expected_revision,
                    "expected_source_instance_id": expected_source_instance_id,
                    "expected_branch_id": expected_branch_id,
                    "expected_generation_id": expected_generation_id_json,
                    "operation": operation,
                }),
            )?
        }
    })
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let arguments = Arguments::parse();
    let client = ApiClient::global_from_env()?;
    match execute(&client, arguments.command) {
        Ok(response) => print_json(&response),
        Err(error) => {
            if let Some(response) = error
                .downcast_ref::<ApiError>()
                .and_then(ApiError::response)
            {
                print_json(response)?;
            }
            Err(error)
        }
    }
}
