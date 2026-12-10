use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use herdr_trackr::types::{CreateTaskList, DialogTarget, TaskTypePreferences, UsagePolicy};
use serde_json::Value;
use trackr_agent_tools::{ApiClient, print_json, read_json};

#[derive(Debug, Parser)]
#[command(
    name = "trackr-orchestrate",
    about = "Generate a normalized Trackr task list",
    after_help = "Use the exact credential-available model selector from trackr-models. Default (standard) is always available with an optional native checklist or explicitly authored OMP subagent plan; only Agentic Loop, Prompt User to Complete Task, and Ask User have preference flags. Generated agent-backed tasks immediately provision or reuse managed Herdr/OMP agents for their selected workspace/model; playback stays paused. Human-only tasks create no agent. Deleting a generated task releases its reference; Shared model agents close only after their last task reference. Named roster base runtimes remain owned and idle until roster deletion; task-local context runtimes still close with their task."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Submit a complete CreateTaskList JSON body from a file or standard input.
    Submit {
        /// JSON file to read, or '-' for standard input.
        json_source: String,
    },
    /// Build and submit a CreateTaskList body from command-line options.
    Create(CreateArgs),
}

#[derive(Debug, Args)]
struct CreateArgs {
    /// Workspace goals verbatim (up to 10000 Unicode scalar values); pass '' for graph-informed Auto-fill.
    /// For a project enrolled in a completion check, supply its unchanged goals at the bound revision.
    #[arg(long)]
    goals: String,
    /// Revision observed for this workspace with trackr-project get-goals. A stale revision conflicts.
    #[arg(long)]
    expected_goals_revision: u64,
    /// Exact canonical provider/model-id for the orchestrator.
    #[arg(long)]
    model: String,
    #[arg(long, value_enum)]
    usage_policy: UsagePolicyArg,
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=5))]
    agentic_loop_preference: u8,
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=5))]
    prompt_user_to_complete_task_preference: u8,
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=5))]
    ask_user_preference: u8,
    #[arg(long)]
    ask_user_tab_id: Option<String>,
    #[arg(long)]
    ask_user_agent_id: Option<String>,
    #[arg(long)]
    ask_user_agent_name: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum UsagePolicyArg {
    #[value(alias = "luna_only")]
    LunaOnly,
    Economy,
    Balanced,
    Quality,
    #[value(alias = "astra_only")]
    AstraOnly,
}

impl From<UsagePolicyArg> for UsagePolicy {
    fn from(value: UsagePolicyArg) -> Self {
        match value {
            UsagePolicyArg::LunaOnly => Self::LunaOnly,
            UsagePolicyArg::Economy => Self::Economy,
            UsagePolicyArg::Balanced => Self::Balanced,
            UsagePolicyArg::Quality => Self::Quality,
            UsagePolicyArg::AstraOnly => Self::AstraOnly,
        }
    }
}

fn create_payload(args: CreateArgs) -> Result<Value> {
    let ask_user_target = match (
        args.ask_user_tab_id,
        args.ask_user_agent_id,
        args.ask_user_agent_name,
    ) {
        (None, None, None) => None,
        (Some(tab_id), Some(agent_id), Some(agent_name)) => Some(DialogTarget {
            tab_id,
            agent_id,
            agent_name,
        }),
        _ => bail!(
            "Ask User target requires --ask-user-tab-id, --ask-user-agent-id, and --ask-user-agent-name together"
        ),
    };

    let request = CreateTaskList {
        goals: args.goals,
        expected_goals_revision: args.expected_goals_revision,
        model: args.model,
        space_id: String::new(),
        space_name: None,
        usage_policy: args.usage_policy.into(),
        task_type_preferences: TaskTypePreferences {
            agentic_loop: args.agentic_loop_preference,
            prompt_user_to_complete_task: args.prompt_user_to_complete_task_preference,
            ask_user: args.ask_user_preference,
        },
        ask_user_target,
    }
    .normalize()?;

    Ok(serde_json::to_value(request)?)
}

fn payload_for(command: Command) -> Result<Value> {
    match command {
        Command::Submit { json_source } => read_json(&json_source),
        Command::Create(args) => create_payload(args),
    }
}

fn run() -> Result<()> {
    let payload = payload_for(Cli::parse().command)?;
    let response = ApiClient::from_env()?.post("/api/task-lists", &payload)?;
    print_json(&response)
}

fn main() -> ExitCode {
    match herdr_trackr::set_process_name().and_then(|()| run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };

    use serde_json::json;

    use super::*;

    static FILE_NUMBER: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn requires_a_complete_ask_user_target_tuple() {
        let cli = Cli::try_parse_from([
            "trackr-orchestrate",
            "create",
            "--goals",
            "Plan it",
            "--expected-goals-revision",
            "0",
            "--model",
            "openai/gpt-5.6",
            "--usage-policy",
            "balanced",
            "--agentic-loop-preference",
            "0",
            "--prompt-user-to-complete-task-preference",
            "0",
            "--ask-user-preference",
            "2",
            "--ask-user-tab-id",
            "tab-1",
        ])
        .unwrap();

        assert!(payload_for(cli.command).is_err());
    }

    #[test]
    fn shared_normalization_requires_a_target_unless_dialogs_are_disabled() {
        let enabled = Cli::try_parse_from([
            "trackr-orchestrate",
            "create",
            "--goals",
            "Plan it",
            "--expected-goals-revision",
            "0",
            "--model",
            "openai/gpt-5.6",
            "--usage-policy",
            "balanced",
            "--agentic-loop-preference",
            "0",
            "--prompt-user-to-complete-task-preference",
            "0",
            "--ask-user-preference",
            "0",
        ])
        .unwrap();
        assert!(payload_for(enabled.command).is_err());

        let disabled = Cli::try_parse_from([
            "trackr-orchestrate",
            "create",
            "--goals",
            " \nPlan it\r\n",
            "--expected-goals-revision",
            "29",
            "--model",
            "openai/gpt-5.6",
            "--usage-policy",
            "balanced",
            "--agentic-loop-preference",
            "0",
            "--prompt-user-to-complete-task-preference",
            "0",
            "--ask-user-preference",
            "1",
        ])
        .unwrap();
        let payload = payload_for(disabled.command).unwrap();
        assert_eq!(payload["ask_user_target"], Value::Null);
        assert_eq!(payload["goals"], " \nPlan it\r\n");
        assert_eq!(payload["expected_goals_revision"], 29);
        for key in ["title", "description", "space_id", "space_name"] {
            assert!(payload.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn rejects_preferences_outside_zero_through_five_during_parsing() {
        let result = Cli::try_parse_from([
            "trackr-orchestrate",
            "create",
            "--goals",
            "Plan it",
            "--expected-goals-revision",
            "0",
            "--model",
            "openai/gpt-5.6",
            "--usage-policy",
            "balanced",
            "--agentic-loop-preference",
            "6",
            "--prompt-user-to-complete-task-preference",
            "0",
            "--ask-user-preference",
            "1",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn rejects_obsolete_flags_instead_of_aliasing_them() {
        for flag in ["--title", "--description", "--todo-list-preference", "--meta-task-preference"] {
            let error = Cli::try_parse_from([
                "trackr-orchestrate",
                "create",
                "--goals",
                "Plan it",
                "--expected-goals-revision",
                "0",
                "--model",
                "provider/model",
                "--usage-policy",
                "balanced",
                "--agentic-loop-preference",
                "0",
                "--prompt-user-to-complete-task-preference",
                "0",
                "--ask-user-preference",
                "1",
                flag,
                "2",
            ])
            .unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }

    #[test]
    fn blank_goals_request_autofill_but_omitted_goals_or_revision_reject() {
        let base = ["trackr-orchestrate", "create", "--model", "provider/model",
            "--usage-policy", "balanced", "--agentic-loop-preference", "0",
            "--prompt-user-to-complete-task-preference", "0", "--ask-user-preference", "1"];
        let parse = |args: &[&str]| Cli::try_parse_from(base.iter().copied().chain(args.iter().copied()));
        assert!(parse(&["--goals", ""]).is_err());
        assert!(parse(&["--expected-goals-revision", "0"]).is_err());
        assert!(parse(&["--goals", "", "--expected-goals-revision", "-1"]).is_err());
        let cli = parse(&["--goals", "", "--expected-goals-revision", "0"]).unwrap();
        let payload = payload_for(cli.command).unwrap();
        assert_eq!(payload["goals"], "");
        assert_eq!(payload["expected_goals_revision"], 0);
    }

    #[test]
    fn submit_preserves_future_json_fields() {
        let path = std::env::temp_dir().join(format!(
            "trackr-orchestrate-{}-{}.json",
            std::process::id(),
            FILE_NUMBER.fetch_add(1, Ordering::Relaxed)
        ));
        let expected = json!({
            "goals": "Future request",
            "expected_goals_revision": 17,
            "future_field": { "kept": [true, 17] }
        });
        fs::write(&path, serde_json::to_vec(&expected).unwrap()).unwrap();
        let cli =
            Cli::try_parse_from(["trackr-orchestrate", "submit", path.to_str().unwrap()]).unwrap();
        let actual = payload_for(cli.command).unwrap();
        fs::remove_file(path).unwrap();

        assert_eq!(actual, expected);
    }
}
