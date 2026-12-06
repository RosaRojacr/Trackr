use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use herdr_trackr::questions::QuestionAnswer;
use serde_json::Value;
use trackr_agent_tools::{ApiClient, parse_id, print_json, read_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-question",
    about = "List, inspect and answer canonical OMP and Trackr questions",
    after_help = "Uses TASK_TRACKER_API_URL (default http://127.0.0.1:8000). Questions are global: TASK_TRACKER_PROJECT_ID is ignored, including for unassociated OMP sessions. IDs are exact canonical question UUIDs, not task, attempt, decision, session or tool-call IDs.\n\nList returns pending questions only. Show includes terminal state and the winning answer. First committed answer wins; an identical replay succeeds, a conflicting answer or cancelled question fails. No automatic retries. If a mutation outcome is uncertain, show the same ID before retrying the identical payload."
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List pending questions from every source, including OMP sessions without a project.
    List,
    /// Read the original prompt, source identity, choices, status and any winning answer.
    Show {
        #[arg(value_name = "QUESTION_ID", value_parser = parse_id)]
        id: String,
    },
    #[command(
        after_help = r#"JSON_SOURCE is a JSON file or - for stdin. Send a typed object, not a JSON string or plain-text response. Unknown fields, missing required fields and invalid types are rejected. The backend also validates the answer against the exact original question and its current state. Text is not trimmed or reinterpreted.

Answer kinds (match the source shown by show):
  OMP selections/free text:
    {"kind":"submit","results":[{"id":"original-question-id","selected_options":[],"custom_input":"free text","timed_out":false}]}
    Each result requires id and selected_options. custom_input is accepted only when the original question's required allow_custom_input capability is true. Single-select uses either one exact original label or custom_input with []; multi-select may combine original labels with custom_input. custom_input, note and timed_out may be omitted or null. Send only the active editor's text: a note for regular choices or custom_input for Other, never a hidden draft. Include every original question ID. A timeout is explicit, never inferred.
  Recovery decision (exact offered label, not a playback control):
    {"kind":"submit","results":[{"id":"decision","selected_options":["Leave held"]}]}
    When offered, submit a new, separate goal as custom_input "Follow up: <goal>" with selected_options:[], no note or timeout. Read the original goal-attempts timeline to verify its effect.
  OMP chat handoff:
    {"kind":"chat"}
  Prompt user to complete task:
    {"kind":"prompt_user_to_complete_task","outcome":"finished","response":"response"}
    outcome must be finished or cannot_complete; response may be omitted or null.
  Routing:
    {"kind":"routing","choice":"normal"}
    choice is literal normal or an exact stable UUID from Question.choices[].id, never a display label.

Multiline strings are preserved. Responses print the complete canonical Question, including its winning answer. A conflicting stale answer exits unsuccessfully with the backend HTTP status and detail."#
    )]
    /// Submit a typed QuestionAnswer from a JSON file or stdin (-), without project scope.
    Answer {
        #[arg(value_name = "QUESTION_ID", value_parser = parse_id)]
        id: String,
        #[arg(value_name = "JSON_SOURCE")]
        json_source: String,
    },
}

fn execute(command: Command) -> Result<Value> {
    let client = ApiClient::global_from_env()?;
    Ok(match command {
        Command::List => client.get("/api/questions")?,
        Command::Show { id } => client.get(&format!("/api/questions/{id}"))?,
        Command::Answer { id, json_source } => {
            let answer: QuestionAnswer = serde_json::from_value(read_json(&json_source)?)
                .context("Invalid QuestionAnswer; see trackr-question answer --help")?;
            client.post(
                &format!("/api/questions/{id}/answer"),
                &serde_json::to_value(answer)?,
            )?
        }
    })
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    print_json(&execute(Arguments::parse().command)?)
}
