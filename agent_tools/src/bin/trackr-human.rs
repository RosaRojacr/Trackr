use std::process;

use anyhow::Result;
use clap::{Parser, Subcommand};
use herdr_trackr::questions::QuestionAnswer;
use herdr_trackr::types::HumanOutcome;
use serde_json::Value;
use trackr_agent_tools::{ApiClient, parse_id, print_json};

#[derive(Debug, Parser)]
#[command(
    about = "Answer a Prompt User to Complete Task question by UUID",
    after_help = "Use trackr-question list or trackr-question show to find the QUESTION_ID, not the task ID. This command uses TASK_TRACKER_API_URL (default http://127.0.0.1:8000) and ignores TASK_TRACKER_PROJECT_ID.\n\nTrackr checks the question source and waiting attempt, then saves your response verbatim. The first answer wins. Repeating the same answer is safe. A different answer or a cancelled question returns an error. There's no automatic retry. If you're unsure whether the answer was saved, run trackr-question show QUESTION_ID.\n\nFor OMP questions, use trackr-question answer QUESTION_ID JSON_SOURCE. It supports multi-select, free text, notes and chat and replaces the old text-only Ask User command."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Mark the task as finished.
    Finish {
        #[arg(value_name = "QUESTION_ID", value_parser = parse_id)]
        question_id: String,
        /// Response to send verbatim. Omit it to send null.
        #[arg(long)]
        response: Option<String>,
    },
    /// Report that you couldn't complete the task.
    CannotComplete {
        #[arg(value_name = "QUESTION_ID", value_parser = parse_id)]
        question_id: String,
        /// Response to send verbatim. Omit it to send null.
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
