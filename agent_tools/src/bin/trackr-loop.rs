use anyhow::Result;
use clap::{Parser, ValueEnum};
use herdr_trackr::types::{AgenticLoopPattern, CreateTask, SpecialistAgent, TaskConfig, TaskKind};
use serde_json::{Value, json};
use trackr_agent_tools::{ApiClient, TaskTriggerArgument, print_json};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum PatternArgument {
    Autonomous,
    #[value(alias = "evaluator_optimizer")]
    EvaluatorOptimizer,
    #[value(alias = "retry_recovery")]
    RetryRecovery,
    Monitor,
    #[value(alias = "plan_execute_replan")]
    PlanExecuteReplan,
    #[value(alias = "verify_repair")]
    VerifyRepair,
    #[value(alias = "human_checkpoint")]
    HumanCheckpoint,
    #[value(alias = "escalation_fallback")]
    EscalationFallback,
}

impl From<PatternArgument> for AgenticLoopPattern {
    fn from(value: PatternArgument) -> Self {
        match value {
            PatternArgument::Autonomous => Self::Autonomous,
            PatternArgument::EvaluatorOptimizer => Self::EvaluatorOptimizer,
            PatternArgument::RetryRecovery => Self::RetryRecovery,
            PatternArgument::Monitor => Self::Monitor,
            PatternArgument::PlanExecuteReplan => Self::PlanExecuteReplan,
            PatternArgument::VerifyRepair => Self::VerifyRepair,
            PatternArgument::HumanCheckpoint => Self::HumanCheckpoint,
            PatternArgument::EscalationFallback => Self::EscalationFallback,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum AgentArgument {
    Scout,
    Sonic,
    Task,
    Reviewer,
    #[value(alias = "security_reviewer")]
    SecurityReviewer,
}

impl From<AgentArgument> for SpecialistAgent {
    fn from(value: AgentArgument) -> Self {
        match value {
            AgentArgument::Scout => Self::Scout,
            AgentArgument::Sonic => Self::Sonic,
            AgentArgument::Task => Self::Task,
            AgentArgument::Reviewer => Self::Reviewer,
            AgentArgument::SecurityReviewer => Self::SecurityReviewer,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "trackr-loop",
    about = "Create a fully configured Trackr agentic-loop task",
    after_help = "Select an exact credential-available --root-model from trackr-models, or select a named managed roster identity with --agent-id and inherit its current exact model. Supplying both requires an exact model match. Omitted agent_id uses Shared model agent mode: same-workspace/model tasks share an agent; distinct roster identities never share merely because their models match. Task creation provisions the assigned agent; Play permits execution subject to project concurrency and admission barriers. A fallback model remains an explicit separate selection. Graph shows the end condition in a rectangular While: not (<condition>) node with True/False branches. Hovering any part of the Loop group animates its labels together; this is display-only and does not change the saved condition or execution."
)]
struct Arguments {
    #[arg(long)]
    title: String,

    #[arg(long)]
    description: Option<String>,

    /// Exact root model; optional when --agent-id inherits a named agent's model.
    #[arg(
        long,
        value_name = "PROVIDER/MODEL",
        required_unless_present = "agent_id"
    )]
    root_model: Option<String>,

    /// Durable managed roster UUID, not a native hierarchy agent ID.
    #[arg(long, value_name = "UUID")]
    agent_id: Option<Uuid>,

    /// Ordinary task prerequisite UUID; repeat for up to 64 unique IDs. Each must reach Done.
    #[arg(long = "prerequisite", value_name = "UUID")]
    prerequisites: Vec<Uuid>,

    /// Entry/exit routing policy; fifo intentionally defaults both to queue continuation.
    /// Connection-only entry requires a fresh selected traversal, never manual Doing.
    #[arg(long, value_enum, default_value = "fifo")]
    trigger_mode: TaskTriggerArgument,

    #[arg(long)]
    pattern: PatternArgument,

    #[arg(long)]
    end_condition: String,

    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u16).range(5..=1_440))]
    time_limit: u16,

    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u16).range(1..=100))]
    max_iterations: u16,

    /// Poll interval in seconds; required only for the monitor pattern.
    #[arg(long, value_parser = clap::value_parser!(u16).range(5..=3_600))]
    monitor_poll: Option<u16>,

    /// Verifier to execute directly through the loop runtime; valid only for verify-repair.
    #[arg(long)]
    verification_command: Option<String>,

    /// Verification timeout in seconds; required only for verify-repair.
    #[arg(long, value_parser = clap::value_parser!(u16).range(5..=300))]
    verification_timeout: Option<u16>,

    /// Fallback agent; required only for escalation-fallback.
    #[arg(long)]
    fallback_agent: Option<AgentArgument>,

    /// Canonical provider/model-id; required only for escalation-fallback.
    #[arg(long, value_name = "PROVIDER/MODEL")]
    fallback_model: Option<String>,

    /// Iteration after which to escalate; required only for escalation-fallback.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=99))]
    escalation_threshold: Option<u16>,
}

fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let body = build_payload(Arguments::parse())?;
    let response = ApiClient::from_env()?.post("/api/tasks", &body)?;
    print_json(&response)
}

fn build_payload(arguments: Arguments) -> Result<Value> {
    let task = CreateTask {
        agent_id: arguments.agent_id,
        title: arguments.title,
        description: arguments.description,
        images: Vec::new(),
        prerequisite_ids: arguments.prerequisites,
        trigger_mode: arguments.trigger_mode.into(),
        model: arguments.root_model,
        space_id: None,
        space_name: None,
        task_kind: TaskKind::AgenticLoop,
        task_config: Some(TaskConfig::AgenticLoop {
            loop_pattern: arguments.pattern.into(),
            end_condition: arguments.end_condition,
            time_limit_minutes: arguments.time_limit,
            max_iterations: arguments.max_iterations,
            poll_interval_seconds: arguments.monitor_poll,
            verification_command: arguments.verification_command,
            verification_timeout_seconds: arguments.verification_timeout,
            fallback_agent: arguments.fallback_agent.map(Into::into),
            fallback_model: arguments.fallback_model,
            escalate_after_iterations: arguments.escalation_threshold,
        }),
    }
    .normalize()?;
    Ok(json!({
        "title": task.title,
        "description": task.description,
        "model": task.model,
        "agent_id": task.agent_id,
        "prerequisite_ids": task.prerequisite_ids,
        "trigger_mode": task.trigger_mode,
        "task_kind": task.task_kind,
        "task_config": task.task_config,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(extra: &[&str]) -> Arguments {
        let mut input = vec![
            "trackr-loop",
            "--title",
            "Release",
            "--root-model",
            "provider/root",
            "--pattern",
            "autonomous",
            "--end-condition",
            "The release is complete",
        ];
        input.extend_from_slice(extra);
        Arguments::try_parse_from(input).unwrap()
    }

    #[test]
    fn supports_pattern_specific_monitor_verify_and_fallback_fields() {
        let mut monitor = parse(&["--monitor-poll", "15"]);
        monitor.pattern = PatternArgument::Monitor;
        assert_eq!(
            build_payload(monitor).unwrap()["task_config"]["poll_interval_seconds"],
            15
        );

        let mut verify = parse(&[
            "--verification-command",
            "cargo test --workspace",
            "--verification-timeout",
            "90",
        ]);
        verify.pattern = PatternArgument::VerifyRepair;
        let payload = build_payload(verify).unwrap();
        assert_eq!(
            payload["task_config"]["verification_command"],
            "cargo test --workspace"
        );
        assert_eq!(payload["task_config"]["verification_timeout_seconds"], 90);

        let mut fallback = parse(&[
            "--fallback-agent",
            "security-reviewer",
            "--fallback-model",
            "provider/fallback",
            "--escalation-threshold",
            "3",
        ]);
        fallback.pattern = PatternArgument::EscalationFallback;
        let payload = build_payload(fallback).unwrap();
        assert_eq!(
            payload["task_config"]["fallback_agent"],
            "security_reviewer"
        );
        assert_eq!(
            payload["task_config"]["fallback_model"],
            "provider/fallback"
        );
        assert_eq!(payload["task_config"]["escalate_after_iterations"], 3);
    }

    #[test]
    fn rejects_missing_or_cross_pattern_extras_before_posting() {
        assert!(build_payload(parse(&["--monitor-poll", "15"])).is_err());

        let mut monitor_without_poll = parse(&[]);
        monitor_without_poll.pattern = PatternArgument::Monitor;
        assert!(build_payload(monitor_without_poll).is_err());

        let mut verify_without_timeout = parse(&["--verification-command", "true"]);
        verify_without_timeout.pattern = PatternArgument::VerifyRepair;
        assert!(build_payload(verify_without_timeout).is_err());

        let mut fallback_without_agent = parse(&[
            "--fallback-model",
            "provider/fallback",
            "--escalation-threshold",
            "3",
        ]);
        fallback_without_agent.pattern = PatternArgument::EscalationFallback;
        assert!(build_payload(fallback_without_agent).is_err());
    }

    #[test]
    fn accepts_every_pattern_and_agent_spelling() {
        for pattern in [
            "autonomous",
            "evaluator-optimizer",
            "retry-recovery",
            "monitor",
            "plan-execute-replan",
            "verify-repair",
            "human-checkpoint",
            "escalation-fallback",
        ] {
            assert!(
                PatternArgument::from_str(pattern, false).is_ok(),
                "{pattern}"
            );
        }
        for agent in ["scout", "sonic", "task", "reviewer", "security-reviewer"] {
            assert!(AgentArgument::from_str(agent, false).is_ok(), "{agent}");
        }
    }

    #[test]
    fn prerequisites_are_atomic_bounded_and_unique() {
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        let payload = build_payload(parse(&[
            "--prerequisite",
            &first,
            "--prerequisite",
            &second,
        ]))
        .unwrap();
        assert_eq!(payload["prerequisite_ids"], json!([first, second]));
        assert!(
            build_payload(parse(
                &["--prerequisite", &first, "--prerequisite", &first,]
            ))
            .is_err()
        );
        let mut oversized = parse(&[]);
        oversized.prerequisites = (0..65).map(|_| Uuid::new_v4()).collect();
        assert!(build_payload(oversized).is_err());
    }
}
