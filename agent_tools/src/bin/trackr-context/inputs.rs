#[path = "inputs/rows.rs"]
mod rows;
#[path = "inputs/target.rs"]
mod target;
#[path = "inputs/save.rs"]
mod save;

use std::{fs::File, io::{self, Read}};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::Subcommand;
use herdr_trackr::{
    inspection::owner::{MAX_REQUEST_MEDIA, MAX_REQUEST_TEXT, Media},
    task_images::read_local_image,
};
use serde_json::{Value, json};

#[derive(Debug, clap::Args)]
#[command(after_help = "Examples (choose one row's ID and GUARD from list):
  trackr-context inputs --self list
  trackr-context inputs --self show ID --guard GUARD
  printf %s 'new text' | trackr-context inputs --self replace ID --guard GUARD --file -
  trackr-context inputs --self replace ID --guard GUARD --image /private/new.png
  trackr-context inputs --self exclude ID --guard GUARD
  trackr-context inputs --self restore ID --guard GUARD
  trackr-context inputs --project-id PROJECT --managed AGENT add note:add --guard GUARD --file NOTE
  trackr-context inputs --project-id PROJECT --native PANE --occupancy-id UUID list

Use the backend's numeric loopback TASK_TRACKER_API_URL and configured private owner socket.
TRACKR_CONTEXT_TRUSTED_LOCAL_SOCKET explicitly trusts all processes of the non-root backend
login; otherwise the separate operator socket and backend UID are required. HTTP supplies
only public roster IDs for --self. Never pass credentials or private bodies in argv.

Request edits affect future input, not past requests, source files or executed tools.
Live edits change the idle OMP journal. Notes and authored next_request entries contribute
owner policy. Guards bind the same owner, session, epoch and target state across unrelated
request changes. After a change, list again. Never replay an unconfirmed write.")]
pub(super) struct Args {
    #[command(flatten)]
    target: target::Target,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List editable IDs, guards and permitted actions. No bodies or protected rows.
    List,
    /// Read one guarded input, including exact text or base64 media. Keep output private.
    Show(Pin),
    /// Replace one request input, live destination, policy note or authored next_request body.
    Replace {
        #[command(flatten)]
        pin: Pin,
        /// UTF-8 text (including literal JSON for JSON rows); - reads stdin. No trimming.
        #[arg(long, required_unless_present = "image", conflicts_with = "image")]
        file: Option<String>,
        /// Absolute local PNG, JPEG, GIF or WebP path, up to 1 MiB. Image rows only.
        #[arg(long)]
        image: Option<String>,
    },
    /// Exclude a request input or attested origin from future input.
    Exclude(Pin),
    /// Restore the original input, or discard an expired override without reviving its source.
    Restore(Pin),
    /// Append to live:add (idle journal) or add a note with note:add (owner policy).
    Add {
        #[command(flatten)]
        pin: Pin,
        /// UTF-8 file or - for stdin. Preserves trailing newlines.
        #[arg(long)]
        file: String,
    },
    /// Remove a live destination, policy note or authored next_request entry.
    Remove(Pin),
}

#[derive(Debug, clap::Args)]
struct Pin {
    /// Exact ID from list, never a label or index.
    id: String,
    /// The same row's guard from list. Not a credential.
    #[arg(long, allow_hyphen_values = true)]
    guard: String,
}

fn text_file(path: &str) -> Result<String> {
    let mut text = String::new();
    let limit = MAX_REQUEST_TEXT as u64 + 1;
    if path == "-" {
        io::stdin().lock().take(limit).read_to_string(&mut text)?;
    } else {
        File::open(path).context("Open input text")?.take(limit).read_to_string(&mut text)?;
    }
    ensure!(text.len() <= MAX_REQUEST_TEXT, "Input text exceeds 256 KiB");
    Ok(text)
}

fn image_file(path: &str) -> Result<Media> {
    let (bytes, mime) = read_local_image(path, MAX_REQUEST_MEDIA, MAX_REQUEST_MEDIA)?;
    Ok(Media { mime: mime.into(), data: STANDARD.encode(bytes) })
}

pub(super) fn execute(args: Args) -> Result<Value> {
    let selection = args.target.select()?;
    let rows = selection.rows()?;
    let pin = match &args.command {
        Command::List => {
            let metadata = rows.iter().map(|row| row.describe(&selection)).collect::<Result<Vec<_>>>()?;
            let mut result = json!({"project_id":selection.project, "owner":selection.owner,
                "session_id":selection.scope.session_id,
                "request_inputs":selection.writable().is_some_and(|live| live.request_inputs.is_some())});
            result["rows"] = Value::Array(metadata);
            return Ok(result);
        }
        Command::Show(pin) | Command::Replace { pin, .. } | Command::Add { pin, .. } |
        Command::Exclude(pin) | Command::Restore(pin) | Command::Remove(pin) => pin,
    };
    let row = rows.iter().find(|r| r.id == pin.id).context("No such editable ID; list again")?;
    ensure!(row.guard(&selection)? == pin.guard, "Input guard changed; list again");
    if matches!(args.command, Command::Show(_)) { return row.show(); }
    save::execute(&selection, row, args.command)
}

#[cfg(test)]
#[path = "inputs/tests.rs"]
mod tests;
