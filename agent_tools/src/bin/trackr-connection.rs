use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use herdr_trackr::routing::MAX_CONNECTIONS_PER_SIDE;
use serde_json::{Value, json};
use trackr_agent_tools::{ApiClient, parse_id, print_json, read_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-connection",
    about = "Author per-destination routing and inspect immutable decision receipts",
    long_about = "Author per-destination routing and inspect immutable decision receipts.\n\nConnections may select any managed task in the same project, including a different agent. Singular cross-agent traversal resets/selects only the exact target, never skips or resets unrelated agent lanes; singular same-agent traversal retains queue routing. Unconditional and composite fanout always select exact targets, never intervals. A target with trigger_mode=connection_only has no FIFO admission or manual Doing: only a durable resolved selected Connection grants one attempt. Prerequisites, owner Pause, project Pause, quota and maintenance still gate dispatch; a blocked target retains its grant until eligible. Failure requires a new traversal. Saving/editing a Connection alone grants nothing. Judges and generation use separate operation-local agents and preserve retained task agents.",
    after_help = "Kinds: human, linked_code, pre_coded, llm_judge, unconditional, composite. Zero enabled conditions use unconditional, model:null, code:null and human_message_mode:written; parent completion selects every exact destination with choice:all. One condition uses its existing singular kind. Multiple conditions use composite with composition:{operator:and|or,conditions:[...]}; 2-4 distinct Human/Linked/Precode/Judge entries, root description:\"\", model:null, code:null, written mode and no shared option criteria. Each child supplies kind, description, model, human_message_mode, code and criteria. Judge/Precode criteria map every stable option UUID to its text; Human/Linked use {}. AND intersects child selections; OR unions them. Human must actually answer before automation. Timeout applies per condition. Composite receipts use normal or canonical selection:N (decimal bitmask 1-31 in option order), with context.selected_options and context.condition_receipts. Fanout resets/selects only exact selected destinations, never intervals; each waits for its own prerequisites and admission gates. Save alone grants nothing.\n\nHuman description is a message or report instruction; pre_coded/llm_judge require per-destination criteria and allow empty description. Supply nonblank authored options[].label values, NUL-free and at most 1000 UTF-8 bytes. Optional normal_label names the literal normal choice; omitted/null persists as null and displays Continue normally. Non-null normal labels are trimmed and checked against the same limits. Omitted max_traversals defaults to 300; omitted timeout_seconds defaults to 1000 (maximum 1000). Preserve saved bounds.\n\nUse defaults for the managed code root; append a fresh draft UUID for new code.directory. Precode generation uses program entrypoint, values 1..N and 0 normal. For composites generate the Precode single-condition projection: shared source/options/labels/bounds, that condition's fields and its criteria in options[].condition, without composition. Poll to success, then Save its generation_id with approve_code=true. Linked code uses a plain file.path, may submit sha256=\"\", and maps distinct scalar values to destinations; an explicit normal mapping is not required. Linked-only Save uses generation_id=null and approve_code=true. Composite Save approves every enabled code condition and binds their source bundle. Saving never executes code.\n\nNo-match and runtime failures select none for that condition; singular no-match uses normal continuation. Authoring/generation failures, cancellation and ownership errors never authorize dispatch. Executable code has local process authority, not a sandbox."
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Read the absolute managed code directory and defaults: 300 traversals, 1000 seconds.
    /// Read-only; does not create files. Append a fresh draft UUID for a new code directory.
    Defaults,
    /// List current shared connection groups.
    /// Graph draws continuous arrows within and between neighboring agent lanes.
    /// Connections across intervening lanes use paired portals for the same saved group.
    List,
    /// Read a connection group and its revision.
    Get {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Save a new group using {expected_revision:null,configuration,generation_id,approve_code,replay_native_tasks?}.
    /// Configuration inherits project workspace/cwd; omit workspace fields, including nulls.
    /// JSON_SOURCE is a filename or - for stdin. Creating never executes a task.
    /// Choose 1–5 distinct destinations. Each task/node allows five incoming and five outgoing authored arrows.
    /// Workflow edges count; hidden gate plumbing and ordinary FIFO links do not. The server checks active capacity.
    /// Native prompt endpoints require replay_native_tasks:true (default false).
    /// Unconditional selects every destination; composite uses explicit and/or with 2–4 distinct condition kinds.
    /// Composite Judge/Pre-coded require criteria for every option UUID; Human/Linked Code require {}.
    /// This creates one managed Standard To-do per distinct native endpoint from its exact
    /// saved prompt/model, including offline/archived prompts. Originals remain immutable.
    /// Tasks/connections commit together; failures compensate provisioned agents.
    /// Read resulting endpoint IDs in the response and refresh tasks; do not retry uncertain Saves.
    Create { json_source: String },
    /// Revise the entire source decision using its expected_revision and explicit code approval.
    /// Revisions replace their old arrow counts; duplicate destinations or over-cap graphs reject without mutation.
    /// Native destinations require replay_native_tasks:true and become new managed prompt copies.
    /// Preserve the saved source. Read returned references and refresh tasks; originals never execute.
    Update {
        #[arg(value_parser = parse_id)]
        id: String,
        json_source: String,
    },
    /// Remove future routing without deleting retained decision evidence.
    Delete {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Browse local code files without executing them; use --recursive --query for bounded name search.
    Files {
        directory: Option<String>,
        #[arg(long, default_value = "")]
        query: String,
        #[arg(long)]
        recursive: bool,
    },
    /// Inspect source, digest, runtime and declared/inferred returns without executing or compiling.
    Inspect {
        path: String,
        #[arg(long, value_parser = ["choose", "program"])]
        entrypoint: Option<String>,
        /// Explicit finite JSON scalar array when return values cannot be established from source.
        #[arg(long, value_parser = parse_returns)]
        returns: Option<Value>,
    },
    /// Start asynchronous code generation with {configuration:...} of kind pre_coded only; does not activate code.
    /// The project binding supplies workspace/cwd; configuration cannot override them.
    /// Requires 1–5 distinct destinations and available five-in/five-out capacity before starting a job.
    /// For an existing source, capacity is checked as a replacement of its enabled group.
    /// Each destination needs a nonblank condition; the server prepares automatic scalar mappings.
    /// Native prompt references are read-only during generation; no replay copies are created.
    /// Save additionally requires replay_native_tasks:true when native endpoints participate.
    Generate { json_source: String },
    /// Discover persisted generation jobs, including a job whose creation response was lost.
    Generations,
    /// Poll generation status and read actual source/digest; Save only a successful generation ID.
    Generation {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// Cancel an owned generation job without activating its code.
    CancelGeneration {
        #[arg(value_parser = parse_id)]
        id: String,
    },
    /// List decision waits, outcomes and retained context.
    Decisions,
    /// Resolve one exact waiting human decision with {choice:"normal"|"OPTION_UUID"}.
    /// Uses the same first-winner question broker as trackr-question; identical replay succeeds.
    /// ID is the immutable decision UUID, not the canonical question UUID or a task ID.
    Resolve {
        #[arg(value_parser = parse_id)]
        id: String,
        json_source: String,
    },
    /// Apply {action:"retry"|"cancel",evidence:string|null}; uncertainty requires reconciliation.
    Control {
        #[arg(value_parser = parse_id)]
        id: String,
        json_source: String,
    },
}

fn parse_returns(input: &str) -> std::result::Result<Value, String> {
    let value: Value = serde_json::from_str(input).map_err(|error| error.to_string())?;
    let values = value.as_array().ok_or("returns must be a JSON array")?;
    if values.is_empty()
        || values.len() > 65
        || values
            .iter()
            .any(|value| !matches!(value, Value::Bool(_) | Value::Number(_) | Value::String(_)))
    {
        return Err("returns must contain 1–65 JSON boolean, number or string values".into());
    }
    Ok(value)
}

fn read_connection_json(source: &str) -> Result<Value> {
    let body = read_json(source)?;
    let options = body["configuration"]["options"]
        .as_array()
        .context("configuration.options must be an array of 1–5 distinct destinations")?;
    ensure!(
        (1..=MAX_CONNECTIONS_PER_SIDE).contains(&options.len()),
        "configuration.options must contain 1–5 distinct destinations; every task/node allows five incoming and five outgoing authored arrows"
    );
    Ok(body)
}

fn execute(command: Command) -> Result<Value> {
    let client = ApiClient::from_env()?;
    Ok(match command {
        Command::Defaults => client.get("/api/connection-defaults")?,
        Command::List => client.get("/api/connections")?,
        Command::Get { id } => client.get(&format!("/api/connections/{id}"))?,
        Command::Create { json_source } => {
            client.post("/api/connections", &read_connection_json(&json_source)?)?
        }
        Command::Update { id, json_source } => client.put(
            &format!("/api/connections/{id}"),
            &read_connection_json(&json_source)?,
        )?,
        Command::Delete { id } => client.delete(&format!("/api/connections/{id}"))?,
        Command::Files {
            directory,
            query,
            recursive,
        } => client.post(
            "/api/connection-files/browse",
            &json!({"directory":directory,"query":query,"recursive":recursive}),
        )?,
        Command::Inspect {
            path,
            entrypoint,
            returns,
        } => client.post(
            "/api/connection-files/inspect",
            &json!({"path":path,"entrypoint":entrypoint,"returns":returns}),
        )?,
        Command::Generate { json_source } => client.post(
            "/api/connection-generations",
            &read_connection_json(&json_source)?,
        )?,
        Command::Generations => client.get("/api/connection-generations")?,
        Command::Generation { id } => client.get(&format!("/api/connection-generations/{id}"))?,
        Command::CancelGeneration { id } => client.post(
            &format!("/api/connection-generations/{id}/cancel"),
            &json!({}),
        )?,
        Command::Decisions => client.get("/api/connection-decisions")?,
        Command::Resolve { id, json_source } => client.post(
            &format!("/api/connection-decisions/{id}/resolve"),
            &read_json(&json_source)?,
        )?,
        Command::Control { id, json_source } => client.post(
            &format!("/api/connection-decisions/{id}/control"),
            &read_json(&json_source)?,
        )?,
    })
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    print_json(&execute(Arguments::parse().command)?)
}
