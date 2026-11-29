use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use trackr_agent_tools::{ApiClient, ApiError, parse_id, print_json, read_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-todo",
    about = "Inspect native OMP todos, explicitly bind sources, and submit guarded native operations",
    after_help = "Uses TASK_TRACKER_API_URL (default http://127.0.0.1:8000). Every project command requires --project-id; TASK_TRACKER_PROJECT_ID and backend selection are ignored. Sources are global and read-only here: no publication tokens or enrollment authority are accepted or synthesized. Full backend JSON is printed, including HTTP rejection JSON; transport/HTTP failures exit unsuccessfully. An HTTP success or pending transition is NOT native acknowledgement. Inspect outcome and transitions until a committed native receipt arrives. No automatic retries, guard refreshes, operation UUID generation, or optimistic completion. Keep the exact operation JSON, UUID and guards; after rejection/staleness refresh sources, bindings and lists explicitly before deciding on a new request. On uncertainty inspect transitions/history before replaying the identical UUID/body. Closed means completed + abandoned, not successful execution."
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List public native source snapshots and live/stale/offline freshness globally.
    Sources,
    /// List explicit source bindings for one project, including capability and revision.
    Bindings(ProjectArguments),
    /// Create only: sends expected_revision:null; explicitly accept an observed source.
    BindingCreate(BindingArguments),
    /// Update only: require the exact observed todo binding revision (not workspace revision).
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
    /// List full current and historical projections; preserves phases, items and blockers.
    /// Persisted creation order is oldest first. Ordinary task graphs use the last exact task_id
    /// match with workflow:null, even if absent or historical; never match by title/shared agent.
    /// Native evidence overrides authored preview without rewriting task_kind or adding tasks.
    /// Grouped children show containment/order, not parallel work. Preserve present, current,
    /// synchronization and identity_ambiguous; closed includes abandoned, not execution success.
    /// Kanban and Graph use compact title chevrons for nonempty checklists: right when collapsed,
    /// down when expanded. Ordinary tasks reserve no slot. F10 remains a keyboard-only TUI shortcut.
    /// Graph mouse disclosure preserves the viewport anchor, including Loop-owned lists,
    /// so repeated collapse/expand clicks stay on the same control at fractional zoom.
    /// Standard parents with checklist items use teal #2dd4bf in both views and their inspector.
    /// Native initialization updates that accent without changing task_kind. Collapse/completion
    /// retain teal; an absent or empty latest projection restores the ordinary palette.
    /// Graph paths join actual first/last item boundaries, clear phase borders, and omit a final
    /// outgoing checklist shaft when no next task exists.
    /// Ordinary Graph stacks parents and every checklist item vertically; scroll to later steps.
    /// Zoom and viewport height never wrap items into horizontal columns.
    /// Active, unfinished lists open automatically; inactive or finished lists start collapsed.
    /// Overrides survive polls/view switches until activity, completion or generation changes.
    /// Full tree-indented steps remain readable by scrolling; disclosure never edits native state.
    Lists(ProjectArguments),
    /// Read one bounded immutable history page; no automatic pagination or item resurrection.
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
    /// Read durable pending/applied/replayed/rejected/uncertain transition evidence.
    Transitions(ListArguments),
    /// Submit one native operation, not a local status edit; requires an explicit edit binding.
    #[command(
        after_help = "Pass exactly one of --operation-json JSON or --operation-file FILE (- reads stdin). Native operations are init, start, done, rm, drop, block, unblock, append. The operation object is passed through without trimming text, remapping statuses, or dropping fields; Rust/native validation is authoritative. All guards and a caller-retained operation UUID are required. --expected-generation-id-json takes the observed generation as a JSON string (including quotes) or explicit null; omission is forbidden. Only a current, live, committed, unambiguous list in a ready matching workspace is writable. One unresolved transition per source. Backend outcome may be pending, rejected or uncertain; no success message substitutes for a native receipt."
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
