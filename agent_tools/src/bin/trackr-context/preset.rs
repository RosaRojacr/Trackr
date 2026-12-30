use std::{fs::File, io::{self, Read}};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use herdr_trackr::{context_client::configured_owner_request, inspection::{owner::{CategoryDestination, LiveScope, Operation, OwnerKey, OwnerRequest}, valid_preset_name}};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use trackr_agent_tools::configured_api_url;
use uuid::Uuid;

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    /// Print a small JSON selection for this idle owner (no conversation or entry bodies).
    Select {
        #[arg(long)] project_id: Uuid,
        /// Exact managed or native OwnerKey JSON, including occupancy for a native agent.
        #[arg(long)] owner: String,
    },
    /// Save one authored subtree. PIN is `select` output in a file, or - for stdin.
    SaveCategory { pin: String, category_id: Uuid, #[arg(value_parser = name)] name: String },
    /// Append to the authored root (use root) or to the category specified by UUID.
    LoadCategory { pin: String, destination: String, #[arg(value_parser = name)] name: String },
    /// Save the selected session, including its history, as a full context preset.
    SaveSession { pin: String, #[arg(value_parser = name)] name: String },
    /// Replace this session's context and conversation with a full preset without asking for confirmation.
    LoadSession { pin: String, #[arg(value_parser = name)] name: String },
}

fn name(value: &str) -> Result<String, String> {
    valid_preset_name(value).then(|| value.to_owned()).ok_or_else(|| "Enter the preset name without a directory or .zip extension".into())
}

// A selection identifies an optimistic concurrency boundary. It is NOT a credential;
// each call still authenticates its Unix peer and the broker reauthorizes the owner.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    api_url: String,
    project_id: Uuid,
    owner: OwnerKey,
    expected_revision: u64,
    expected_scope: LiveScope,
    stamp: String,
}

impl Selection {
    fn read(path: &str, origin: &str) -> Result<Self> {
        const LIMIT: u64 = 16 * 1024;
        let mut bytes = Vec::new();
        let mut read = |input: &mut dyn Read| input.take(LIMIT + 1).read_to_end(&mut bytes);
        if path == "-" {
            read(&mut io::stdin().lock())?;
        } else {
            read(&mut File::open(path).context("Open preset selection")?)?;
        }
        ensure!(bytes.len() as u64 <= LIMIT, "Preset selection exceeds 16 KiB");
        let selection: Self = serde_json::from_slice(&bytes).context("Invalid preset selection; use preset select")?;
        ensure!(selection.api_url == origin, "Preset selection belongs to a different backend origin");
        ensure!(!selection.expected_scope.epoch.is_nil() && !selection.expected_scope.session_id.is_empty() && !selection.stamp.is_empty() && !selection.stamp.starts_with("read:"), "Preset selection has no writable live sample");
        Ok(selection)
    }
}

pub(super) fn execute(command: Command) -> Result<Value> {
    let origin = configured_api_url()?;
    let pin = match &command {
        Command::Select { project_id, owner } => {
            let owner = serde_json::from_str(owner).context("Invalid owner selector JSON")?;
            let request = OwnerRequest { project_id: *project_id, owner, expected_revision: None, expected_scope: None, action: Operation::Read };
            let doc = configured_owner_request(&origin, &request)?;
            let live = doc.live.context("The selected owner needs a connected, idle session")?;
            let scope = doc.live_scope.context("Couldn't verify the owner's live session and epoch")?;
            ensure!(doc.connected == Some(true) && scope.session_id == live.session_id && !scope.epoch.is_nil() && !live.stamp.is_empty() && !live.stamp.starts_with("read:"), "The selected owner has no idle session available for editing");
            return Ok(serde_json::to_value(Selection { api_url: origin, project_id: request.project_id, owner: request.owner, expected_revision: doc.revision, expected_scope: scope, stamp: live.stamp })?);
        }
        Command::SaveCategory { pin, .. } | Command::LoadCategory { pin, .. } | Command::SaveSession { pin, .. } | Command::LoadSession { pin, .. } => Selection::read(pin, &origin)?,
    };
    let session_id = pin.expected_scope.session_id.clone();
    let stamp = pin.stamp;
    let (action, expected_scope) = match command {
        Command::Select { .. } => unreachable!(),
        Command::SaveCategory { category_id, name, .. } => (Operation::SaveCategoryPreset { category_id, name, session_id, stamp }, Some(pin.expected_scope)),
        Command::LoadCategory { destination, name, .. } => {
            let destination = if destination == "root" { CategoryDestination::Root } else { CategoryDestination::Category { id: Uuid::parse_str(&destination).context("Destination must be root or an exact category UUID")? } };
            (Operation::LoadCategoryPreset { destination, name, session_id, stamp }, Some(pin.expected_scope))
        }
        Command::SaveSession { name, .. } => (Operation::SavePreset { name, session_id, stamp }, None),
        Command::LoadSession { name, .. } => (Operation::LoadPreset { name, session_id, stamp }, None),
    };
    let request = OwnerRequest { project_id: pin.project_id, owner: pin.owner, expected_revision: Some(pin.expected_revision), expected_scope, action };
    let receipt = configured_owner_request(&origin, &request)?;
    Ok(json!({"preset": receipt.preset.context("Missing preset receipt")?}))
}
