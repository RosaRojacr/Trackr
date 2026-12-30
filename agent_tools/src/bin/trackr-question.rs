use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use herdr_trackr::questions::QuestionAnswer;
use serde_json::Value;
use trackr_agent_tools::{ApiClient, parse_id, print_json, read_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-question",
    about = "List, inspect and answer OMP and Trackr questions",
    after_help = "Uses TASK_TRACKER_API_URL (default http://127.0.0.1:8000). Questions span all projects and OMP sessions, including sessions without a project. TASK_TRACKER_PROJECT_ID is ignored. Use the question UUID, not a task, attempt, decision, session or tool-call ID.\n\nlist shows only pending questions. show also includes the final status and accepted answer. The first saved answer wins. Repeating it is safe, but a different answer or a cancelled question returns an error. The CLI never retries automatically. If you're unsure whether an answer was saved, run show for the same ID before resending the identical answer."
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
        after_help = r#"Use a JSON file for JSON_SOURCE or - for stdin. Send an object, not a JSON string or plain text. The backend checks the fields, types and answer against the original question and its current status. Unknown fields and missing required fields are errors. Text is kept exactly as entered.

Answer kinds (match the source reported by show):
  OMP selections/free text:
    {"kind":"submit","results":[{"id":"original-question-id","selected_options":[],"custom_input":"free text","timed_out":false}]}
    Include every original question ID. Each result needs id and selected_options. Use custom_input only if the original question has allow_custom_input:true. For single-select, send one exact label or send custom_input with selected_options:[]. Multi-select can combine original labels with custom_input. You can omit custom_input, note and timed_out or set them to null. Send only the visible editor's text: note for regular choices or custom_input for Other. Never send a hidden draft. Set timed_out explicitly for a timeout.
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

Multiline strings are preserved. The response includes the complete Question and its accepted answer. If a stale answer conflicts with it, the command exits with an error and shows the backend HTTP status and details."#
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
