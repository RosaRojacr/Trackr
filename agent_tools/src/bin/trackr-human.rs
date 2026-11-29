use std::process;

use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::questions::QuestionAnswer;
use herdr_trackr::types::HumanOutcome;
use serde_json::Value;
use trackr_agent_tools::{ApiClient, parse_id, print_json};

#[derive(Debug, Parser)]
#[command(
    about = "Resolve a prompt-user-to-complete-task question by its exact canonical question UUID",
    after_help = "Use trackr-question list/show to find the QUESTION_ID (not the task ID). Uses TASK_TRACKER_API_URL (default http://127.0.0.1:8000); TASK_TRACKER_PROJECT_ID is ignored. Responses are preserved verbatim. The canonical broker validates the source and exact waiting attempt; the first answer wins, identical replay succeeds, and conflicting or cancelled answers fail. No automatic retries: inspect trackr-question show QUESTION_ID after an uncertain outcome.\n\nThe obsolete text-only ask user answer command has been removed. Use trackr-question answer QUESTION_ID JSON_SOURCE for structured OMP answers, including multi-select, free text, notes and chat."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Finish the exact prompt-user-to-complete-task question successfully.
    Finish {
        #[arg(value_name = "QUESTION_ID", value_parser = parse_id)]
        question_id: String,
        /// Literal response; omission sends null, without a fabricated answer.
        #[arg(long)]
        response: Option<String>,
    },
    /// Mark the exact prompt-user-to-complete-task question as unable to complete.
    CannotComplete {
        #[arg(value_name = "QUESTION_ID", value_parser = parse_id)]
        question_id: String,
        /// Literal response; omission sends null, without a fabricated answer.
        #[arg(long)]
        response: Option<String>,
    },
}

fn resolution_payload(outcome: HumanOutcome, response: Option<String>) -> Result<Value> {
    Ok(serde_json::to_value(
        QuestionAnswer::PromptUserToCompleteTask { outcome, response },
    )?)
}

fn run(cli: Cli) -> Result<()> {
    let client = ApiClient::global_from_env()?;
    let (question_id, outcome, response) = match cli.command {
        Command::Finish {
            question_id,
            response,
        } => (question_id, HumanOutcome::Finished, response),
        Command::CannotComplete {
            question_id,
            response,
        } => (question_id, HumanOutcome::CannotComplete, response),
    };
    let response = client.post(
        &format!("/api/questions/{question_id}/answer"),
        &resolution_payload(outcome, response)?,
    )?;
    print_json(&response)
}

fn main() {
    if let Err(error) = herdr_trackr::set_process_name().and_then(|()| run(Cli::parse())) {
        eprintln!("{error:#}");
        process::exit(1);
    }
}
