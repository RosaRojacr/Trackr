use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use herdr_trackr::routing::MAX_CONNECTIONS_PER_SIDE;
use serde_json::{Value, json};
use trackr_agent_tools::{ApiClient, parse_id, print_json, read_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-connection",
    about = "Set routing rules for each destination and inspect saved decision receipts",
    long_about = "Set routing rules for each destination and inspect immutable decision receipts.\n\nA Connection can target any managed task in the same project, even on another agent. A single condition that routes across agents resets and selects only the target. It won't skip or reset unrelated lanes. A single condition within one agent follows queue routing. Unconditional and composite routes select only their destinations, never the tasks in between.\n\nWith trigger_mode=connection_only, a task can't start through FIFO or manual Doing. Each saved decision that selects it allows one attempt. The task keeps that permission while it waits for prerequisites, agent or project Play, quota or maintenance. After a failure, a Connection must select it again. Creating or editing a Connection doesn't let it run. Judges and code generation use separate temporary agents and leave task agents in place.",
    after_help = "Kinds: human, linked_code, pre_coded, llm_judge, unconditional, composite.\n\nNo conditions: use unconditional, model:null, code:null and human_message_mode:written. When the parent finishes, choice:all selects every destination.\n\nOne condition: use its own kind. For 2–4 conditions, use composite with composition:{operator:and|or,conditions:[...]}. Choose distinct Human, Linked, Precode or Judge entries. Set the root description:\"\", model:null, code:null and written mode. Don't share option criteria. Each child supplies kind, description, model, human_message_mode, code and criteria. Judge and Precode map every stable option UUID to its criteria text. Human and Linked use {}.\n\nAND selects destinations chosen by every condition. OR selects those chosen by any condition. A Human condition needs an answer before automation can run. Each condition has its own timeout. Composite receipts use normal or selection:N (decimal bitmask 1–31 in option order), with context.selected_options and context.condition_receipts. Only selected destinations reset, not tasks in between. Each waits for its own prerequisites and permission to run. Saving alone doesn't start work.\n\nFor Human, description is a message or instructions for a report. pre_coded and llm_judge need criteria for each destination but allow an empty description. Provide nonblank options[].label values with no NUL characters, up to 1000 UTF-8 bytes each. normal_label names the literal normal choice. Omit it or use null to store null and display Continue normally. Other normal labels are trimmed and checked against the same limits. max_traversals defaults to 300. timeout_seconds defaults to 1000 (maximum 1000). Keep saved limits when editing.\n\nRun defaults to find the managed code root. For a new code.directory, append a fresh draft UUID. Precode generation uses the program entrypoint, values 1..N for destinations and 0 for normal. For a composite, generate just the Precode condition: use the shared source, options, labels and limits, include that condition's fields, put its criteria in options[].condition and omit composition. Poll until generation succeeds, then save its generation_id with approve_code=true.\n\nLinked code uses a plain file.path and accepts sha256=\"\". Map distinct scalar values to destinations. A normal mapping is optional. To save linked code alone, use generation_id=null and approve_code=true. Saving a composite approves every enabled code condition and binds their source bundle. Saving never runs code.\n\nIf nothing matches or a runtime error occurs, that condition selects nothing. With a single condition, no match continues normally. Configuration or generation errors, cancellation and ownership errors never authorize execution. Code runs with local process permissions, not in a sandbox."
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
    /// The project supplies the workspace and working directory. Omit workspace fields entirely, even if null.
    /// JSON_SOURCE is a filename or - for stdin. Creating never executes a task.
    /// Choose 1–5 distinct destinations. Each task allows five incoming and five outgoing authored arrows.
    /// Ordinary FIFO links do not count. The server checks active capacity.
    /// Native prompt endpoints require replay_native_tasks:true (default false).
    /// Unconditional selects every destination; composite uses explicit and/or with 2–4 distinct condition kinds.
    /// Composite Judge/Pre-coded require criteria for every option UUID; Human/Linked Code require {}.
    /// Trackr creates one managed Standard To-do for each distinct native endpoint, using its saved
    /// prompt and model even for offline or archived prompts. The originals stay read-only.
    /// Tasks and connections save together. If saving fails, Trackr cleans up newly created agents.
    /// Check the returned endpoint IDs and refresh tasks. Don't retry a save if its outcome is unclear.
    Create { json_source: String },
    /// Revise the entire source decision using its expected_revision and explicit code approval.
    /// The new arrows replace the old ones in the count. Duplicate destinations or too many arrows leave the graph unchanged.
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
    /// List saved generation jobs, including any created without a reply reaching you.
    Generations,
    /// Check generation status, source and digest. Save only the ID of a successful job.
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
    /// Apply {action:"retry"|"cancel",evidence:string|null}. If the outcome is unclear, reconcile it before proceeding.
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
        "configuration.options must contain 1–5 distinct destinations; every task allows five incoming and five outgoing authored arrows"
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
