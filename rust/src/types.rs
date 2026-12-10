pub const DEFAULT_PROJECT_ID: uuid::Uuid = uuid::Uuid::nil();

pub const fn default_project_id() -> uuid::Uuid {
    DEFAULT_PROJECT_ID
}

use std::collections::HashSet;
use std::path::{Component, Path};

use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;
pub(crate) fn serialized_json_size(value: &impl Serialize) -> Result<usize, serde_json::Error> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum Status {
    Todo,
    Doing,
    Done,
}

impl Status {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::Doing => "doing",
            Self::Done => "done",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "todo" => Some(Self::Todo),
            "doing" => Some(Self::Doing),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum ExecutionState {
    Idle,
    Running,
    Failed,
    Succeeded,
}

impl ExecutionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Failed => "failed",
            Self::Succeeded => "succeeded",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "idle" => Some(Self::Idle),
            "running" => Some(Self::Running),
            "failed" => Some(Self::Failed),
            "succeeded" => Some(Self::Succeeded),
            _ => None,
        }
    }
}

/// Fresh activity of an owned managed attempt, independent of playback permission.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TaskExecutionActivity {
    Running,
    Paused,
    Waiting,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoalOutcome {
    Succeeded,
    Partial,
    Failed,
    NeedsInput,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoalReport {
    pub outcome: GoalOutcome,
    #[serde(deserialize_with = "goal_reason")]
    #[schemars(with = "String")]
    pub reason: String,
    #[serde(deserialize_with = "goal_evidence")]
    #[schemars(with = "String")]
    pub evidence: String,
    pub replay_safe: bool,
}

fn goal_text(value: &str, limit: usize, name: &str) -> Result<(), ValidationError> {
    if value.trim().is_empty() || value.len() > limit {
        return Err(ValidationError::new(format!(
            "goal {name} must be nonblank and at most {limit} UTF-8 bytes"
        )));
    }
    Ok(())
}

fn goal_field<'de, D: Deserializer<'de>>(de: D, limit: usize, name: &str) -> Result<String, D::Error> {
    let value = String::deserialize(de)?;
    goal_text(&value, limit, name).map_err(serde::de::Error::custom)?;
    let trimmed = value.trim();
    Ok(if trimmed.len() == value.len() { value } else { trimmed.to_owned() })
}

fn goal_reason<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    goal_field(de, 500, "reason")
}

fn goal_evidence<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    goal_field(de, 5_000, "evidence")
}

impl GoalReport {
    pub fn validate(&self) -> Result<(), ValidationError> {
        goal_text(&self.reason, 500, "reason")?;
        goal_text(&self.evidence, 5_000, "evidence")
    }

}

/// Authenticated native observation, not a claim by the agent or proof of the goal.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EffectClass {
    PreSend,
    ConfirmedFailure,
    CommittedAction,
    UnknownDispatch,
}

impl EffectClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreSend => "pre_send",
            Self::ConfirmedFailure => "confirmed_failure",
            Self::CommittedAction => "committed_action",
            Self::UnknownDispatch => "unknown_dispatch",
        }
    }
}

/// Private, executor-issued identity of the effect. Never include the target or digest
/// in public task history, project saves or the diagnostic command prompt.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EffectCheckpoint {
    pub class: EffectClass,
    pub target: Option<String>,
    pub sha256: Option<String>,
    /// Affirmative before/after observation for this same operation. A no-op
    /// may be read back as state but must not buy another execution turn.
    #[serde(default)]
    pub changed: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoalAttempt {
    pub attempt_id: Uuid,
    /// Native execution/verification result, not the reported domain outcome.
    /// False includes preparation, verification, or interruption errors.
    pub execution_succeeded: bool,
    pub execution_error: Option<String>,
    /// Null when the native goal report was absent. Existing historical synthesized
    /// diagnostics are retained verbatim rather than retroactively reclassified.
    pub report: Option<GoalReport>,
    #[serde(default)]
    pub parent_attempt_id: Option<Uuid>,
    #[serde(default)]
    pub checkpoint: Option<EffectClass>,
    /// Result of the independent inspect on this attempt; null means not observed.
    #[serde(default)]
    pub diagnostic_readback: Option<bool>,
    /// achieved, retry_scheduled, diagnostic_scheduled, repair_scheduled, prerequisite_wait, escalated, or waiting.
    pub disposition: String,
    /// Exact authored prerequisites that were unmet at prerequisite_wait settlement.
    /// Absent for every other disposition; saved/imported evidence never grants replay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wait_prerequisite_ids: Vec<Uuid>,
}

/// Read-only evidence; an incident never grants a task admission.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
pub struct WorkerRecovery {
    pub attempt_id: Uuid,
    pub first_ms: u64,
    pub last_ms: u64,
    pub deadline_ms: u64,
    pub first_failure: String,
    pub observation: String,
    pub detail: String,
    pub runtime_id: Option<Uuid>,
    pub cleanup_phase: Option<String>,
    pub progress: String,
    pub play_generation: u64,
    pub retry_spent: bool,
    pub escalated_ms: Option<u64>,
    pub resolved_ms: Option<u64>,
    pub disposition: Option<String>,
    #[serde(default)]
    pub run_id: Option<Uuid>,
    /// Observed interval, not inferred tool execution time.
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub recent_actions: Vec<String>,
    #[serde(default)]
    pub stop_state: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub next_readback: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TaskKind {
    #[default]
    Standard,
    AgenticLoop,
    PromptUserToCompleteTask,
    AskUser,
}

impl TaskKind {
    pub(crate) const fn owns_agent(self) -> bool {
        matches!(self, Self::Standard | Self::AgenticLoop)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::AgenticLoop => "agentic_loop",
            Self::PromptUserToCompleteTask => "prompt_user_to_complete_task",
            Self::AskUser => "ask_user",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Standard => "Default",
            Self::AgenticLoop => "Agentic Loop",
            Self::PromptUserToCompleteTask => "Prompt User to Complete Task",
            Self::AskUser => "Ask User",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "standard" => Some(Self::Standard),
            "agentic_loop" => Some(Self::AgenticLoop),
            "prompt_user_to_complete_task" => Some(Self::PromptUserToCompleteTask),
            "ask_user" => Some(Self::AskUser),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsagePolicy {
    LunaOnly,
    Economy,
    #[default]
    Balanced,
    Quality,
    AstraOnly,
}

impl UsagePolicy {
    pub const ALL: [Self; 5] = [
        Self::LunaOnly,
        Self::Economy,
        Self::Balanced,
        Self::Quality,
        Self::AstraOnly,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LunaOnly => "luna_only",
            Self::Economy => "economy",
            Self::Balanced => "balanced",
            Self::Quality => "quality",
            Self::AstraOnly => "astra_only",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::LunaOnly => "Lowest Compute",
            Self::Economy => "Low Compute",
            Self::Balanced => "Balanced",
            Self::Quality => "High Compute",
            Self::AstraOnly => "Highest Compute",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::LunaOnly => "Use the lowest-compute available model for every subtask.",
            Self::Economy => "Favor lower-compute models; promote only when needed.",
            Self::Balanced => "Match available models to each subtask by compute need.",
            Self::Quality => "Favor higher-compute models; keep a lower-compute fast route.",
            Self::AstraOnly => "Use the highest-compute available model for every subtask.",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|policy| policy.as_str() == value)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum SpecialistAgent {
    Scout,
    Sonic,
    #[default]
    Task,
    Reviewer,
    SecurityReviewer,
}

impl SpecialistAgent {
    pub const ALL: [Self; 5] = [
        Self::Scout,
        Self::Sonic,
        Self::Task,
        Self::Reviewer,
        Self::SecurityReviewer,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scout => "scout",
            Self::Sonic => "sonic",
            Self::Task => "task",
            Self::Reviewer => "reviewer",
            Self::SecurityReviewer => "security-reviewer",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Scout => "Scout",
            Self::Sonic => "Sonic",
            Self::Task => "Task",
            Self::Reviewer => "Reviewer",
            Self::SecurityReviewer => "Security Reviewer",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoItemExecution {
    pub instructions: String,
    pub agent: SpecialistAgent,
    pub model: String,
}

impl TodoItemExecution {
    pub(crate) fn validate(&self) -> Result<(), ValidationError> {
        if self.instructions.trim().is_empty() || self.instructions.chars().nth(5000).is_some() {
            return Err(ValidationError::new(
                "execution instructions must contain 1..=5000 characters",
            ));
        }
        validate_model(&self.model)
    }
}

pub const MAX_TODO_PHASES: usize = 256;
pub const MAX_TODO_ITEMS: usize = 4096;
pub const MAX_TODO_PHASE_BYTES: usize = 4096;
pub const MAX_TODO_ITEM_BYTES: usize = 32768;
pub const MAX_TODO_CONFIG_BYTES: usize = 1_048_576;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoItemDefinition {
    pub id: Uuid,
    pub content: String,
    /// Null or omitted: the owning root agent executes this item itself.
    /// An explicit assignment dispatches its exact specialist/model child.
    /// Items run sequentially in phase/item order; native completion is required.
    #[serde(default)]
    pub execution: Option<TodoItemExecution>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TodoPhaseDefinition {
    pub id: Uuid,
    pub title: String,
    pub items: Vec<TodoItemDefinition>,
}

fn todo_label(mut value: String, limit: usize, field: &str) -> Result<String, ValidationError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > limit || trimmed.contains('\0') {
        return Err(ValidationError::new(format!(
            "{field} must be nonempty, NUL-free and at most {limit} UTF-8 bytes"
        )));
    }
    if trimmed.len() != value.len() {
        value = trimmed.to_owned();
    }
    Ok(value)
}

fn normalize_todo_phases(
    mut phases: Vec<TodoPhaseDefinition>,
) -> Result<Vec<TodoPhaseDefinition>, ValidationError> {
    if phases.len() > MAX_TODO_PHASES {
        return Err(ValidationError::new(
            "Todo lists support at most 256 phases",
        ));
    }
    let mut item_count = 0usize;
    for phase in &mut phases {
        item_count = item_count.saturating_add(phase.items.len());
        if phase.items.is_empty() || item_count > MAX_TODO_ITEMS {
            return Err(ValidationError::new(
                "Each authored phase needs at least one item, with at most 4096 items total; use phases:[] for an empty plan",
            ));
        }
        phase.title = todo_label(
            std::mem::take(&mut phase.title),
            MAX_TODO_PHASE_BYTES,
            "phase title",
        )?;
        for item in &mut phase.items {
            item.content = todo_label(
                std::mem::take(&mut item.content),
                MAX_TODO_ITEM_BYTES,
                "item content",
            )?;
            if let Some(execution) = &item.execution {
                execution.validate()?;
            }
        }
    }
    let mut identities = HashSet::with_capacity(phases.len() + item_count);
    let mut titles = HashSet::with_capacity(phases.len());
    let mut contents = HashSet::with_capacity(item_count);
    for phase in &phases {
        if phase.id.is_nil() || !identities.insert(phase.id) {
            return Err(ValidationError::new(
                "Todo phase/item identities must be unique nonnil UUIDs",
            ));
        }
        if !titles.insert(phase.title.as_str()) {
            return Err(ValidationError::new(
                "Todo phase titles must be unique for native targeting",
            ));
        }
        for item in &phase.items {
            if item.id.is_nil() || !identities.insert(item.id) {
                return Err(ValidationError::new(
                    "Todo phase/item identities must be unique nonnil UUIDs",
                ));
            }
            if !contents.insert(item.content.as_str()) {
                return Err(ValidationError::new(
                    "Todo item content must be unique for native targeting",
                ));
            }
        }
    }
    Ok(phases)
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskTypePreferences {
    pub agentic_loop: u8,
    pub prompt_user_to_complete_task: u8,
    pub ask_user: u8,
}

impl Default for TaskTypePreferences {
    fn default() -> Self {
        Self {
            agentic_loop: 0,
            prompt_user_to_complete_task: 0,
            ask_user: 0,
        }
    }
}

impl TaskTypePreferences {
    pub fn normalize(self) -> Result<Self, ValidationError> {
        if [
            self.agentic_loop,
            self.prompt_user_to_complete_task,
            self.ask_user,
        ]
        .into_iter()
        .all(|value| value <= 5)
        {
            Ok(self)
        } else {
            Err(ValidationError::new(
                "task type preferences must be between 0 and 5",
            ))
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DialogTarget {
    pub tab_id: String,
    pub agent_id: String,
    pub agent_name: String,
}

impl DialogTarget {
    fn normalize(self) -> Result<Self, ValidationError> {
        Ok(Self {
            tab_id: normalized_required(self.tab_id, 100, "tab_id")?,
            agent_id: normalized_required(self.agent_id, 100, "agent_id")?,
            agent_name: normalized_required(self.agent_name, 100, "agent_name")?,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum AgenticLoopPattern {
    #[default]
    Autonomous,
    EvaluatorOptimizer,
    RetryRecovery,
    Monitor,
    PlanExecuteReplan,
    VerifyRepair,
    HumanCheckpoint,
    EscalationFallback,
}

impl AgenticLoopPattern {
    pub const ALL: [Self; 8] = [
        Self::Autonomous,
        Self::EvaluatorOptimizer,
        Self::RetryRecovery,
        Self::Monitor,
        Self::PlanExecuteReplan,
        Self::VerifyRepair,
        Self::HumanCheckpoint,
        Self::EscalationFallback,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Autonomous => "autonomous",
            Self::EvaluatorOptimizer => "evaluator_optimizer",
            Self::RetryRecovery => "retry_recovery",
            Self::Monitor => "monitor",
            Self::PlanExecuteReplan => "plan_execute_replan",
            Self::VerifyRepair => "verify_repair",
            Self::HumanCheckpoint => "human_checkpoint",
            Self::EscalationFallback => "escalation_fallback",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Autonomous => "Autonomous",
            Self::EvaluatorOptimizer => "Evaluate & Improve",
            Self::RetryRecovery => "Retry & Recover",
            Self::Monitor => "Monitor & Respond",
            Self::PlanExecuteReplan => "Plan, Execute & Replan",
            Self::VerifyRepair => "Verify & Repair",
            Self::HumanCheckpoint => "Human Checkpoint",
            Self::EscalationFallback => "Escalation & Fallback",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Autonomous => {
                "Observe the current state, take the next useful action, and adapt until the end condition is met. Best for open-ended work where the agent can judge progress without a separate gate."
            }
            Self::EvaluatorOptimizer => {
                "Improve the work in repeated passes, with an independent Reviewer critiquing each iteration. Best when output quality benefits from explicit feedback before completion."
            }
            Self::RetryRecovery => {
                "Attempt the work, diagnose failures, and change strategy before trying again. Best for fallible operations where recovery should stay within one loop."
            }
            Self::Monitor => {
                "Observe external state and respond when action is needed, waiting the configured interval between checks. Best for tasks driven by changes outside the agent."
            }
            Self::PlanExecuteReplan => {
                "Create a plan, execute its next step, and revise the plan as new information appears. Best for multi-step work whose route may change while the goal stays fixed."
            }
            Self::VerifyRepair => {
                "Run the configured verification command after each attempt and repair any reported failure. Completion requires the verifier to succeed, making this pattern suitable for objectively checkable work."
            }
            Self::HumanCheckpoint => {
                "Pause at meaningful decision points so a person can review progress or provide direction. Use this pattern when consequential choices should not be made autonomously."
            }
            Self::EscalationFallback => {
                "After the configured iteration threshold is reached, dispatch exactly one fallback child on the next iteration using the fallback agent and model. The root remains responsible for the loop afterward, without repeated escalation or silently switching its own identity."
            }
        }
    }
}

const fn default_agentic_loop_max_iterations() -> u16 {
    10
}

pub const MAX_SUBAGENTS: usize = 16;

/// One explicitly assigned native OMP child; a requested name is not an observed runtime ID.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct SubagentDefinition {
    #[cfg_attr(feature = "openapi", schemars(extend("pattern" = "^[A-Za-z][A-Za-z0-9]{0,31}$")))]
    pub name: String,
    #[cfg_attr(feature = "openapi", schemars(extend("pattern" = "^[A-Za-z0-9_-]{1,64}$")))]
    pub agent: String,
    #[cfg_attr(feature = "openapi", schemars(extend("minLength" = 1, "maxLength" = 5000)))]
    pub task: String,
}

impl SubagentDefinition {
    pub fn validate_fields(name: &str, agent: &str, task: &str) -> Result<(), &'static str> {
        if name.len() > 32
            || !name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            || !name.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err("subagent name must start with an ASCII letter and contain 1-32 ASCII letters or digits");
        }
        if !(1..=64).contains(&agent.len())
            || !agent.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err("subagent agent must be an exact 1-64 character native role (ASCII letters, digits, underscore or hyphen)");
        }
        let task = task.trim();
        if task.is_empty() || task.chars().nth(5000).is_some() {
            return Err("subagent task must contain 1-5000 characters after trimming");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TaskConfig {
    AgenticLoop {
        #[serde(default)]
        loop_pattern: AgenticLoopPattern,
        end_condition: String,
        time_limit_minutes: u16,
        #[serde(default = "default_agentic_loop_max_iterations")]
        max_iterations: u16,
        #[serde(default)]
        poll_interval_seconds: Option<u16>,
        #[serde(default)]
        verification_command: Option<String>,
        #[serde(default)]
        verification_timeout_seconds: Option<u16>,
        #[serde(default)]
        fallback_agent: Option<SpecialistAgent>,
        #[serde(default)]
        fallback_model: Option<String>,
        #[serde(default)]
        escalate_after_iterations: Option<u16>,
    },
    AskUser {
        tab_id: String,
        agent_id: String,
        agent_name: String,
    },
    /// Optional authored checklist for a Default (`standard`) task, not a task kind.
    TodoList { phases: Vec<TodoPhaseDefinition> },
    /// Optional authored children for a Standard task, dispatched only at execution.
    Subagents {
        #[cfg_attr(feature = "openapi", schemars(extend("minItems" = 1, "maxItems" = 16)))]
        agents: Vec<SubagentDefinition>,
    },
}

impl TaskConfig {
    pub fn normalize(self) -> Result<Self, ValidationError> {
        match self {
            Self::AgenticLoop {
                loop_pattern,
                end_condition,
                time_limit_minutes,
                max_iterations,
                poll_interval_seconds,
                verification_command,
                verification_timeout_seconds,
                fallback_agent,
                fallback_model,
                escalate_after_iterations,
            } => {
                if !(5..=1_440).contains(&time_limit_minutes) {
                    return Err(ValidationError::new(
                        "time_limit_minutes must be between 5 and 1440",
                    ));
                }
                if !(1..=100).contains(&max_iterations) {
                    return Err(ValidationError::new(
                        "max_iterations must be between 1 and 100",
                    ));
                }
                let poll_interval_seconds = match (loop_pattern, poll_interval_seconds) {
                    (AgenticLoopPattern::Monitor, Some(seconds))
                        if (5..=3_600).contains(&seconds) =>
                    {
                        Some(seconds)
                    }
                    (AgenticLoopPattern::Monitor, _) => {
                        return Err(ValidationError::new(
                            "monitor loops require poll_interval_seconds between 5 and 3600",
                        ));
                    }
                    (_, Some(_)) => {
                        return Err(ValidationError::new(
                            "poll_interval_seconds is only valid for monitor loops",
                        ));
                    }
                    (_, None) => None,
                };
                let (verification_command, verification_timeout_seconds) = match (
                    loop_pattern,
                    verification_command,
                    verification_timeout_seconds,
                ) {
                    (AgenticLoopPattern::VerifyRepair, Some(command), Some(timeout))
                        if (5..=300).contains(&timeout) =>
                    {
                        (
                            Some(normalized_required(command, 2_000, "verification_command")?),
                            Some(timeout),
                        )
                    }
                    (AgenticLoopPattern::VerifyRepair, _, _) => {
                        return Err(ValidationError::new(
                            "verify_repair loops require a nonempty verification_command of at most 2000 characters and verification_timeout_seconds between 5 and 300",
                        ));
                    }
                    (_, Some(_), _) | (_, _, Some(_)) => {
                        return Err(ValidationError::new(
                            "verification fields are only valid for verify_repair loops",
                        ));
                    }
                    (_, None, None) => (None, None),
                };
                let (fallback_agent, fallback_model, escalate_after_iterations) = match (
                    loop_pattern,
                    fallback_agent,
                    fallback_model,
                    escalate_after_iterations,
                ) {
                    (
                        AgenticLoopPattern::EscalationFallback,
                        Some(agent),
                        Some(model),
                        Some(threshold),
                    ) if threshold >= 1 && threshold < max_iterations => {
                        (Some(agent), normalize_model(Some(model))?, Some(threshold))
                    }
                    (AgenticLoopPattern::EscalationFallback, _, _, _) => {
                        return Err(ValidationError::new(
                            "escalation_fallback loops require fallback_agent, fallback_model, and escalate_after_iterations between 1 and max_iterations - 1",
                        ));
                    }
                    (_, Some(_), _, _) | (_, _, Some(_), _) | (_, _, _, Some(_)) => {
                        return Err(ValidationError::new(
                            "fallback fields are only valid for escalation_fallback loops",
                        ));
                    }
                    (_, None, None, None) => (None, None, None),
                };
                Ok(Self::AgenticLoop {
                    loop_pattern,
                    end_condition: normalized_required(end_condition, 5_000, "end_condition")?,
                    time_limit_minutes,
                    max_iterations,
                    poll_interval_seconds,
                    verification_command,
                    verification_timeout_seconds,
                    fallback_agent,
                    fallback_model,
                    escalate_after_iterations,
                })
            }
            Self::AskUser {
                tab_id,
                agent_id,
                agent_name,
            } => Ok(Self::AskUser {
                tab_id: normalized_required(tab_id, 100, "tab_id")?,
                agent_id: normalized_required(agent_id, 100, "agent_id")?,
                agent_name: normalized_required(agent_name, 100, "agent_name")?,
            }),
            Self::Subagents { mut agents } => {
                if !(1..=MAX_SUBAGENTS).contains(&agents.len()) {
                    return Err(ValidationError::new("subagents requires 1-16 assignments"));
                }
                let mut names = HashSet::with_capacity(agents.len());
                for child in &mut agents {
                    SubagentDefinition::validate_fields(&child.name, &child.agent, &child.task)
                        .map_err(ValidationError::new)?;
                    if !names.insert(child.name.as_str()) {
                        return Err(ValidationError::new("subagent names must be unique within a task"));
                    }
                    child.task = trimmed(std::mem::take(&mut child.task));
                }
                Ok(Self::Subagents { agents })
            }
            Self::TodoList { phases } => {
                let config = Self::TodoList {
                    phases: normalize_todo_phases(phases)?,
                };
                if serialized_json_size(&config)
                    .map_err(|error| ValidationError::new(error.to_string()))?
                    > MAX_TODO_CONFIG_BYTES
                {
                    return Err(ValidationError::new(
                        "Todo configuration exceeds the 1 MiB limit",
                    ));
                }
                Ok(config)
            }
        }
    }
}

pub fn validate_task_configuration(
    task_kind: TaskKind,
    task_config: Option<&TaskConfig>,
) -> Result<(), ValidationError> {
    let valid = matches!(
        (task_kind, task_config),
        (
            TaskKind::Standard | TaskKind::PromptUserToCompleteTask,
            None
        ) | (TaskKind::AgenticLoop, Some(TaskConfig::AgenticLoop { .. }))
            | (TaskKind::AskUser, Some(TaskConfig::AskUser { .. }))
            | (TaskKind::Standard, Some(TaskConfig::TodoList { .. } | TaskConfig::Subagents { .. }))
    );
    if valid {
        Ok(())
    } else {
        Err(ValidationError::new(
            "task_kind and task_config are inconsistent",
        ))
    }
}

pub const MAX_TASK_IMAGES: usize = 20;
pub const MAX_TASK_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_TASK_IMAGE_TOTAL_BYTES: usize = 32 * 1024 * 1024;

/// An OMP image content block, retained verbatim through storage and dispatch.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TaskImage {
    #[serde(rename = "type")]
    #[cfg_attr(feature = "openapi", schemars(extend("const" = "image")))]
    pub kind: String,
    /// Strict standard base64 decoding to 1 byte through 10 MiB.
    #[cfg_attr(feature = "openapi", schemars(extend("minLength" = 1, "maxLength" = 13981016, "contentEncoding" = "base64")))]
    pub data: String,
    #[serde(rename = "mimeType")]
    #[cfg_attr(feature = "openapi", schemars(extend("enum" = ["image/png", "image/jpeg", "image/gif", "image/webp"])))]
    pub mime_type: String,
}

/// Ordered attachment fingerprint for optimistic ordinary task edits.
pub fn task_images_sha256(images: &[TaskImage]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for image in images {
        hash.update(image.kind.as_bytes());
        hash.update([0]);
        hash.update(image.mime_type.as_bytes());
        hash.update([0]);
        hash.update(Sha256::digest(image.data.as_bytes()));
    }
    hash.finalize().into()
}

/// Hash the exact stored description (presence byte and optional raw digest)
/// followed by the raw ordered attachments digest.
pub fn task_content_sha256(description: Option<&str>, images_digest: &[u8; 32]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update([u8::from(description.is_some())]);
    if let Some(description) = description {
        hash.update(Sha256::digest(description.as_bytes()));
    }
    hash.update(images_digest);
    format!("{:x}", hash.finalize())
}

/// Explicit absolute local files on the backend host; `~/` intentionally uses
/// its HOME. Relative paths are rejected, never resolved against a project/cwd.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TaskImageImportRequest {
    #[cfg_attr(feature = "openapi", schemars(extend("minItems" = 1, "maxItems" = 20)))]
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TaskImageImportResponse {
    #[cfg_attr(feature = "openapi", schemars(extend("minItems" = 1, "maxItems" = 20)))]
    pub images: Vec<TaskImage>,
}

pub fn validate_task_images(images: &[TaskImage]) -> Result<(), ValidationError> {
    if images.len() > MAX_TASK_IMAGES {
        return Err(ValidationError::new(
            "images must contain at most 20 images",
        ));
    }
    let mut total = 0;
    for image in images {
        if image.kind != "image" {
            return Err(ValidationError::new("image type must be image"));
        }
        if !matches!(
            image.mime_type.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ) {
            return Err(ValidationError::new(
                "image mimeType must be image/png, image/jpeg, image/gif, or image/webp",
            ));
        }
        if image.data.len() > MAX_TASK_IMAGE_BYTES.div_ceil(3) * 4 {
            return Err(ValidationError::new(
                "Cannot add image. 10 MiB max per image.",
            ));
        }
        // Stream validation into a sink rather than allocating decoded images.
        // STANDARD rejects whitespace, URL-safe input, missing padding and
        // non-canonical trailing bits; attachment data itself is never rewritten.
        let mut decoder = base64::read::DecoderReader::new(
            image.data.as_bytes(),
            &base64::engine::general_purpose::STANDARD,
        );
        let decoded = std::io::copy(&mut decoder, &mut std::io::sink())
            .map_err(|_| ValidationError::new("image data must be strict standard base64"))?
            as usize;
        if decoded == 0 {
            return Err(ValidationError::new("Cannot add image. Image is empty."));
        }
        if decoded > MAX_TASK_IMAGE_BYTES {
            return Err(ValidationError::new(
                "Cannot add image. 10 MiB max per image.",
            ));
        }
        total += decoded;
        if total > MAX_TASK_IMAGE_TOTAL_BYTES {
            return Err(ValidationError::new(
                "Cannot add image. 32 MiB max memory for image attachments.",
            ));
        }
    }
    Ok(())
}

pub const MAX_TASK_PREREQUISITES: usize = 64;

pub fn validate_prerequisite_ids(ids: &[Uuid]) -> Result<(), ValidationError> {
    if ids.len() > MAX_TASK_PREREQUISITES {
        return Err(ValidationError::new(
            "prerequisite_ids must contain at most 64 task IDs",
        ));
    }
    // The bounded list is small; avoid allocating a set on every normalization.
    for (index, id) in ids.iter().enumerate() {
        if ids[..index].contains(id) {
            return Err(ValidationError::new(
                "prerequisite_ids must contain unique task IDs",
            ));
        }
    }
    Ok(())
}

/// Ordinary routing policy. Omitted values intentionally use FIFO entry and exit.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TaskTriggerMode {
    #[default]
    Fifo,
    FifoEntryConnectionOnlyExit,
    ConnectionOnlyEntryFifoExit,
    ConnectionOnly,
}

impl TaskTriggerMode {
    pub const ALL: [Self; 4] = [
        Self::Fifo,
        Self::FifoEntryConnectionOnlyExit,
        Self::ConnectionOnlyEntryFifoExit,
        Self::ConnectionOnly,
    ];

    pub const fn fifo_entry(self) -> bool {
        matches!(self, Self::Fifo | Self::FifoEntryConnectionOnlyExit)
    }

    pub const fn fifo_exit(self) -> bool {
        matches!(self, Self::Fifo | Self::ConnectionOnlyEntryFifoExit)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Fifo => "FIFO",
            Self::FifoEntryConnectionOnlyExit => "FIFO Entry — Connection-only Exit",
            Self::ConnectionOnlyEntryFifoExit => "Connection-only Entry — FIFO Exit",
            Self::ConnectionOnly => "Connection-only",
        }
    }

    /// Form-preview placement only; never an execution admission rule.
    pub const fn visual_sublane(self) -> usize {
        match self {
            Self::FifoEntryConnectionOnlyExit => 0,
            Self::Fifo | Self::ConnectionOnlyEntryFifoExit => 1,
            Self::ConnectionOnly => 2,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fifo => "fifo",
            Self::FifoEntryConnectionOnlyExit => "fifo_entry_connection_only_exit",
            Self::ConnectionOnlyEntryFifoExit => "connection_only_entry_fifo_exit",
            Self::ConnectionOnly => "connection_only",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "fifo" => Some(Self::Fifo),
            "fifo_entry_connection_only_exit" => Some(Self::FifoEntryConnectionOnlyExit),
            "connection_only_entry_fifo_exit" => Some(Self::ConnectionOnlyEntryFifoExit),
            "connection_only" => Some(Self::ConnectionOnly),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CreateTask {
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Up to 20 images, each at most 10 MiB decoded and at most 32 MiB decoded total.
    /// Omission defaults to []; null is rejected.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("maxItems" = 20)))]
    pub images: Vec<TaskImage>,
    /// Ordinary tasks in this project that must be Done before new admission.
    /// Omission defaults to []; null, duplicates and more than 64 IDs are rejected.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("maxItems" = 64, "uniqueItems" = true)))]
    pub prerequisite_ids: Vec<Uuid>,
    /// Entry/exit policy: fifo (default), fifo_entry_connection_only_exit,
    /// connection_only_entry_fifo_exit, or connection_only.
    /// Null is rejected.
    #[serde(default)]
    pub trigger_mode: TaskTriggerMode,
    /// Exact credential-available selector; explicit selections are never upgraded.
    /// On ordinary task creation, omitted/null inherits an explicitly selected
    /// managed agent's exact model; otherwise it inherits TaskList.default_model:
    /// the latest managed agent-backed task's selector, mapping only openai-codex
    /// gpt-5.6-luna to gpt-6-luna, gpt-5.6-sol/gpt-6-sol to gpt-6.1-sol,
    /// and gpt-5.6-terra/gpt-6-terra to gpt-6.1-terra. All others stay exact.
    /// The first shared-model agent task requires an explicit model; unavailable
    /// defaults fail visibly rather than substituting another model. Human-only tasks are unchanged.
    #[serde(default)]
    pub model: Option<String>,
    /// Durable managed-agent assignment. Omitted/null uses the existing shared
    /// model agent; an explicit ID must belong to this project and match the model.
    #[serde(default)]
    pub agent_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schemars(skip_deserializing))]
    pub space_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schemars(skip_deserializing))]
    pub space_name: Option<String>,
    #[serde(default)]
    pub task_kind: TaskKind,
    #[serde(default)]
    pub task_config: Option<TaskConfig>,
}

impl CreateTask {
    pub fn normalize(mut self) -> Result<Self, ValidationError> {
        self.title = normalized_required(self.title, 200, "title")?;
        self.description = normalized_optional(self.description, 5_000, "description")?;
        validate_task_images(&self.images)?;
        validate_prerequisite_ids(&self.prerequisite_ids)?;
        self.model = normalize_model(self.model)?;
        self.space_id = normalize_space(self.space_id, "space_id")?;
        self.space_name = normalize_space(self.space_name, "space_name")?;
        self.task_config = self.task_config.map(TaskConfig::normalize).transpose()?;
        validate_task_configuration(self.task_kind, self.task_config.as_ref())?;
        Ok(self)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Patch<T> {
    Missing,
    Value(Option<T>),
}

impl<T> Default for Patch<T> {
    fn default() -> Self {
        Self::Missing
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Patch<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::Value(Option::<T>::deserialize(deserializer)?))
    }
}

impl<T: Serialize> Serialize for Patch<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Missing => serializer.serialize_unit(),
            Self::Value(value) => value.serialize(serializer),
        }
    }
}

impl<T> Patch<T> {
    pub const fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
}

// Missing is represented by the containing field's serde(default) and
// skip_serializing_if attributes, not an enum tag or a JSON value.
#[cfg(feature = "openapi")]
impl<T: schemars::JsonSchema> schemars::JsonSchema for Patch<T> {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        format!("Patch_{}", T::schema_name()).into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        format!("{}::Patch<{}>", module_path!(), T::schema_id()).into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        <Option<T> as schemars::JsonSchema>::json_schema(generator)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct UpdateTask {
    pub title: String,
    /// Replacement description; omitted or null clears it.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional lowercase SHA-256 of the original description and ordered attachments.
    /// On a mismatch reject atomically with 409; omission adds no precondition and null is invalid.
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    #[cfg_attr(feature = "openapi", schemars(with = "String", extend("pattern" = "^[0-9a-f]{64}$")))]
    pub expected_content_sha256: Patch<String>,
    /// Omission preserves images; [] clears them; null is rejected.
    /// Up to 20 images, each at most 10 MiB decoded and at most 32 MiB decoded total.
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    #[cfg_attr(feature = "openapi", schemars(with = "Vec<TaskImage>", extend("maxItems" = 20)))]
    pub images: Patch<Vec<TaskImage>>,
    /// Omission preserves prerequisites; [] clears them; null is rejected.
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    #[cfg_attr(feature = "openapi", schemars(with = "Vec<Uuid>", extend("maxItems" = 64, "uniqueItems" = true)))]
    pub prerequisite_ids: Patch<Vec<Uuid>>,
    /// Omission preserves admission policy; null is rejected.
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    #[cfg_attr(feature = "openapi", schemars(with = "TaskTriggerMode"))]
    pub trigger_mode: Patch<TaskTriggerMode>,
    /// Omitted preserves the exact saved selector; explicit values are not upgraded.
    /// New-task preferred-default mapping does not apply to edits.
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    pub model: Patch<String>,
    /// Omitted preserves assignment; null selects the shared model agent.
    /// Explicit IDs must belong to this project and match the resulting model.
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    pub agent_id: Patch<Uuid>,
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    #[cfg_attr(feature = "openapi", schemars(skip_deserializing))]
    pub space_id: Patch<String>,
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    #[cfg_attr(feature = "openapi", schemars(skip_deserializing))]
    pub space_name: Patch<String>,
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    pub task_kind: Patch<TaskKind>,
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    pub task_config: Patch<TaskConfig>,
}

impl UpdateTask {
    pub fn normalize(mut self) -> Result<Self, ValidationError> {
        self.title = normalized_required(self.title, 200, "title")?;
        self.description = normalized_optional(self.description, 5_000, "description")?;
        match &self.expected_content_sha256 {
            Patch::Missing => {}
            Patch::Value(Some(digest)) if digest.len() == 64
                && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) => {}
            _ => return Err(ValidationError::new("expected_content_sha256 must be 64 lowercase hexadecimal digits")),
        }
        match &self.images {
            Patch::Missing => {}
            Patch::Value(Some(images)) => validate_task_images(images)?,
            Patch::Value(None) => return Err(ValidationError::new("images cannot be null")),
        }
        match &self.prerequisite_ids {
            Patch::Missing => {}
            Patch::Value(Some(ids)) => validate_prerequisite_ids(ids)?,
            Patch::Value(None) => {
                return Err(ValidationError::new("prerequisite_ids cannot be null"));
            }
        }
        if matches!(self.trigger_mode, Patch::Value(None)) {
            return Err(ValidationError::new("trigger_mode cannot be null"));
        }
        self.model = normalize_model_patch(self.model)?;
        self.space_id = normalize_space_patch(self.space_id, "space_id")?;
        self.space_name = normalize_space_patch(self.space_name, "space_name")?;
        if matches!(self.task_kind, Patch::Value(None)) {
            return Err(ValidationError::new("task_kind cannot be null"));
        }
        self.task_config = match self.task_config {
            Patch::Missing => Patch::Missing,
            Patch::Value(value) => Patch::Value(value.map(TaskConfig::normalize).transpose()?),
        };
        Ok(self)
    }
}

/// A durable managed identity, distinct from its replaceable native runtime binding.
/// Names never establish ownership. Installed Herdr rejects duplicate live names
/// globally; retained metadata may share a name without merging UUID identities.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ManagedAgent {
    pub id: Uuid,
    pub project_id: Uuid,
    pub name: String,
    pub model: String,
    pub color: String,
    /// Named-agent intent only; project playback and quota gates still apply.
    /// Older persisted agents and historical projections were implicitly permitted.
    #[serde(default)]
    pub paused: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ManagedAgentList {
    pub agents: Vec<ManagedAgent>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CreateManagedAgent {
    /// Trimmed nonblank name, at most 100 characters, without control characters.
    /// Passed to Herdr exactly after validation, without a project prefix or suffix.
    /// A duplicate live native name rejects visibly, never adopting an existing agent.
    pub name: String,
    pub model: String,
    /// Exact lowercase #rrggbb; no implicit color selection or normalization.
    pub color: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct UpdateManagedAgent {
    /// Trimmed nonblank name, at most 100 characters, without control characters.
    pub name: String,
    /// Exact credential-available selector; a live session changes only after native confirmation.
    pub model: String,
    /// Exact lowercase #rrggbb.
    pub color: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ControlManagedAgent {
    /// Permit this agent without changing project playback or other agents.
    pub playing: bool,
}

fn validate_agent_color(color: &str) -> Result<(), ValidationError> {
    if color.len() != 7
        || !color.starts_with('#')
        || !color.as_bytes()[1..]
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
    {
        return Err(ValidationError::new(
            "Agent color must be lowercase #rrggbb.",
        ));
    }
    Ok(())
}

impl CreateManagedAgent {
    pub fn normalize(mut self) -> Result<Self, ValidationError> {
        self.name = normalized_required(self.name, 100, "agent name")?;
        if self.name.chars().any(char::is_control) {
            return Err(ValidationError::new(
                "Agent name cannot contain control characters.",
            ));
        }
        validate_model(&self.model)?;
        validate_agent_color(&self.color)?;
        Ok(self)
    }
}

impl UpdateManagedAgent {
    pub fn normalize(mut self) -> Result<Self, ValidationError> {
        self.name = normalized_required(self.name, 100, "agent name")?;
        if self.name.chars().any(char::is_control) {
            return Err(ValidationError::new(
                "Agent name cannot contain control characters.",
            ));
        }
        validate_model(&self.model)?;
        validate_agent_color(&self.color)?;
        Ok(self)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TaskAgentBinding {
    pub agent_id: String,
    pub tab_id: String,
    pub name: String,
    pub model: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum NativeTaskActivity {
    Working,
    Blocked,
    Idle,
    Offline,
    Archived,
}

/// Read-only checklist evidence from this prompt's explicitly reported OMP journal.
/// Entry IDs identify the native initialization and latest committed full state;
/// they grant no Todo publication, edit, or execution authority.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NativeTaskTodo {
    pub generation_id: String,
    pub source_entry_id: String,
    pub phases: Vec<crate::todos::NativeTodoPhase>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NativeTaskSource {
    pub endpoint: String,
    pub workspace_durable_id: Uuid,
    /// Pane and agent occupancy witnessed together with this observation's session.
    /// Null for legacy or unverified observations; never use pane identity alone for Context.
    #[cfg_attr(feature = "openapi", schemars(extend("readOnly" = true)))]
    pub occupancy_id: Option<Uuid>,
    pub session_id: String,
    pub prompt_id: String,
    pub session_file: String,
    pub agent_id: String,
    pub tab_id: String,
    /// Native runtime label, not a second managed roster identity. Clients display
    /// a named owner only from the current hierarchy's managed_agent_id;
    /// a retained task/pane binding never establishes current ownership.
    pub agent_name: String,
    /// Required response boolean: deleted owners leave the roster, not task/session history.
    /// Legacy persisted omission defaults to false. Current reads use tombstones scoped
    /// by endpoint, durable workspace, pane, tab and session_file; journal reuse is distinct.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub agent_deleted: bool,
    pub activity: NativeTaskActivity,
    pub diagnostic: Option<String>,
    /// Missing in older saves means no journal checklist evidence was captured.
    #[serde(default)]
    pub todo: Option<NativeTaskTodo>,
    /// True only for a persisted user steering message, not a new queued task.
    /// Legacy saves without captured classification intentionally deserialize as false.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(required))]
    pub steering: bool,
    /// Native entry ID of the preceding non-steering prompt on this ancestry.
    /// This is not a Trackr task ID and may identify an excluded managed prompt.
    /// Legacy saves and steering without an observed parent use null.
    #[serde(default)]
    pub parent_prompt_id: Option<String>,
}

/// Observed execution evidence, never an execution limit or resume authority.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct LoopProgress {
    /// Current admitted 1-based loop iteration, independent of specialist/subtask count.
    #[cfg_attr(feature = "openapi", schemars(range(min = 1)))]
    pub iteration: u16,
    /// Milliseconds counted by the loop deadline, excluding only existing usage waits.
    pub elapsed_ms: u64,
    /// Portion of elapsed_ms since admission of this iteration; null in older evidence.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(required, extend("readOnly" = true, "type" = ["integer", "null"])))]
    pub iteration_elapsed_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Running,
    Completed,
    Failed,
    Aborted,
    Unknown,
}

impl SubagentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TaskSubagent {
    /// OMP's allocated child ID, not necessarily the requested name.
    pub id: String,
    pub agent: String,
    pub task: String,
    pub status: SubagentStatus,
    /// Observed terminal output/error, at most 16 KiB UTF-8 without splitting a scalar.
    #[serde(deserialize_with = "Option::deserialize")]
    #[cfg_attr(feature = "openapi", schemars(required, extend("type" = ["string", "null"])))]
    pub result: Option<String>,
}

impl TaskSubagent {
    pub(crate) fn valid_evidence(&self) -> bool {
        !self.id.is_empty() && self.id.len() <= 1024 && !self.agent.is_empty() && self.agent.len() <= 1024
            && self.task.len() <= 32 * 1024 && self.result.as_ref().is_none_or(|s| s.len() <= 16 * 1024)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Task {
    pub id: Uuid,
    #[serde(default = "default_project_id")]
    pub project_id: Uuid,
    /// Native observations use "OMP Prompt - Nov 4, 14:32" (ASCII hyphen), or
    /// "OMP Steering - Nov 4, 14:32" for steering, formatted from persisted native
    /// prompt creation time in the backend's local timezone at projection:
    /// English short month, unpadded day and 24-hour HH:MM.
    /// Missing/invalid timestamps retain the corresponding prefix and use
    /// "time unavailable", never now.
    /// Save/import preserves formatted titles; live observations refresh legacy labels.
    /// Managed tasks keep authored titles.
    pub title: String,
    /// Native observations retain verbatim persisted prompt text, without generated labels
    /// or attachment annotations. Text blocks concatenate in source order.
    pub description: Option<String>,
    /// Missing in legacy saved records means no captured image attachments.
    /// Up to 20 images, each at most 10 MiB decoded and at most 32 MiB decoded total.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("maxItems" = 20)))]
    pub images: Vec<TaskImage>,
    /// Authored ordinary-task prerequisites. Legacy records default to [].
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("maxItems" = 64, "uniqueItems" = true)))]
    pub prerequisite_ids: Vec<Uuid>,
    /// Authored ordinary admission policy. Legacy records intentionally default to fifo.
    #[serde(default)]
    pub trigger_mode: TaskTriggerMode,
    /// Current unresolved prerequisites, derived from persisted Done statuses.
    /// Already Running or Done tasks are not retroactively blocked.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("readOnly" = true, "maxItems" = 64, "uniqueItems" = true)))]
    pub blocked_by: Vec<Uuid>,
    pub model: Option<String>,
    #[serde(default)]
    pub agent_id: Option<Uuid>,
    /// Current owner metadata, or archived paused metadata for a deleted owner.
    /// Retained assignment is historical evidence, not admission or native authority.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("readOnly" = true)))]
    pub assigned_agent: Option<ManagedAgent>,
    pub space_id: Option<String>,
    pub space_name: Option<String>,
    pub task_kind: TaskKind,
    pub task_config: Option<TaskConfig>,
    #[serde(default)]
    pub subtasks: Vec<String>,
    /// Native child evidence for this root and execution attempt. Omitted legacy
    /// fields mean no observations; requested names alone never create rows.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(required, extend("readOnly" = true)))]
    pub subagents: Vec<TaskSubagent>,
    /// Live Agentic Loop evidence in task-list snapshots; persisted at iteration
    /// admission and final outcome. Terminal/restart snapshots remain frozen.
    /// Null for unstarted loops, unobserved legacy history, and non-loop/native tasks.
    /// Imported evidence is historical only; fresh execution resets it.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("readOnly" = true)))]
    pub loop_progress: Option<LoopProgress>,
    /// Wall time of the latest managed non-loop admission, including waits. A
    /// native prompt instead reports its span to the latest observed assistant
    /// entry on its branch. Null for loops (see loop_progress), no observation,
    /// or a managed interval interrupted without a known end. Never a run lease.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(required, extend("readOnly" = true, "type" = ["integer", "null"])))]
    pub elapsed_ms: Option<u64>,
    pub status: Status,
    pub execution_state: ExecutionState,
    /// Read-only live model/tool activity, never durable execution or permission authority.
    /// Running includes in-flight work draining after Pause. Paused means held at a
    /// boundary with no in-flight work; Waiting means no current work and no hold.
    /// Null (including an omitted field from an older backend) means unavailable
    /// live evidence, not proof of idleness. Saves/imports never revive this evidence.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("readOnly" = true)))]
    pub execution_activity: Option<TaskExecutionActivity>,
    pub execution_error: Option<String>,
    pub execution_output: Option<String>,
    #[serde(default)]
    pub context_spaces: Vec<ContextSpaceReference>,
    #[serde(default)]
    pub agent_binding: Option<TaskAgentBinding>,
    /// Internal admission authority captured only by a successful ordinary-task claim.
    /// Generic reads, API payloads, saves and synthetic operations never grant it.
    #[serde(skip)]
    pub execution_attempt: Option<Uuid>,
    /// Connection operations and explicitly separate recovery follow-ups use a
    /// task-local conversation. Named assignment still governs the physical child.
    #[serde(skip)]
    pub isolated_agent: bool,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("readOnly" = true)))]
    pub native_source: Option<NativeTaskSource>,
}

impl Task {
    pub(crate) fn supports_goal_report(&self) -> bool {
        self.native_source.is_none() && self.task_kind == TaskKind::Standard
            && matches!(self.task_config, None | Some(TaskConfig::Subagents { .. }))
    }

    pub(crate) fn owns_agent(&self) -> bool {
        self.native_source.is_none() && self.task_kind.owns_agent()
    }

    /// Full selectors and task-local context IDs are encoded without lossy shortening.
    pub(crate) fn agent_slot(&self) -> String {
        Self::slot_key(
            self.agent_id,
            self.model.as_deref(),
            (self.isolated_agent || !self.context_spaces.is_empty()).then_some(self.id),
        )
    }

    pub(crate) fn slot_key(owner: Option<Uuid>, model: Option<&str>, local: Option<Uuid>) -> String {
        match (owner, local) {
            (Some(agent), Some(task)) => format!("agent:{agent}:task:{task}"),
            (Some(agent), None) => format!("agent:{agent}"),
            (None, _) => serde_json::to_string(&(model, local)).expect("agent slot serializes"),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AfkTaskDeletion {
    pub task: Task,
    pub position: u64,
    pub deleted_at_ms: i64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum TaskStatusResult {
    Task(Task),
    Deleted { deleted: AfkTaskDeletion },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TaskList {
    /// Persisted mixed chronological order of managed tasks and read-only native observations.
    /// New ordinary native prompts follow completed/history observations and precede unfinished
    /// managed work, preserving older observed prompt order. Steering follows its observed or
    /// corroborated managed parent and earlier steering for that parent, never managed queue work.
    /// UI task numbers are 1-based within each resolved agent's FIFO order across statuses,
    /// including native observations and connection-only tasks; ownerless tasks form a
    /// separate sequence. Repeated display numbers across agents are not identifiers.
    /// API identity and reorder requests always use UUIDs and this complete list.
    pub tasks: Vec<Task>,
    /// Durable managed roster, including agents without a live native runtime.
    #[serde(default)]
    pub managed_agents: Vec<ManagedAgent>,
    pub ordering_version: u64,
    pub afk_deletions: Vec<AfkTaskDeletion>,
    /// New-task default from the latest existing managed agent-backed task, independent
    /// of queue order. Only openai-codex gpt-5.6-luna -> gpt-6-luna,
    /// gpt-5.6-sol/gpt-6-sol -> gpt-6.1-sol, and
    /// gpt-5.6-terra/gpt-6-terra -> gpt-6.1-terra are mapped.
    /// Null before the first explicit selection. Unavailable preferences remain
    /// visible; saved tasks, explicit inputs, edits and duplicates are never retargeted.
    #[serde(default)]
    pub default_model: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CleanupCompletedResponse {
    /// IDs removed in their persisted mixed board order.
    pub deleted_ids: Vec<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ReorderTasks {
    /// Ordering version from the same TaskList snapshot used to construct task_ids.
    pub expected_version: u64,
    /// Every Task ID exactly once. Native observations retain their current absolute indices;
    /// managed IDs may reorder only within the remaining managed slots.
    #[cfg_attr(feature = "openapi", schemars(extend("uniqueItems" = true)))]
    pub task_ids: Vec<Uuid>,
    /// Omit for a pure reorder. Otherwise change only this inactive managed task's owner,
    /// exact model and position; all other managed IDs must retain their relative order.
    #[serde(default, deserialize_with = "deserialize_lane_move", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schemars(with = "TaskLaneMove"))]
    pub lane_move: Option<TaskLaneMove>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TaskLaneMove {
    pub task_id: Uuid,
    /// Source owner from the dragged task snapshot. Explicit null means unassigned.
    #[serde(deserialize_with = "Option::deserialize")]
    #[cfg_attr(feature = "openapi", schemars(required, extend("type" = ["string", "null"])))]
    pub expected_agent_id: Option<Uuid>,
    /// A different named managed agent in the same project.
    pub agent_id: Uuid,
    /// Exact credential-available selector of the destination agent.
    pub model: String,
}

fn deserialize_lane_move<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<TaskLaneMove>, D::Error> {
    // Serde's derived struct visitor also accepts positional arrays. This
    // is an explicitly keyed compare-and-set, never positional input.
    struct Object;
    impl<'de> serde::de::Visitor<'de> for Object {
        type Value = Option<TaskLaneMove>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a lane_move object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            TaskLaneMove::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Some)
        }
    }
    deserializer.deserialize_map(Object)
}

pub const MAX_CONTEXT_TEXT_BYTES: usize = 262_144;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ContextSpaceReference {
    pub id: Uuid,
    pub ordinal: u64,
    pub numeral: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ContextSpace {
    pub id: Uuid,
    pub ordinal: u64,
    pub numeral: String,
    pub name: String,
    pub file_path: String,
    pub text: String,
    pub file_sha256: String,
    pub revision: u64,
}

impl ContextSpace {
    pub fn reference(&self) -> ContextSpaceReference {
        ContextSpaceReference {
            id: self.id,
            ordinal: self.ordinal,
            numeral: self.numeral.clone(),
            name: self.name.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ContextSpaceList {
    pub context_spaces: Vec<ContextSpace>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct TaskContextSpaceList {
    pub context_spaces: Vec<ContextSpaceReference>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CreateContextSpace {
    pub name: String,
    pub file_path: String,
    #[serde(default)]
    pub text: Option<String>,
}

impl CreateContextSpace {
    pub fn normalize(mut self) -> Result<Self, ValidationError> {
        self.name = normalized_required(self.name, 200, "context space name")?;
        self.file_path = normalized_context_file_path(self.file_path)?;
        self.text = self.text.map(normalized_context_text).transpose()?;
        Ok(self)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct UpdateContextSpace {
    pub name: String,
    pub file_path: String,
    #[serde(default)]
    pub text: Option<String>,
    pub expected_revision: u64,
}

impl UpdateContextSpace {
    pub fn normalize(mut self) -> Result<Self, ValidationError> {
        self.name = normalized_required(self.name, 200, "context space name")?;
        self.file_path = normalized_context_file_path(self.file_path)?;
        self.text = self.text.map(normalized_context_text).transpose()?;
        if self.expected_revision == 0 {
            return Err(ValidationError::new("expected_revision must be at least 1"));
        }
        Ok(self)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AssignContextSpace {
    pub context_space_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateTaskList {
    /// Workspace goals verbatim. Blank requests inference from the current task graph.
    #[schemars(length(max = 10000))]
    pub goals: String,
    /// Revision read from the same workspace's goals before opening the editor.
    pub expected_goals_revision: u64,
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(skip_deserializing)]
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(skip_deserializing)]
    pub space_name: Option<String>,
    #[serde(default)]
    pub usage_policy: UsagePolicy,
    #[serde(default)]
    pub task_type_preferences: TaskTypePreferences,
    #[serde(default)]
    pub ask_user_target: Option<DialogTarget>,
}

impl CreateTaskList {
    pub fn normalize(mut self) -> Result<Self, ValidationError> {
        validate_project_goals(&self.goals)?;
        self.model = normalize_model(Some(self.model))?
            .ok_or_else(|| ValidationError::new("model is required"))?;
        self.task_type_preferences = self.task_type_preferences.normalize()?;
        self.ask_user_target = self
            .ask_user_target
            .map(DialogTarget::normalize)
            .transpose()?;
        if self.task_type_preferences.ask_user != 1 && self.ask_user_target.is_none() {
            return Err(ValidationError::new(
                "ask_user_target is required unless Ask User is disabled",
            ));
        }
        if self.task_type_preferences.ask_user == 1 {
            self.ask_user_target = None;
        }
        Ok(self)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct SetStatus {
    pub status: Status,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum HumanOutcome {
    Finished,
    CannotComplete,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AskUserOption {
    pub label: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AskUserQuestion {
    pub id: String,
    pub question: String,
    pub options: Vec<AskUserOption>,
    pub multi: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AskUserPrompt {
    pub prompt_id: String,
    pub intent: String,
    pub questions: Vec<AskUserQuestion>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AskUserMessage {
    pub role: String,
    pub content: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct QueueControl {
    pub playing: bool,
}

/// Backend-wide human availability. Existing installations migrate explicitly to Active.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum UserMode {
    #[default]
    Active,
    Afk,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct UserPresence {
    pub mode: UserMode,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct QueueIdleWait {
    pub task_id: Uuid,
    pub owner_id: Option<Uuid>,
    pub stage: String,
    pub since_ms: u64,
    pub next_readback: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct QueueState {
    pub playing: bool,
    pub user_presence: UserPresence,
    /// Durable backend-wide admission hold, independent of playback and active turns.
    pub maintenance: crate::maintenance::MaintenanceState,
    pub active_task_ids: Vec<Uuid>,
    /// Queue diagnostic. An outstanding completion takes precedence over a
    /// recovered persistence error; recovery does not resume playback.
    pub error: Option<String>,
    /// Observed ordinary admission wait; omitted when paused, working, or empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_wait: Option<QueueIdleWait>,
    #[serde(default)]
    pub ask_user_prompt: Option<AskUserPrompt>,
    /// Observed conversation for the active interaction, never optimistic local echoes.
    #[serde(default)]
    pub ask_user_messages: Vec<AskUserMessage>,
    /// Live automatic connection progress, not an error or retained conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_user_status: Option<String>,
    /// Backend-wide quota availability; `playing` remains the user's playback intent.
    pub usage: crate::usage::UsageStatus,
}
/// Public authoring rejects redundant execution authority. Persistence deserialization
/// deliberately retains these historical fields, so imported evidence is not rewritten.
pub fn validate_authoring_scope(
    type_name: &str,
    value: &serde_json::Value,
) -> Result<(), ValidationError> {
    fn task(value: &serde_json::Value) -> Result<(), ValidationError> {
        if value.get("space_id").is_some() || value.get("space_name").is_some() {
            return Err(ValidationError::new(
                "Workspace is inherited from the project; task workspace fields are not writable",
            ));
        }
        Ok(())
    }
    match type_name.rsplit("::").next().unwrap_or(type_name) {
        "ReorderTasks" if !value.is_object() => Err(ValidationError::new("order must be an object")),
        "UpdateProjectGoals" if !value.is_object() => Err(ValidationError::new("goals update must be an object")),
        "CreateTaskList" if !value.is_object() => Err(ValidationError::new("task list request must be an object")),
        "SubmitCompletionCandidate" if !value.is_object() => Err(ValidationError::new("completion candidate must be an object")),
        "CreateTask" | "UpdateTask" | "CreateTaskList" => task(value),
        "Configuration" => {
            if value.get("space_id").is_some() {
                Err(ValidationError::new(
                    "Connection workspace is inherited from the project and is not writable",
                ))
            } else {
                Ok(())
            }
        }
        "SaveBody" | "GenerationInput" => {
            validate_authoring_scope("Configuration", &value["configuration"])
        }
        _ => Ok(()),
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct Project {
    pub id: Uuid,
    pub name: String,
    pub workspace_binding: WorkspaceBinding,
    /// Independent ordinary-task admissions; one intentionally preserves serial execution.
    #[serde(default = "default_max_parallel_tasks")]
    #[cfg_attr(feature = "openapi", schemars(required, range(min = 1, max = 16)))]
    pub max_parallel_tasks: u16,
    /// Managed roster capacity, independent of ordinary-task concurrency.
    #[serde(default = "default_max_agents")]
    #[cfg_attr(feature = "openapi", schemars(required, range(min = 1, max = 65535)))]
    pub max_agents: u16,
}

pub const MAX_PROJECT_GOALS_CHARS: usize = 10_000;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ProjectGoals {
    #[cfg_attr(feature = "openapi", schemars(length(max = 10000)))]
    pub goals: String,
    pub revision: u64,
}

/// A decision concerns only the goals text at this revision in the addressed workspace.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceGoalReview {
    pub revision: u64,
    pub decision_required: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompletionCheckStatus {
    Unconfigured,
    AwaitingCandidate,
    Pending,
    Passed,
    Failed,
    Inconclusive,
    Stale,
}

impl std::fmt::Display for CompletionCheckStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unconfigured => "unconfigured",
            Self::AwaitingCandidate => "awaiting_candidate",
            Self::Pending => "pending",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Inconclusive => "inconclusive",
            Self::Stale => "stale",
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompletionCheckState {
    pub project_id: Uuid,
    pub goals_revision: u64,
    #[schemars(required, extend("type" = ["string", "null"]))]
    pub checker_id: Option<String>,
    #[schemars(required, extend("type" = ["string", "null"]))]
    pub criteria: Option<String>,
    #[schemars(required, extend("type" = ["string", "null"], "pattern" = "^[0-9a-f]{64}$"))]
    pub candidate_sha256: Option<String>,
    pub status: CompletionCheckStatus,
    #[schemars(required, extend("type" = ["string", "null"]))]
    pub findings: Option<String>,
}

pub(crate) fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn check_digest<E: serde::de::Error>(s: String) -> Result<String, E> {
    if is_sha256(&s) { Ok(s) } else { Err(E::custom("expected 64 lowercase hexadecimal digits")) }
}

fn digest<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    check_digest(String::deserialize(d)?)
}

fn nullable_digest<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(d)?.map(check_digest).transpose()
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubmitCompletionCandidate {
    pub expected_goals_revision: u64,
    #[serde(deserialize_with = "nullable_digest")]
    #[schemars(required, extend("type" = ["string", "null"], "pattern" = "^[0-9a-f]{64}$"))]
    pub expected_candidate_sha256: Option<String>,
    #[serde(deserialize_with = "digest")]
    #[schemars(extend("pattern" = "^[0-9a-f]{64}$"))]
    pub candidate_sha256: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct UpdateProjectGoals {
    #[cfg_attr(feature = "openapi", schemars(length(max = 10000)))]
    pub goals: String,
    pub expected_revision: u64,
}

pub fn validate_project_goals(goals: &str) -> Result<(), ValidationError> {
    if goals.chars().nth(MAX_PROJECT_GOALS_CHARS).is_some() {
        return Err(ValidationError::new("Workspace goals must be at most 10000 Unicode scalar values."));
    }
    Ok(())
}

pub const fn default_max_parallel_tasks() -> u16 {
    1
}

pub const fn default_max_agents() -> u16 {
    16
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ProjectAgentLimit {
    #[cfg_attr(feature = "openapi", schemars(range(min = 1, max = 65535)))]
    pub max_agents: u16,
}

impl ProjectAgentLimit {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.max_agents == 0 {
            return Err(ValidationError::new(
                "max_agents must be an integer from 1 to 65535",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ProjectParallelism {
    #[cfg_attr(feature = "openapi", schemars(range(min = 1, max = 16)))]
    pub max_parallel_tasks: u16,
}

impl ProjectParallelism {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if !(1..=16).contains(&self.max_parallel_tasks) {
            return Err(ValidationError::new(
                "max_parallel_tasks must be an integer from 1 to 16",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ProjectList {
    pub projects: Vec<Project>,
    pub selected_project_id: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ProjectChanges {
    pub revision: Uuid,
    pub listing: ProjectList,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ProjectChangesQuery {
    pub after: Option<Uuid>,
}

/// Compatibility assertion for workspace creation; never a source selector or endpoint.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum NativeSourceChoice {
    Legacy,
    PrivateEditor,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CreateProjectQuery {
    /// Omit for normal creation. An explicit source must match the installation policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_source: Option<NativeSourceChoice>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ProjectNativeSourceQuery {
    pub project_id: Uuid,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum ProjectSourceKind {
    Legacy,
    PrivateEditor,
    Single,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum ProjectEditorCapability {
    NotInstrumented,
    RequiresLiveAttestation,
}

/// Display information only; access always requires live owner/terminal attestation.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct ProjectNativeSource {
    pub source: ProjectSourceKind,
    pub editor: ProjectEditorCapability,
    /// Historical wire name: the installation is configured to create on Editable.
    /// This does not report availability, grant editing, or enable a source picker.
    pub private_creation_enabled: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CreateProject {
    /// Omitted or null allocates the next available `Workspace N` name.
    pub name: Option<String>,
    pub operation_id: Uuid,
}

impl CreateProject {
    pub fn normalize(mut self) -> Result<Self, ValidationError> {
        self.name = self
            .name
            .map(|name| normalized_required(name, 100, "workspace name"))
            .transpose()?;
        Ok(self)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct UpdateProject {
    pub name: String,
    pub expected_binding_revision: u64,
    pub operation_id: Uuid,
}

impl UpdateProject {
    pub fn normalize(mut self) -> Result<Self, ValidationError> {
        self.name = normalized_required(self.name, 100, "project name")?;
        Ok(self)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct SelectProject {
    pub project_id: Uuid,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub enum WorkspaceBindingStatus {
    #[default]
    Unbound,
    Ready,
    Disconnected,
    Missing,
    Conflict,
    Uncertain,
    ReconnectRequired,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct WorkspaceOperation {
    pub operation_id: Uuid,
    pub kind: String,
    pub state: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct WorkspaceBinding {
    pub status: WorkspaceBindingStatus,
    pub revision: u64,
    pub endpoint: Option<String>,
    pub server_incarnation: Option<String>,
    pub workspace_id: Option<String>,
    /// Native persisted identity; unlike the public workspace ID, never reused.
    #[serde(default)]
    pub durable_id: Option<Uuid>,
    pub cwd: Option<String>,
    pub observed_name: Option<String>,
    pub error: Option<String>,
    pub candidates: Vec<String>,
    pub operation: Option<WorkspaceOperation>,
}

pub fn validate_project_cwd(cwd: &str) -> Result<(), ValidationError> {
    let path = std::path::Path::new(cwd);
    if !path.is_absolute() || cwd.contains('\0') || !path.is_dir() {
        return Err(ValidationError::new(
            "cwd must be an existing absolute directory",
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AvailableSpace {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    pub server_incarnation: String,
    /// Persisted identity from this native snapshot, for server-side enrollment checks.
    #[serde(skip)]
    #[cfg_attr(feature = "openapi", schemars(skip))]
    pub native_durable_id: Option<Uuid>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct SpaceList {
    pub spaces: Vec<AvailableSpace>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AvailableTab {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AvailablePane {
    pub id: String,
    pub workspace_id: String,
    pub tab_id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct AvailableAgent {
    pub id: String,
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
    pub name: String,
    /// Exact live managed runtime owner, including idle agents with no assigned tasks.
    /// Null for native agents not owned by this Trackr backend; never grants adoption.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("readOnly" = true)))]
    pub managed_agent_id: Option<Uuid>,
    /// Whether this exact live identity is eligible for direct guarded native rename.
    /// False without a verified companion occupancy identity, or for managed,
    /// shared, quarantined or historical identities. Not deletion eligibility:
    /// force deletion queue-resolves exact owned managed/shared slots.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("readOnly" = true)))]
    pub native_mutable: bool,
    /// Native Context picker membership: this exact occupation has a registered
    /// Trackr native Context owner in its bound project. Named managed owners
    /// use their separate roster policy. Never an inspection or edit grant.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schemars(extend("readOnly" = true)))]
    pub context_eligible: bool,
    /// Exact live Herdr occupancy UUID from the pane and agent records, or null
    /// when it cannot be verified. Retain this value from the selected row.
    #[cfg_attr(feature = "openapi", schemars(extend("readOnly" = true)))]
    pub occupancy_id: Option<Uuid>,
    /// Backend-only native provenance for ownership guards, including moved or
    /// externally renamed managed/shared roots. Never sent to clients.
    #[serde(skip)]
    #[cfg_attr(feature = "openapi", schemars(skip))]
    pub native_session_file: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct HerdrHierarchy {
    /// Exact live agent pane selected in the authoritative native session.
    pub focused_agent_id: Option<String>,
    pub workspaces: Vec<AvailableSpace>,
    pub tabs: Vec<AvailableTab>,
    pub panes: Vec<AvailablePane>,
    /// Live agents, including idle agents without tasks; task observations are not the roster.
    pub agents: Vec<AvailableAgent>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CreateTab {
    pub workspace_id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct CreateAgent {
    pub pane_id: String,
    pub name: String,
    pub model: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct NativeAgentTarget {
    pub workspace_id: String,
    pub tab_id: String,
    pub expected_name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct FocusNativeAgent {
    pub workspace_id: String,
    pub tab_id: String,
    pub expected_name: String,
    /// Occupancy UUID from the originally selected hierarchy row, not a new lookup.
    pub expected_occupancy_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct UpdateNativeAgent {
    pub workspace_id: String,
    pub tab_id: String,
    pub expected_name: String,
    /// Occupancy UUID from the originally selected hierarchy row, not a new lookup.
    pub expected_occupancy_id: Uuid,
    pub name: String,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ValidationError {
    message: String,
}

impl ValidationError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

fn normalized_required(
    value: String,
    maximum: usize,
    field: &str,
) -> Result<String, ValidationError> {
    let value = trimmed(value);
    if value.is_empty() || value.chars().nth(maximum).is_some() {
        return Err(ValidationError::new(format!(
            "{field} must contain 1..={maximum} characters"
        )));
    }
    Ok(value)
}

fn normalized_optional(
    value: Option<String>,
    maximum: usize,
    field: &str,
) -> Result<Option<String>, ValidationError> {
    match value {
        Some(value) => {
            let value = trimmed(value);
            if value.is_empty() {
                Ok(None)
            } else if value.chars().nth(maximum).is_some() {
                Err(ValidationError::new(format!(
                    "{field} must contain at most {maximum} characters"
                )))
            } else {
                Ok(Some(value))
            }
        }
        None => Ok(None),
    }
}

fn normalized_context_file_path(value: String) -> Result<String, ValidationError> {
    if value.is_empty() || value.len() > 4_096 || value.contains('\0') {
        return Err(ValidationError::new(
            "context file_path must be nonempty, NUL-free, and at most 4096 bytes",
        ));
    }
    let path = Path::new(&value);
    if !path.is_absolute()
        || path.file_name().is_none()
        || path
            .components()
            .any(|component| !matches!(component, Component::RootDir | Component::Normal(_)))
    {
        return Err(ValidationError::new(
            "context file_path must be an absolute normal file path",
        ));
    }
    Ok(value)
}

fn normalized_context_text(value: String) -> Result<String, ValidationError> {
    if value.len() > MAX_CONTEXT_TEXT_BYTES || value.contains('\0') {
        return Err(ValidationError::new(format!(
            "context text must be NUL-free and at most {MAX_CONTEXT_TEXT_BYTES} bytes"
        )));
    }
    Ok(value)
}

pub(crate) fn validate_model(model: &str) -> Result<(), ValidationError> {
    let valid_parts = model
        .split_once('/')
        .is_some_and(|(provider, model_id)| !provider.is_empty() && !model_id.is_empty());
    if !valid_parts || model.chars().any(char::is_whitespace) {
        return Err(ValidationError::new("model must be provider/model-id"));
    }
    Ok(())
}

fn normalize_model(value: Option<String>) -> Result<Option<String>, ValidationError> {
    if let Some(model) = &value {
        validate_model(model)?;
    }
    Ok(value)
}

fn normalize_model_patch(value: Patch<String>) -> Result<Patch<String>, ValidationError> {
    match value {
        Patch::Missing => Ok(Patch::Missing),
        Patch::Value(value) => normalize_model(value).map(Patch::Value),
    }
}

fn normalize_space_patch(
    value: Patch<String>,
    field: &str,
) -> Result<Patch<String>, ValidationError> {
    match value {
        Patch::Missing => Ok(Patch::Missing),
        Patch::Value(value) => normalize_space(value, field).map(Patch::Value),
    }
}

fn normalize_space(value: Option<String>, field: &str) -> Result<Option<String>, ValidationError> {
    match value {
        Some(value) => normalized_required(value, 100, field).map(Some),
        None => Ok(None),
    }
}

fn trimmed(mut value: String) -> String {
    value.truncate(value.trim_end().len());
    let leading = value.len() - value.trim_start().len();
    if leading != 0 {
        value.drain(..leading);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn goal_report_requires_explicit_safety_and_bounded_nonblank_utf8_evidence() {
        let mut value = serde_json::json!({
            "outcome": "needs_input", "reason": "  missing choice ", "evidence": "checked choices",
            "replay_safe": false
        });
        let report: GoalReport = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(report.reason, "missing choice");
        assert_eq!(report.outcome, GoalOutcome::NeedsInput);
        for (field, invalid) in [
            ("outcome", serde_json::json!("complete")), ("reason", serde_json::json!("  ")),
            ("evidence", serde_json::json!("é".repeat(2501))), ("reason", serde_json::json!("é".repeat(251))),
            ("replay_safe", serde_json::json!("false")), ("additional", serde_json::json!(true)),
        ] {
            let mut malformed = value.clone();
            malformed[field] = invalid;
            assert!(serde_json::from_value::<GoalReport>(malformed).is_err());
        }
        value.as_object_mut().unwrap().remove("replay_safe");
        assert!(serde_json::from_value::<GoalReport>(value).is_err());
    }

    #[test]
    fn lane_move_distinguishes_an_omitted_move_from_an_explicit_unassigned_source() {
        let id = Uuid::new_v4();
        let order = serde_json::json!({"expected_version":5,"task_ids":[id]});
        let plain: ReorderTasks = serde_json::from_value(order.clone()).unwrap();
        assert!(plain.lane_move.is_none());
        assert_eq!(serde_json::to_value(plain).unwrap(), order);
        let mut request = order;
        request["lane_move"] = serde_json::json!({
            "task_id":id, "expected_agent_id":null, "agent_id":Uuid::new_v4(), "model":"provider/model"
        });
        let moved: ReorderTasks = serde_json::from_value(request.clone()).unwrap();
        assert_eq!(moved.lane_move.as_ref().unwrap().expected_agent_id, None);
        assert_eq!(serde_json::to_value(moved).unwrap(), request);
        for key in ["task_id", "expected_agent_id", "agent_id", "model"] {
            let mut missing = request.clone();
            missing["lane_move"].as_object_mut().unwrap().remove(key);
            assert!(serde_json::from_value::<ReorderTasks>(missing).is_err());
        }
        request["lane_move"]["title"] = "No content edits".into();
        assert!(serde_json::from_value::<ReorderTasks>(request.clone()).is_err());
        request["lane_move"] = serde_json::json!([id,null,Uuid::new_v4(),"provider/model"]);
        assert!(serde_json::from_value::<ReorderTasks>(request.clone()).is_err());
        request["lane_move"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<ReorderTasks>(request).is_err());
    }

    #[test]
    fn project_parallelism_requires_a_bounded_explicit_integer() {
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"max_parallel_tasks":null}),
            serde_json::json!({"max_parallel_tasks":"2"}),
            serde_json::json!({"max_parallel_tasks":2.0}),
            serde_json::json!({"max_parallel_tasks":true}),
            serde_json::json!({"max_parallel_tasks":-1}),
            serde_json::json!({"max_parallel_tasks":65536}),
            serde_json::json!({"max_parallel_tasks":2,"playing":true}),
        ] {
            assert!(serde_json::from_value::<ProjectParallelism>(invalid).is_err());
        }
        for max_parallel_tasks in [0, 17] {
            assert!(
                ProjectParallelism { max_parallel_tasks }
                    .validate()
                    .is_err()
            );
        }
        for max_parallel_tasks in [1, 16] {
            let control: ProjectParallelism = serde_json::from_value(
                serde_json::json!({"max_parallel_tasks":max_parallel_tasks}),
            )
            .unwrap();
            control.validate().unwrap();
        }
    }

    #[test]
    fn named_agent_control_requires_explicit_boolean_and_cannot_edit_metadata() {
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"playing":null}),
            serde_json::json!({"playing":"false"}),
            serde_json::json!({"playing":0}),
            serde_json::json!({"playing":false,"name":"Changed"}),
            serde_json::json!({"playing":true,"paused":false}),
        ] {
            assert!(serde_json::from_value::<ControlManagedAgent>(invalid).is_err());
        }
        assert_eq!(
            serde_json::from_value::<ControlManagedAgent>(serde_json::json!({"playing":false}))
                .unwrap(),
            ControlManagedAgent { playing: false }
        );
        assert!(
            serde_json::from_value::<UpdateManagedAgent>(serde_json::json!({
                "name":"Renamed","color":"#123abc","model":"provider/model","paused":false
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<CreateManagedAgent>(serde_json::json!({
                "name":"New","color":"#123abc","model":"provider/model","paused":true
            }))
            .is_err()
        );
        for invalid in [
            serde_json::json!({"name":"Renamed","color":"#123abc"}),
            serde_json::json!({"name":"Renamed","color":"#123abc","model":null}),
        ] {
            assert!(serde_json::from_value::<UpdateManagedAgent>(invalid).is_err());
        }
        for model in [" provider/model", "provider/model ", "model", "provider/"] {
            assert!(
                UpdateManagedAgent {
                    name: "Owner".into(),
                    color: "#123abc".into(),
                    model: model.into()
                }
                .normalize()
                .is_err()
            );
        }
    }

    fn image(bytes: &[u8]) -> TaskImage {
        TaskImage {
            kind: "image".into(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
            mime_type: "image/png".into(),
        }
    }

    #[test]
    fn images_reject_invalid_type_mime_and_noncanonical_base64() {
        let valid = image(&[1]);
        validate_task_images(std::slice::from_ref(&valid)).unwrap();
        for data in ["", "AQ", "AQ==\n", "AR==", "AQ==AAAA", "_w=="] {
            let invalid = TaskImage {
                data: data.into(),
                ..valid.clone()
            };
            assert!(validate_task_images(&[invalid]).is_err(), "{data:?}");
        }
        let mut invalid = valid.clone();
        invalid.kind = "text".into();
        assert!(validate_task_images(&[invalid]).is_err());
        let mut invalid = valid;
        invalid.mime_type = "image/svg+xml".into();
        assert!(validate_task_images(&[invalid]).is_err());
    }

    #[test]
    fn image_limits_count_decoded_bytes_per_image_and_across_the_request() {
        let mut images = vec![image(&[1]); MAX_TASK_IMAGES];
        validate_task_images(&images).unwrap();
        images.push(image(&[1]));
        assert!(validate_task_images(&images).is_err());

        let largest = image(&vec![0; MAX_TASK_IMAGE_BYTES]);
        validate_task_images(std::slice::from_ref(&largest)).unwrap();
        assert!(validate_task_images(&[image(&vec![0; MAX_TASK_IMAGE_BYTES + 1])]).is_err());
        let remaining = MAX_TASK_IMAGE_TOTAL_BYTES - 3 * MAX_TASK_IMAGE_BYTES;
        let mut images = vec![
            largest.clone(),
            largest.clone(),
            largest,
            image(&vec![0; remaining]),
        ];
        validate_task_images(&images).unwrap();
        images.push(image(&[1]));
        assert!(validate_task_images(&images).is_err());
    }

    #[test]
    fn image_inputs_reject_null_without_changing_omission_semantics() {
        let create: CreateTask =
            serde_json::from_value(serde_json::json!({"title":"Task"})).unwrap();
        assert!(create.normalize().unwrap().images.is_empty());
        assert!(
            serde_json::from_value::<CreateTask>(serde_json::json!({"title":"Task","images":null}))
                .is_err()
        );
        let patch: UpdateTask =
            serde_json::from_value(serde_json::json!({"title":"Task"})).unwrap();
        assert!(patch.normalize().unwrap().images.is_missing());
        let patch: UpdateTask =
            serde_json::from_value(serde_json::json!({"title":"Task","images":null})).unwrap();
        assert!(patch.normalize().is_err());
    }

    fn loop_config(pattern: AgenticLoopPattern) -> serde_json::Value {
        serde_json::json!({
            "type": "agentic_loop",
            "loop_pattern": pattern.as_str(),
            "end_condition": "Verified",
            "time_limit_minutes": 60,
            "max_iterations": 10
        })
    }

    fn normalize_loop(value: serde_json::Value) -> Result<TaskConfig, ValidationError> {
        serde_json::from_value::<TaskConfig>(value)
            .expect("loop configuration should deserialize")
            .normalize()
    }

    #[test]
    fn normalizes_task_input() {
        let task = CreateTask {
            trigger_mode: Default::default(),
            agent_id: None,
            title: "  title\n".to_owned(),
            description: Some("  notes\n".to_owned()),
            images: Vec::new(),
            prerequisite_ids: Vec::new(),
            model: Some("openai/gpt".to_owned()),
            space_id: None,
            space_name: None,
            task_kind: TaskKind::Standard,
            task_config: None,
        }
        .normalize()
        .unwrap();
        assert_eq!(task.title, "title");
        assert_eq!(task.description.as_deref(), Some("notes"));
    }

    #[test]
    fn prerequisite_inputs_distinguish_omission_clear_and_null_and_bound_unique_ids() {
        let create: CreateTask =
            serde_json::from_value(serde_json::json!({"title":"Legacy"})).unwrap();
        assert!(create.prerequisite_ids.is_empty());
        let update: UpdateTask =
            serde_json::from_value(serde_json::json!({"title":"Preserve"})).unwrap();
        assert!(update.prerequisite_ids.is_missing());
        assert!(
            serde_json::to_value(update)
                .unwrap()
                .get("prerequisite_ids")
                .is_none()
        );
        let clear: UpdateTask = serde_json::from_value(serde_json::json!({
            "title":"Clear", "prerequisite_ids":[]
        }))
        .unwrap();
        assert_eq!(
            clear.normalize().unwrap().prerequisite_ids,
            Patch::Value(Some(Vec::new()))
        );
        assert!(
            serde_json::from_value::<CreateTask>(serde_json::json!({
                "title":"Invalid", "prerequisite_ids":null
            }))
            .is_err()
        );
        let null: UpdateTask = serde_json::from_value(serde_json::json!({
            "title":"Invalid", "prerequisite_ids":null
        }))
        .unwrap();
        assert!(null.normalize().is_err());
        let ids: Vec<_> = (1..=64).map(Uuid::from_u128).collect();
        let create: CreateTask = serde_json::from_value(serde_json::json!({
            "title":"Boundary", "prerequisite_ids":ids
        }))
        .unwrap();
        assert_eq!(create.normalize().unwrap().prerequisite_ids, ids);
        let duplicate: CreateTask = serde_json::from_value(serde_json::json!({
            "title":"Duplicate", "prerequisite_ids":[ids[0],ids[0]]
        }))
        .unwrap();
        assert!(duplicate.normalize().is_err());
        let too_many: CreateTask = serde_json::from_value(serde_json::json!({
            "title":"Overflow", "prerequisite_ids":(1..=65).map(Uuid::from_u128).collect::<Vec<_>>()
        }))
        .unwrap();
        assert!(too_many.normalize().is_err());
    }

    #[test]
    fn unicode_limits_count_characters_after_trimming() {
        let title = "𐐀".repeat(200);
        let description = "界".repeat(5_000);
        let space_id = "é".repeat(100);
        let space_name = "界".repeat(100);
        let task = CreateTask {
            trigger_mode: Default::default(),
            agent_id: None,
            title: format!("\u{2003}{title}\n"),
            description: Some(format!(" {description}\u{2003}")),
            images: Vec::new(),
            prerequisite_ids: Vec::new(),
            model: None,
            space_id: Some(format!(" {space_id} ")),
            space_name: Some(format!(" {space_name} ")),
            task_kind: TaskKind::Standard,
            task_config: None,
        }
        .normalize()
        .unwrap();
        assert_eq!(task.title, title);
        assert_eq!(task.description, Some(description));
        assert_eq!(task.space_id, Some(space_id));
        assert_eq!(task.space_name, Some(space_name));

        for (field, value) in [
            ("title", "𐐀".repeat(201)),
            ("description", "界".repeat(5_001)),
            ("space_id", "é".repeat(101)),
            ("space_name", "界".repeat(101)),
        ] {
            let mut value_json = serde_json::json!({"title": "Task"});
            value_json[field] = value.into();
            let input: CreateTask = serde_json::from_value(value_json).unwrap();
            assert!(
                input.normalize().is_err(),
                "{field} exceeded its character limit"
            );
        }
    }

    #[test]
    fn empty_description_clears_but_empty_required_fields_are_rejected() {
        let input: CreateTask = serde_json::from_value(serde_json::json!({
            "title": " Task ", "description": "\u{2003}\n\t"
        }))
        .unwrap();
        assert_eq!(input.normalize().unwrap().description, None);
        for field in ["title", "space_id", "space_name"] {
            let mut value = serde_json::json!({"title": "Task"});
            value[field] = "\u{2003}\n\t".into();
            let input: CreateTask = serde_json::from_value(value).unwrap();
            assert!(input.normalize().is_err(), "{field} cannot be empty");
        }
    }

    #[test]
    fn model_selector_requires_provider_and_nonwhitespace_model_id() {
        let selector = "provider/namespace/model/";
        let input: CreateTask = serde_json::from_value(serde_json::json!({
            "title": "Task", "model": selector
        }))
        .unwrap();
        assert_eq!(input.normalize().unwrap().model.as_deref(), Some(selector));
        for selector in [
            "/model",
            "provider/",
            "provider",
            " provider/model",
            "provider/model\u{2003}",
        ] {
            let input: CreateTask = serde_json::from_value(serde_json::json!({
                "title": "Task", "model": selector
            }))
            .unwrap();
            assert!(input.normalize().is_err(), "invalid selector: {selector:?}");
        }
    }

    #[test]
    fn configured_subagents_require_bounded_exact_roles_names_and_work_on_standard_only() {
        use serde_json::json;
        let create = |kind: &str, agents: serde_json::Value| {
            serde_json::from_value::<CreateTask>(json!({
                "title": "Native plan", "task_kind": kind,
                "task_config": {"type":"subagents","agents":agents}
            }))
            .ok()
            .and_then(|task| task.normalize().ok())
        };
        let assignment = json!({"name":"Alpha1","agent":"My-Native_role","task":"  Check  "});
        let mut lower = assignment.clone();
        lower["name"] = json!("alpha1");
        let task = create("standard", json!([assignment, lower])).unwrap();
        let Some(TaskConfig::Subagents { agents }) = task.task_config else { panic!() };
        assert_eq!(agents[0].task, "Check");
        assert_eq!(agents[0].agent, "My-Native_role");
        assert!(create("standard", json!([assignment, assignment])).is_none());
        assert!(create("standard", json!([])).is_none());
        let many: Vec<_> = (0..17).map(|n| json!({"name":format!("N{n}"),"agent":"x","task":"a"})).collect();
        assert!(create("standard", json!(&many[..16])).is_some());
        assert!(create("standard", json!(many)).is_none());
        for kind in ["ask_user", "prompt_user_to_complete_task", "agentic_loop"] {
            assert!(create(kind, json!([assignment])).is_none());
        }
        for field in ["agent", "task", "name"] {
            let mut child = assignment.clone();
            child.as_object_mut().unwrap().remove(field);
            assert!(create("standard", json!([child])).is_none());
        }
        for (field, bad) in [
            ("name", "9x".into()), ("name","ń".into()), ("name","A-B".into()),
            ("name","N".repeat(33)), ("agent","role ".into()), ("agent","".into()),
            ("agent","x".repeat(65)), ("agent","role/sub".into()),
            ("task","  \n".into()), ("task","界".repeat(5001)),
        ] {
            let mut child = assignment.clone();
            child[field] = json!(bad);
            assert!(create("standard", json!([child])).is_none(), "{field}");
        }
        let unicode = json!({"name":"N".repeat(32),"agent":"a".repeat(64),"task":"界".repeat(5000)});
        assert!(create("standard", json!([unicode])).is_some());
    }

    #[test]
    fn todo_definitions_preserve_unicode_and_unassigned_items_without_ambiguous_identity() {
        let instructions = "\u{10ffff}".repeat(5000);
        let items: Vec<_> = (0..7).map(|index| serde_json::json!({
            "id":Uuid::from_u128(index + 2),
            "content":if index == 0 { format!("1. {instructions}") } else { format!("Item {index}") },
            "execution":if index == 0 { serde_json::json!({
                "instructions":instructions,"agent":"reviewer","model":"provider/strong"
            }) } else { serde_json::Value::Null }
        })).collect();
        let input: CreateTask = serde_json::from_value(serde_json::json!({
            "title":"Configured plan","task_kind":"standard",
            "task_config":{"type":"todo_list","phases":[{"id":Uuid::from_u128(1),"title":"Work","items":items}]}
        })).unwrap();
        let Some(TaskConfig::TodoList { phases }) = input.normalize().unwrap().task_config else {
            panic!("expected a structured Todo definition");
        };
        assert_eq!(
            phases[0]
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            (2..9).map(Uuid::from_u128).collect::<Vec<_>>()
        );
        assert_eq!(
            phases[0].items[0].execution.as_ref().unwrap().instructions,
            instructions
        );
        assert!(
            phases[0].items[1..]
                .iter()
                .all(|item| item.execution.is_none())
        );
        let mut duplicate_identity = phases.clone();
        duplicate_identity[0].items[1].id = duplicate_identity[0].items[0].id;
        assert!(
            TaskConfig::TodoList {
                phases: duplicate_identity
            }
            .normalize()
            .is_err()
        );
        let mut duplicate_selector = phases;
        duplicate_selector[0].items[1].content = duplicate_selector[0].items[0].content.clone();
        assert!(
            TaskConfig::TodoList {
                phases: duplicate_selector
            }
            .normalize()
            .is_err()
        );
    }

    #[test]
    fn todo_authoring_distinguishes_empty_plan_from_invalid_empty_phase_and_legacy_input() {
        assert_eq!(
            TaskConfig::TodoList { phases: Vec::new() }
                .normalize()
                .unwrap(),
            TaskConfig::TodoList { phases: Vec::new() }
        );
        assert!(
            TaskConfig::TodoList {
                phases: vec![TodoPhaseDefinition {
                    id: Uuid::from_u128(1),
                    title: "Empty phase".into(),
                    items: Vec::new(),
                }]
            }
            .normalize()
            .is_err()
        );
        assert!(
            serde_json::from_value::<CreateTask>(serde_json::json!({
                "title":"Legacy is migration-only","task_kind":"meta_task",
                "task_config":{"type":"meta_task","steps":[]}
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<CreateTask>(serde_json::json!({
                "title":"Removed task type","task_kind":"todo_list",
                "task_config":{"type":"todo_list","phases":[]}
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<TaskConfig>(serde_json::json!({
                "type":"todo_list","steps":[]
            }))
            .is_err()
        );
    }

    #[test]
    fn specialized_task_kinds_require_only_their_matching_configuration() {
        let loop_task: CreateTask = serde_json::from_value(serde_json::json!({
            "title": "Iterate",
            "model": "provider/model",
            "space_id": "workspace",
            "task_kind": "agentic_loop",
            "task_config": {
                "type": "agentic_loop",
                "end_condition": "  Artifact exists  ",
                "time_limit_minutes": 60
            }
        }))
        .unwrap();
        let normalized = loop_task.normalize().unwrap();
        assert_eq!(
            normalized.task_config,
            Some(TaskConfig::AgenticLoop {
                loop_pattern: AgenticLoopPattern::Autonomous,
                end_condition: "Artifact exists".into(),
                time_limit_minutes: 60,
                max_iterations: 10,
                poll_interval_seconds: None,
                verification_command: None,
                verification_timeout_seconds: None,
                fallback_agent: None,
                fallback_model: None,
                escalate_after_iterations: None,
            })
        );
        let human: CreateTask = serde_json::from_value(serde_json::json!({
            "title": "Inspect hardware",
            "task_kind": "prompt_user_to_complete_task"
        }))
        .unwrap();
        assert!(human.normalize().is_ok());
        for value in [
            serde_json::json!({
                "title":"Loop",
                "task_kind":"agentic_loop",
                "task_config":{"type":"agentic_loop","end_condition":"Done","time_limit_minutes":4}
            }),
            serde_json::json!({
                "title":"Dialog",
                "task_kind":"ask_user",
                "task_config":{"type":"agentic_loop","end_condition":"Done","time_limit_minutes":60}
            }),
            serde_json::json!({
                "title":"Task",
                "task_kind":"standard",
                "task_config":{"type":"agentic_loop","end_condition":"Done","time_limit_minutes":60}
            }),
        ] {
            let input: CreateTask = serde_json::from_value(value).unwrap();
            assert!(input.normalize().is_err());
        }
    }

    #[test]
    fn all_agentic_loop_patterns_round_trip_with_stable_names() {
        let expected = [
            "autonomous",
            "evaluator_optimizer",
            "retry_recovery",
            "monitor",
            "plan_execute_replan",
            "verify_repair",
            "human_checkpoint",
            "escalation_fallback",
        ];
        assert_eq!(
            AgenticLoopPattern::ALL.map(AgenticLoopPattern::as_str),
            expected
        );
        for pattern in AgenticLoopPattern::ALL {
            let serialized = serde_json::to_value(pattern).unwrap();
            assert_eq!(serialized, serde_json::json!(pattern.as_str()));
            assert_eq!(
                serde_json::from_value::<AgenticLoopPattern>(serialized).unwrap(),
                pattern
            );
            assert!(
                pattern.description().matches('.').count() >= 2,
                "{} needs a multi-sentence description",
                pattern.as_str()
            );
        }
    }

    #[test]
    fn agentic_loop_patterns_accept_only_their_own_configuration() {
        for pattern in [
            AgenticLoopPattern::Autonomous,
            AgenticLoopPattern::EvaluatorOptimizer,
            AgenticLoopPattern::RetryRecovery,
            AgenticLoopPattern::PlanExecuteReplan,
            AgenticLoopPattern::HumanCheckpoint,
        ] {
            assert!(normalize_loop(loop_config(pattern)).is_ok());
        }

        let mut monitor = loop_config(AgenticLoopPattern::Monitor);
        monitor["poll_interval_seconds"] = serde_json::json!(30);
        assert!(normalize_loop(monitor).is_ok());

        let mut verifier = loop_config(AgenticLoopPattern::VerifyRepair);
        verifier["verification_command"] = serde_json::json!("cargo check");
        verifier["verification_timeout_seconds"] = serde_json::json!(60);
        assert!(normalize_loop(verifier).is_ok());

        let mut escalation = loop_config(AgenticLoopPattern::EscalationFallback);
        escalation["fallback_agent"] = serde_json::json!("reviewer");
        escalation["fallback_model"] = serde_json::json!("provider/strong");
        escalation["escalate_after_iterations"] = serde_json::json!(5);
        assert!(normalize_loop(escalation).is_ok());

        let mixed_fields = [
            ("poll_interval_seconds", serde_json::json!(30)),
            ("verification_command", serde_json::json!("cargo check")),
            ("verification_timeout_seconds", serde_json::json!(60)),
            ("fallback_agent", serde_json::json!("reviewer")),
            ("fallback_model", serde_json::json!("provider/strong")),
            ("escalate_after_iterations", serde_json::json!(5)),
        ];
        for (field, value) in mixed_fields {
            let mut config = loop_config(AgenticLoopPattern::Autonomous);
            config[field] = value;
            assert!(
                normalize_loop(config).is_err(),
                "autonomous accepted {field}"
            );
        }

        let mut verifier_with_fallback = loop_config(AgenticLoopPattern::VerifyRepair);
        verifier_with_fallback["verification_command"] = serde_json::json!("cargo check");
        verifier_with_fallback["verification_timeout_seconds"] = serde_json::json!(60);
        verifier_with_fallback["fallback_agent"] = serde_json::json!("reviewer");
        assert!(normalize_loop(verifier_with_fallback).is_err());

        let mut fallback_with_verifier = loop_config(AgenticLoopPattern::EscalationFallback);
        fallback_with_verifier["fallback_agent"] = serde_json::json!("reviewer");
        fallback_with_verifier["fallback_model"] = serde_json::json!("provider/strong");
        fallback_with_verifier["escalate_after_iterations"] = serde_json::json!(5);
        fallback_with_verifier["verification_command"] = serde_json::json!("cargo check");
        assert!(normalize_loop(fallback_with_verifier).is_err());
    }

    #[test]
    fn verify_repair_enforces_command_and_timeout_boundaries() {
        for (command, timeout) in [("x".to_owned(), 5), ("x".repeat(2_000), 300)] {
            let mut config = loop_config(AgenticLoopPattern::VerifyRepair);
            config["verification_command"] = serde_json::json!(command);
            config["verification_timeout_seconds"] = serde_json::json!(timeout);
            assert!(normalize_loop(config).is_ok());
        }

        for (command, timeout) in [
            (" ".to_owned(), 60),
            ("x".repeat(2_001), 60),
            ("x".to_owned(), 4),
            ("x".to_owned(), 301),
        ] {
            let mut config = loop_config(AgenticLoopPattern::VerifyRepair);
            config["verification_command"] = serde_json::json!(command);
            config["verification_timeout_seconds"] = serde_json::json!(timeout);
            assert!(normalize_loop(config).is_err());
        }

        let mut missing_command = loop_config(AgenticLoopPattern::VerifyRepair);
        missing_command["verification_timeout_seconds"] = serde_json::json!(60);
        assert!(normalize_loop(missing_command).is_err());

        let mut missing_timeout = loop_config(AgenticLoopPattern::VerifyRepair);
        missing_timeout["verification_command"] = serde_json::json!("cargo check");
        assert!(normalize_loop(missing_timeout).is_err());
    }

    #[test]
    fn escalation_fallback_enforces_agent_model_and_threshold_boundaries() {
        for (max_iterations, threshold) in [(2, 1), (10, 9)] {
            let mut config = loop_config(AgenticLoopPattern::EscalationFallback);
            config["max_iterations"] = serde_json::json!(max_iterations);
            config["fallback_agent"] = serde_json::json!("reviewer");
            config["fallback_model"] = serde_json::json!("provider/strong");
            config["escalate_after_iterations"] = serde_json::json!(threshold);
            assert!(normalize_loop(config).is_ok());
        }

        for omitted in [
            "fallback_agent",
            "fallback_model",
            "escalate_after_iterations",
        ] {
            let mut config = loop_config(AgenticLoopPattern::EscalationFallback);
            config["fallback_agent"] = serde_json::json!("reviewer");
            config["fallback_model"] = serde_json::json!("provider/strong");
            config["escalate_after_iterations"] = serde_json::json!(5);
            config.as_object_mut().unwrap().remove(omitted);
            assert!(
                normalize_loop(config).is_err(),
                "accepted missing {omitted}"
            );
        }

        for model in ["provider", "/model", "provider/", "provider/bad model"] {
            let mut config = loop_config(AgenticLoopPattern::EscalationFallback);
            config["fallback_agent"] = serde_json::json!("reviewer");
            config["fallback_model"] = serde_json::json!(model);
            config["escalate_after_iterations"] = serde_json::json!(5);
            assert!(normalize_loop(config).is_err(), "accepted model {model:?}");
        }

        for threshold in [0, 10] {
            let mut config = loop_config(AgenticLoopPattern::EscalationFallback);
            config["fallback_agent"] = serde_json::json!("reviewer");
            config["fallback_model"] = serde_json::json!("provider/strong");
            config["escalate_after_iterations"] = serde_json::json!(threshold);
            assert!(
                normalize_loop(config).is_err(),
                "accepted threshold {threshold}"
            );
        }
    }

    #[test]
    fn agentic_loop_global_and_monitor_bounds_remain_enforced() {
        let mut monitor_without_interval = loop_config(AgenticLoopPattern::Monitor);
        assert!(normalize_loop(monitor_without_interval.clone()).is_err());
        monitor_without_interval["poll_interval_seconds"] = serde_json::json!(4);
        assert!(normalize_loop(monitor_without_interval).is_err());

        let mut zero_iterations = loop_config(AgenticLoopPattern::Autonomous);
        zero_iterations["max_iterations"] = serde_json::json!(0);
        assert!(normalize_loop(zero_iterations).is_err());
    }

    #[test]
    fn usage_policy_copy_is_model_agnostic() {
        assert_eq!(UsagePolicy::LunaOnly.label(), "Lowest Compute");
        assert_eq!(UsagePolicy::AstraOnly.label(), "Highest Compute");
        for policy in UsagePolicy::ALL {
            let copy = format!("{} {}", policy.label(), policy.description()).to_ascii_lowercase();
            assert!(!copy.contains("luna"));
            assert!(!copy.contains("astra"));
        }
    }

    #[test]
    fn list_preferences_accept_supported_boundary_and_reject_out_of_range() {
        let request: CreateTaskList = serde_json::from_value(serde_json::json!({
            "goals":"Create the work list",
            "expected_goals_revision":0,
            "model":"provider/model",
            "space_id":"workspace",
            "task_type_preferences":{
                "agentic_loop":5,
                "prompt_user_to_complete_task":2,
                "ask_user":1
            }
        }))
        .unwrap();
        assert!(request.normalize().is_ok());
        let invalid: CreateTaskList = serde_json::from_value(serde_json::json!({
            "goals":"Create the work list",
            "expected_goals_revision":0,
            "model":"provider/model",
            "space_id":"workspace",
            "task_type_preferences":{
                "agentic_loop":6,
                "prompt_user_to_complete_task":3,
                "ask_user":1
            }
        }))
        .unwrap();
        assert!(invalid.normalize().is_err());
    }

    #[test]
    fn orchestration_preserves_goals_and_requires_a_revision() {
        let text = format!(" \n{}\r\n", "🦀".repeat(9_996));
        let mut body = serde_json::json!({
            "goals":text, "expected_goals_revision":17, "model":"provider/model",
            "task_type_preferences":{"agentic_loop":0,"prompt_user_to_complete_task":0,"ask_user":1}
        });
        let parse = |value| serde_json::from_value::<CreateTaskList>(value);
        let accepted = parse(body.clone()).unwrap().normalize().unwrap();
        assert_eq!(accepted.goals, text);
        assert_eq!(accepted.expected_goals_revision, 17);
        body["goals"] = serde_json::json!(text + "!");
        assert!(parse(body.clone()).unwrap().normalize().is_err());
        body["goals"] = serde_json::json!("");
        assert_eq!(parse(body.clone()).unwrap().normalize().unwrap().goals, "");

        for field in ["goals", "expected_goals_revision"] {
            let mut missing = body.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(parse(missing).is_err(), "{field}");
        }
        for field in ["title", "description"] {
            let mut obsolete = body.clone();
            obsolete[field] = serde_json::json!("not a workspace goal");
            assert!(parse(obsolete).is_err(), "{field}");
        }
        for invalid in [serde_json::json!(null), serde_json::json!("17"), serde_json::json!(-1), serde_json::json!(1.5)] {
            body["expected_goals_revision"] = invalid;
            assert!(parse(body.clone()).is_err());
        }
        assert!(validate_authoring_scope("CreateTaskList", &serde_json::json!(["", 0, "provider/model"])).is_err());
    }

    #[test]
    fn goal_review_reports_its_revision_and_nullable_reason_without_goals_text() {
        for reason in [None, Some("No identifiable goal".to_owned())] {
            let review = WorkspaceGoalReview {
                revision: 42,
                decision_required: reason.is_some(),
                reason: reason.clone(),
            };
            assert_eq!(serde_json::to_value(review).unwrap(), serde_json::json!({
                "revision":42, "decision_required":reason.is_some(), "reason":reason
            }));
        }
    }

    #[test]
    fn update_distinguishes_an_omitted_field_from_null() {
        let omitted = serde_json::from_str::<UpdateTask>(r#"{"title":"Updated"}"#)
            .unwrap()
            .normalize()
            .unwrap();
        let cleared = serde_json::from_str::<UpdateTask>(
            r#"{"title":"Updated","model":null,"space_id":null,"space_name":null}"#,
        )
        .unwrap()
        .normalize()
        .unwrap();
        assert_eq!(
            serde_json::to_value(omitted).unwrap(),
            serde_json::json!({
                "title": "Updated", "description": null
            })
        );
        assert_eq!(
            serde_json::to_value(cleared).unwrap(),
            serde_json::json!({
                "title": "Updated", "description": null,
                "model": null, "space_id": null, "space_name": null
            })
        );
    }
}
