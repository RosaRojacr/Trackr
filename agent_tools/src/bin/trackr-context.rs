#[path = "trackr-context/inputs.rs"]
mod inputs;
#[path = "trackr-context/preset.rs"]
mod preset;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::{context_client::{PrivateGrant, mint}, inspection::ContextOwner};
use serde_json::{Value, json};
use trackr_agent_tools::{ApiClient, configured_api_url, parse_id, print_json, read_json};
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "trackr-context",
    about = "Inspect authorized task context or manage shared file-backed context spaces"
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List, read or change real model inputs for yourself or one exact agent.
    Inputs(inputs::Args),
    /// Save or load private presets for one explicitly pinned agent. No HTTP, fallback, or retry.
    #[command(subcommand)]
    Preset(preset::Command),
    /// Inspect or edit current OMP context through the selected owner's Unix socket.
    /// TRACKR_CONTEXT_TRUSTED_LOCAL_SOCKET explicitly trusts all processes of the backend's
    /// non-root login for owner operations only. Unset: use the separate operator socket.
    /// Read the selected owner first. live.snapshot.entries shows loaded context. live.entries lists editable targets.
    /// Use the {entry_index,target_id} pairs in live.leaf_bindings from this read only. Don't match by name or text.
    /// Without this support, the native view is read-only. A standalone OMP destination may have no loaded leaf.
    /// Optional live.snapshot.local_sources distinguishes current_file (separately authorized file text)
    /// from bundled_template (literal OMP package text). Neither is a loaded span, history, or write target.
    /// If the field is missing, no reference was shared. You can't supply a path or use a public task read.
    /// `authored` is separate SQLite-owned text, not a live/file/draft selector.
    /// The loaded definitions are snapshots. Use `inputs` for editable future request rows;
    /// editing an authored reference doesn't update the registry.
    /// For saved edits based on a live selection, copy live_scope to expected_scope to pin the session and epoch.
    /// Authored category and entry changes can save while OMP is busy. Live text still requires an idle sample.
    /// To edit authored context, send op "author", expected_revision from this owner's read and a "change" object with "action":
    /// create_category, create_entry, rename, move, edit_entry, delete, delete_subtree or import. parent_id:null selects root.
    /// Rename a built-in category's display label with op "rename_builtin_category", its stable "category"
    /// ID and "name", plus expected_revision (and expected_scope for a live selection). Read .category_names
    /// for saved overrides. These labels do not alter provider inputs or travel in preset archives.
    /// "reference" stays private to the operator; "next_request" contributes its exact body as a policy note.
    /// Read .authored to export; import appends with fresh IDs. Ordinary delete refuses nonempty categories.
    /// delete_subtree takes a category id and removes that category and all its descendants in one revision.
    /// `revision` guards stored owner edits; `policy_revision` tracks effective notes/exclusions. OMP edits use the live stamp.
    /// For a conditional read, send op "read_since" with the returned session_id, stamp and live_scope.epoch.
    /// live_unchanged is meaningful only for that exact session, authority epoch and stamp.
    /// live.edit_guards identifies each eligible destination. Within the same session and epoch,
    /// compare its fence and category_stamp to distinguish unrelated changes from a conflict.
    /// For `save_live`, send that session_id and stamp: text to add, id + text to replace, or id to remove.
    /// Omit expected_revision. Never resend an unconfirmed save without reading current context.
    /// `live.request_inputs` may include private inputs for this owner. Seeing a protected row doesn't let you edit it.
    /// On read/read_since, `request_observation` can instead show the active turn's last locally serialized request inputs.
    /// This read-only receipt for `live_scope` is neither an idle live snapshot nor proof the provider received the request.
    /// It has no stamp; never use its rows or revision to edit. Only live.request_inputs can be writable.
    /// For `edit_request_input`, copy live_scope to expected_scope and supply session_id and stamp from this read (no expected_revision).
    /// `request_edit` takes revision, row id, action (replace/exclude/restore). Replace requires either text or exact media {mime,data}
    /// (canonical base64, PNG/JPEG/GIF/WebP, at most 1 MiB decoded). The operation changes future input, not source history.
    /// Read the owner again and check the new revision. Don't repeat an unconfirmed edit.
    /// `list_presets` lists ContextPresets/*.zip; `save_preset` and `load_preset` take
    /// name (without .zip), session_id, stamp and expected_revision from one current read.
    /// Loading replaces both context and conversation history without asking for confirmation.
    /// It doesn't start a model turn or replay tools. These operations aren't available over public HTTP or MCP.
    /// Category archives have separate list_category_presets / save_category_preset / load_category_preset
    /// operations; `trackr-context preset --help` provides typed commands for both scopes.
    /// Future-request policy (notes/exclusions) is separate. Source is a JSON file or "-" for stdin.
    Owner { json_source: String },
    /// Authorize one target through the private OS operator socket. Never prints the credential.
    Grant {
        #[arg(long)] socket: PathBuf,
        /// Expected backend OS user ID, independent of the operator account.
        #[arg(long)] backend_uid: u32,
        #[arg(long)] project_id: Uuid,
        #[arg(long)] task_id: Uuid,
        /// Exact managed or native ContextOwner JSON object; not a grant.
        #[arg(long)] owner: String,
        /// Also permit separately approved public entries (metrics only by default).
        #[arg(long)] disclosed_entries: bool,
        /// Also permit durable working copies for this selection; requires --disclosed-entries.
        #[arg(long, requires = "disclosed_entries")] draft: bool,
        /// Absolute path for a new file in a private directory (mode 0700).
        #[arg(long)] grant_file: PathBuf,
    },
    /// Read only the target authorized by this private file. The selected project isn't used as a default.
    Inspect {
        #[arg(long)] grant_file: PathBuf,
    },
    /// Reopen a saved draft without loading or copying original text.
    DraftOpen {
        #[arg(long)] grant_file: PathBuf,
    },
    /// Start or edit a draft from DraftChange JSON; add_subcategory requires an existing parent_id.
    DraftSave {
        #[arg(long)] grant_file: PathBuf,
        /// JSON file, or - to read from stdin; do not include credentials.
        json_source: String,
    },
    /// List every shared context space in stable creation order.
    List,
    /// Read one shared context space.
    Get {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Create a context space from an unmodified JSON object.
    Create {
        /// JSON file, or - to read from stdin.
        json_source: String,
    },
    /// Save or explicitly reload a context space from an unmodified JSON object.
    Update {
        #[arg(value_parser = parse_id)]
        id: String,
        /// JSON file, or - to read from stdin.
        json_source: String,
    },
    /// Delete an unassigned context space without deleting its file.
    Delete {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// List context spaces assigned to one task in the selected project.
    Assignments {
        #[arg(value_parser = parse_id)]
        task_id: String,
    },
    /// Assign one shared context space to one task in the selected project.
    /// Missing/foreign task: 404. Running task or native observation: 409. Idle Ask User: 422.
    Assign {
        #[arg(value_parser = parse_id)]
        task_id: String,
        #[arg(value_parser = parse_id)]
        context_space_id: String,
    },
    /// Remove one exact context assignment from one task in the selected project.
    /// Missing/foreign task, context or assignment: 404. Running task or native observation: 409.
    CancelAssignment {
        #[arg(value_parser = parse_id)]
        task_id: String,
        #[arg(value_parser = parse_id)]
        context_space_id: String,
    },
}

fn read_owner(source: &str) -> Result<herdr_trackr::inspection::owner::OwnerRequest> {
    use std::io::Read;
    const LIMIT: usize = 2 * 1024 * 1024;
    let mut bytes = Vec::new();
    let read = |input: &mut dyn Read, bytes: &mut Vec<u8>| input.take((LIMIT + 1) as u64).read_to_end(bytes);
    if source == "-" { read(&mut std::io::stdin().lock(), &mut bytes)?; }
    else { read(&mut std::fs::File::open(source)?, &mut bytes)?; }
    anyhow::ensure!(bytes.len() <= LIMIT, "Private owner request JSON exceeds 2 MiB");
    // A JSON Value would silently collapse duplicate keys, including owner and revision.
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Invalid agent context request JSON"))
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let response = execute(Arguments::parse().command)?;
    print_json(&response)
}

fn execute(command: Command) -> Result<Value> {
    // The credential transport builds its own origin-pinned, no-redirect client.
    let client = ApiClient::from_env;
    match command {
        Command::Inputs(args) => inputs::execute(args),
        Command::Preset(command) => preset::execute(command),
        Command::Owner { json_source } => {
            let request = read_owner(&json_source)?;
            let document = herdr_trackr::context_client::configured_owner_request(&configured_api_url()?, &request)?;
            Ok(serde_json::to_value(document)?)
        }
        Command::Grant { socket, backend_uid, project_id, task_id, owner, disclosed_entries, draft, grant_file } => {
            let owner: ContextOwner = serde_json::from_str(&owner)
                .map_err(|_| anyhow::anyhow!("Invalid context owner JSON"))?;
            mint(&socket, backend_uid, &configured_api_url()?, project_id, task_id,
                 &owner, disclosed_entries, draft, &grant_file)?;
            Ok(json!({"granted":true,"project_id":project_id,"task_id":task_id}))
        }
        Command::Inspect { grant_file } => {
            let grant = PrivateGrant::load(&grant_file)?;
            let report = grant.read_blocking(&configured_api_url()?, grant.project_id, grant.task_id, &grant.owner)?;
            Ok(serde_json::to_value(report)?)
        }
        Command::DraftOpen { grant_file } => {
            let grant = PrivateGrant::load(&grant_file)?;
            let slot = grant.open_draft_blocking(&configured_api_url()?, grant.project_id, grant.task_id, &grant.owner)?;
            Ok(serde_json::to_value(slot)?)
        }
        Command::DraftSave { grant_file, json_source } => {
            let grant = PrivateGrant::load(&grant_file)?;
            let change = serde_json::from_value(read_json(&json_source)?)
                .map_err(|_| anyhow::anyhow!("Invalid context draft change JSON"))?;
            let draft = grant.save_draft_blocking(&configured_api_url()?, grant.project_id, grant.task_id, &grant.owner, &change)?;
            Ok(serde_json::to_value(draft)?)
        }
        Command::List => client()?.get("/api/context-spaces").map_err(Into::into),
        Command::Get { id } => client()?
            .get(&format!("/api/context-spaces/{id}"))
            .map_err(Into::into),
        Command::Create { json_source } => client()?
            .post("/api/context-spaces", &read_json(&json_source)?)
            .map_err(Into::into),
        Command::Update { id, json_source } => client()?
            .put(
                &format!("/api/context-spaces/{id}"),
                &read_json(&json_source)?,
            )
            .map_err(Into::into),
        Command::Delete { id } => client()?
            .delete(&format!("/api/context-spaces/{id}"))
            .map_err(Into::into),
        Command::Assignments { task_id } => client()?
            .get(&format!("/api/tasks/{task_id}/context-spaces"))
            .map_err(Into::into),
        Command::Assign {
            task_id,
            context_space_id,
        } => client()?
            .post(
                &format!("/api/tasks/{task_id}/context-spaces"),
                &json!({"context_space_id": context_space_id}),
            )
            .map_err(Into::into),
        Command::CancelAssignment {
            task_id,
            context_space_id,
        } => client()?
            .delete(&format!(
                "/api/tasks/{task_id}/context-spaces/{context_space_id}"
            ))
            .map_err(Into::into),
    }
}
