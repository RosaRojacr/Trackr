use std::collections::{HashMap, HashSet};

use herdr_trackr::types::{
    AgenticLoopPattern, HerdrHierarchy, MAX_SUBAGENTS, MAX_TODO_ITEM_BYTES, MAX_TODO_ITEMS,
    MAX_TODO_PHASE_BYTES, MAX_TODO_PHASES, Project, SpecialistAgent, SubagentDefinition, Task,
    TaskConfig, TaskImage, TaskKind, TaskTriggerMode, TaskTypePreferences, TodoItemDefinition,
    TodoItemExecution, TodoPhaseDefinition, UsagePolicy, WorkspaceBindingStatus,
};

use super::{composer, input::Input, models::Model};

pub(super) const FORM_TASK_KINDS: [TaskKind; 4] = [
    TaskKind::Standard,
    TaskKind::AgenticLoop,
    TaskKind::PromptUserToCompleteTask,
    TaskKind::AskUser,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Field {
    Mode,
    TriggerMode,
    Title,
    Description,
    WorkspaceGoals,
    Prerequisite,
    TogglePrerequisite,
    LoopPattern,
    EndCondition,
    TimeLimit,
    MaxIterations,
    PollInterval,
    VerificationCommand,
    VerificationTimeout,
    FallbackAgent,
    FallbackModel,
    EscalateAfterIterations,
    NativePlan,
    SubagentAdd,
    SubagentSelect,
    SubagentName,
    SubagentRole,
    SubagentTask,
    SubagentRemove,
    TodoPhase,
    TodoPhaseTitle,
    TodoAddPhase,
    TodoRemovePhase,
    TodoItem,
    TodoItemContent,
    TodoAssignment,
    TodoInstructions,
    TodoAgent,
    TodoModel,
    TodoAddItem,
    TodoRemoveItem,
    Tab,
    Agent,
    ManagedAgent,
    Model,
    Usage,
    TaskPreference(TaskKind),
    Save,
    Cancel,
    Connection(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FormStop {
    Close,
    Kind(TaskKind),
    Field(Field),
    Resize(Field),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum NativePlan {
    None,
    Checklist,
    Subagents,
}

impl NativePlan {
    pub(super) fn step(self, forward: bool) -> Self {
        match (self, forward) {
            (Self::None, true) | (Self::Subagents, false) => Self::Checklist,
            (Self::Checklist, true) => Self::Subagents,
            (Self::Checklist, false) => Self::None,
            _ => self,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct SubagentDraft {
    name: Input,
    agent: Input,
    task: Input,
}

#[derive(Clone, Debug)]
pub struct TodoItemDraft {
    pub id: uuid::Uuid,
    pub content: Input,
    pub assigned: bool,
    pub instructions: Input,
    pub agent: SpecialistAgent,
    pub model: Option<String>,
}

impl TodoItemDraft {
    fn new(model: Option<String>) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            content: Input::default(),
            assigned: false,
            instructions: Input::default(),
            agent: SpecialistAgent::default(),
            model,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TodoPhaseDraft {
    pub id: uuid::Uuid,
    pub title: Input,
    pub items: Vec<TodoItemDraft>,
    pub selected_item: usize,
}

fn task_preference_copy(kind: TaskKind, value: u8) -> (&'static str, &'static str) {
    let label = match value {
        0 => "Default",
        1 => "Disabled",
        2 => "Rare",
        3 => "Sometimes",
        4 => "Often",
        _ => "Strongly Favor",
    };
    let description = match (kind, value) {
        (TaskKind::AgenticLoop, 0) => "Let the Orchestrator decide when to use Agentic Loops.",
        (TaskKind::AgenticLoop, 1) => "Never generate Agentic Loops.",
        (TaskKind::AgenticLoop, 2) => {
            "Use Agentic Loops only when the task needs repeated attempts or monitoring."
        }
        (TaskKind::AgenticLoop, 3) => {
            "Use Agentic Loops for work that repeats until a clear condition is met."
        }
        (TaskKind::AgenticLoop, 4) => {
            "Prefer Agentic Loops for monitoring, retries, or refining a result."
        }
        (TaskKind::AgenticLoop, _) => {
            "Strongly favor Agentic Loops whenever there's a clear way to tell when to stop."
        }
        (TaskKind::PromptUserToCompleteTask, 0) => {
            "Let the Orchestrator decide when to ask a person to do the work."
        }
        (TaskKind::PromptUserToCompleteTask, 1) => "Never use Prompt User to Complete Task.",
        (TaskKind::PromptUserToCompleteTask, 2) => {
            "Ask a person to step in only if automation can't safely do or verify the work."
        }
        (TaskKind::PromptUserToCompleteTask, 3) => {
            "Ask a person to complete a step when it depends on their action or judgment."
        }
        (TaskKind::PromptUserToCompleteTask, 4) => {
            "Prefer human tasks for approvals, physical actions, and subjective reviews."
        }
        (TaskKind::PromptUserToCompleteTask, _) => {
            "Strongly favor human tasks for any step that needs a person's action or judgment."
        }
        (TaskKind::AskUser, 0) => "Let the Orchestrator decide when to ask questions.",
        (TaskKind::AskUser, 1) => "Never use Ask User.",
        (TaskKind::AskUser, 2) => {
            "Use Ask User only for essential details that can't be known in advance."
        }
        (TaskKind::AskUser, 3) => {
            "Use Ask User when an answer would help plan the next steps."
        }
        (TaskKind::AskUser, 4) => {
            "Prefer Ask User for unclear requirements or decisions that need follow-up."
        }
        (TaskKind::AskUser, _) => {
            "Strongly favor Ask User whenever a person's answers could shape the plan."
        }
        (TaskKind::Standard, _) => unreachable!("Default tasks have no preference slider"),
    };
    (label, description)
}

#[derive(Clone, Debug)]
pub struct PrerequisiteChoice {
    pub id: uuid::Uuid,
    pub label: String,
    pub available: bool,
}

#[derive(Clone, Debug)]
pub(super) struct TaskEditBase {
    pub kind: TaskKind,
    pub trigger: TaskTriggerMode,
    pub agent: Option<uuid::Uuid>,
    pub model: Option<String>,
    pub config: Option<TaskConfig>,
    pub images_digest: [u8; 32],
    pub content_digest: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GoalsBase {
    Loading,
    Ready(u64),
    Reopen,
}

#[derive(Clone, Debug)]
pub(super) struct OrchestrateGoals {
    pub project_id: uuid::Uuid,
    pub session: uuid::Uuid,
    pub base: GoalsBase,
    pub input: Input,
    pub completion: super::completion::Panel,
}

impl OrchestrateGoals {
    pub fn editable(&self) -> bool { matches!(self.base, GoalsBase::Ready(_)) && !self.completion.goals_locked }
}

#[derive(Clone, Debug)]
pub struct Form {
    pub task_id: Option<String>,
    pub(super) edit_base: Option<TaskEditBase>,
    pub task_kind: TaskKind,
    pub trigger_mode: TaskTriggerMode,
    pub usage_policy: UsagePolicy,
    pub(super) goals: Option<Box<OrchestrateGoals>>,
    pub context_only: bool,
    pub task_type_preferences: TaskTypePreferences,
    pub title: Input,
    pub description: Input,
    pub images: Vec<TaskImage>,
    pub image_dimensions: Vec<Option<(u32, u32)>>,
    pub image_positions_notice: bool,
    pub prerequisite_ids: Vec<uuid::Uuid>,
    pub prerequisites_edited: bool,
    pub prerequisite_choices: Vec<PrerequisiteChoice>,
    selected_prerequisite: Option<uuid::Uuid>,
    pub loop_pattern: AgenticLoopPattern,
    pub end_condition: Input,
    pub time_limit_minutes: u16,
    pub max_iterations: u16,
    pub poll_interval_seconds: u16,
    pub verification_command: Input,
    pub verification_timeout_seconds: u16,
    pub fallback_agent: SpecialistAgent,
    pub fallback_model: Option<String>,
    pub escalate_after_iterations: u16,
    pub todo_phases: Vec<TodoPhaseDraft>,
    plan: NativePlan,
    children: Vec<SubagentDraft>,
    selected_child: usize,
    pub selected_phase: usize,
    pub workspace: Option<String>,
    pub inherited_context: String,
    pub(super) project_ready: bool,
    pub tabs: HashMap<String, Option<String>>,
    pub agents: HashMap<String, Option<String>>,
    pub model: Option<String>,
    pub managed_agent_id: Option<uuid::Uuid>,
    pub managed_agents: Vec<herdr_trackr::types::ManagedAgent>,
    preferred_managed_agent: Option<uuid::Uuid>,
    preserve_existing_ownership: bool,
    retained_model: Option<String>,
    pub hierarchy: HerdrHierarchy,
    pub focus: Field,
    pub editing: bool,
    pub focus_component: i8,
    pub pressed_component: Option<(Field, i8)>,
    pub header_close: bool,
    pub scroll: u16,
    pub follow_focus: bool,
    pub error: String,
    pub uncertain: bool,
}

impl Form {
    pub fn new(
        task_kind: TaskKind,
        edit: Option<&Task>,
        default_model: Option<&str>,
        hierarchy: HerdrHierarchy,
        models: &[Model],
    ) -> Self {
        let task_kind = edit.map(|task| task.task_kind).unwrap_or(task_kind);
        let usage_policy = UsagePolicy::default();
        let model = edit
            .and_then(|task| task.model.as_deref())
            .or(default_model)
            .map(str::to_owned)
            .or_else(|| models.first().map(|model| model.selector.clone()));
        let (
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
        ) = match edit.and_then(|task| task.task_config.as_ref()) {
            Some(TaskConfig::AgenticLoop {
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
            }) => {
                let verify = *loop_pattern == AgenticLoopPattern::VerifyRepair;
                let escalation = *loop_pattern == AgenticLoopPattern::EscalationFallback;
                (
                    *loop_pattern,
                    end_condition.clone(),
                    *time_limit_minutes,
                    *max_iterations,
                    if *loop_pattern == AgenticLoopPattern::Monitor {
                        poll_interval_seconds.unwrap_or(60)
                    } else {
                        60
                    },
                    if verify {
                        verification_command.as_ref().cloned().unwrap_or_default()
                    } else {
                        String::new()
                    },
                    verify
                        .then_some(*verification_timeout_seconds)
                        .flatten()
                        .unwrap_or(60),
                    escalation
                        .then_some(*fallback_agent)
                        .flatten()
                        .unwrap_or_default(),
                    if escalation {
                        fallback_model
                            .as_ref()
                            .cloned()
                            .or_else(|| models.first().map(|model| model.selector.clone()))
                    } else {
                        None
                    },
                    escalation
                        .then_some(*escalate_after_iterations)
                        .flatten()
                        .unwrap_or(3),
                )
            }
            _ => (
                AgenticLoopPattern::default(),
                String::new(),
                60,
                10,
                60,
                String::new(),
                60,
                SpecialistAgent::default(),
                None,
                3,
            ),
        };
        let todo_phases = match edit.and_then(|task| task.task_config.as_ref()) {
            Some(TaskConfig::TodoList { phases }) => phases
                .iter()
                .map(|phase| TodoPhaseDraft {
                    id: phase.id,
                    title: Input::new(phase.title.clone()),
                    selected_item: 0,
                    items: phase
                        .items
                        .iter()
                        .map(|item| TodoItemDraft {
                            id: item.id,
                            content: Input::new(item.content.clone()),
                            assigned: item.execution.is_some(),
                            instructions: Input::new(
                                item.execution
                                    .as_ref()
                                    .map(|e| e.instructions.clone())
                                    .unwrap_or_default(),
                            ),
                            agent: item.execution.as_ref().map(|e| e.agent).unwrap_or_default(),
                            model: item
                                .execution
                                .as_ref()
                                .map(|e| e.model.clone())
                                .or_else(|| model.clone()),
                        })
                        .collect(),
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut form = Self {
            task_id: edit.map(|task| task.id.to_string()),
            edit_base: edit.map(|task| {
                let images_digest = herdr_trackr::types::task_images_sha256(&task.images);
                TaskEditBase {
                    kind: task.task_kind,
                    trigger: task.trigger_mode,
                    agent: task.agent_id,
                    model: model.clone(),
                    config: task.task_config.clone(),
                    images_digest,
                    content_digest: herdr_trackr::types::task_content_sha256(task.description.as_deref(), &images_digest),
                }
            }),
            task_kind,
            trigger_mode: edit
                .map(|task| task.trigger_mode)
                .unwrap_or(TaskTriggerMode::Fifo),
            usage_policy,
            goals: None,
            context_only: false,
            task_type_preferences: TaskTypePreferences::default(),
            title: Input::new(edit.map(|task| task.title.clone()).unwrap_or_default()),
            description: Input::new(
                edit.and_then(|task| task.description.clone())
                    .unwrap_or_default(),
            ),
            images: edit.map(|task| task.images.clone()).unwrap_or_default(),
            image_dimensions: Vec::new(),
            image_positions_notice: false,
            prerequisite_ids: edit
                .map(|task| task.prerequisite_ids.clone())
                .unwrap_or_default(),
            prerequisites_edited: false,
            prerequisite_choices: Vec::new(),
            selected_prerequisite: None,
            loop_pattern,
            end_condition: Input::new(end_condition),
            time_limit_minutes,
            max_iterations,
            poll_interval_seconds,
            verification_command: Input::new(verification_command),
            verification_timeout_seconds,
            fallback_agent,
            fallback_model,
            escalate_after_iterations,
            todo_phases,
            plan: match edit.and_then(|task| task.task_config.as_ref()) {
                Some(TaskConfig::TodoList { .. }) => NativePlan::Checklist,
                Some(TaskConfig::Subagents { .. }) => NativePlan::Subagents,
                _ => NativePlan::None,
            },
            children: match edit.and_then(|task| task.task_config.as_ref()) {
                Some(TaskConfig::Subagents { agents }) => agents.iter().map(|child| SubagentDraft {
                    name: Input::new(child.name.clone()),
                    agent: Input::new(child.agent.clone()),
                    task: Input::new(child.task.clone()),
                }).collect(),
                _ => Vec::new(),
            },
            selected_child: 0,
            selected_phase: 0,
            workspace: None,
            inherited_context: "No project selected".into(),
            project_ready: false,
            tabs: HashMap::new(),
            agents: HashMap::new(),
            retained_model: model.clone(),
            model,
            managed_agent_id: edit.and_then(|task| task.agent_id),
            managed_agents: Vec::new(),
            preferred_managed_agent: edit.and_then(|task| task.agent_id),
            preserve_existing_ownership: edit.is_some_and(|task| {
                task.agent_id.is_none()
                    && matches!(task.task_kind, TaskKind::Standard | TaskKind::AgenticLoop)
            }),
            hierarchy,
            focus: Field::Title,
            editing: false,
            focus_component: 0,
            pressed_component: None,
            header_close: false,
            scroll: 0,
            follow_focus: true,
            error: String::new(),
            uncertain: false,
        };
        (form.image_dimensions, form.image_positions_notice) =
            composer::reopen(&mut form.description, &form.images);
        if let Some(TaskConfig::AskUser {
            tab_id, agent_id, ..
        }) = edit.and_then(|task| task.task_config.as_ref())
        {
            form.tabs.insert(form.workspace_key(), Some(tab_id.clone()));
            form.agents.insert(tab_id.clone(), Some(agent_id.clone()));
        }
        form.ensure_children();
        form
    }

    pub fn connection_context(
        model: Option<String>,
        hierarchy: HerdrHierarchy,
        models: &[Model],
    ) -> Self {
        let mut form = Self::new(TaskKind::Standard, None, None, hierarchy, models);
        form.context_only = true;
        form.model = model.clone();
        form.retained_model = model;
        form.focus = Field::Model;
        form
    }

    pub fn new_orchestrate(
        project_id: uuid::Uuid,
        session: uuid::Uuid,
        default_model: Option<&str>,
        hierarchy: HerdrHierarchy,
        models: &[Model],
        usage_policy: UsagePolicy,
        task_type_preferences: TaskTypePreferences,
    ) -> Self {
        let mut form = Self::new(TaskKind::Standard, None, default_model, hierarchy, models);
        form.goals = Some(Box::new(OrchestrateGoals {
            project_id,
            session,
            base: GoalsBase::Loading,
            input: Input::default(),
            completion: Default::default(),
        }));
        form.focus = Field::WorkspaceGoals;
        form.task_kind = TaskKind::Standard;
        form.usage_policy = usage_policy;
        form.task_type_preferences = task_type_preferences;
        form.ensure_children();
        form
    }

    fn has_plan_editor(&self) -> bool {
        self.task_kind == TaskKind::Standard && self.has_task_tabs()
    }

    pub fn has_checklist(&self) -> bool {
        self.has_plan_editor() && self.plan == NativePlan::Checklist
    }

    pub fn has_subagents(&self) -> bool {
        self.has_plan_editor() && self.plan == NativePlan::Subagents
    }

    pub fn subagents(&self) -> Vec<SubagentDefinition> {
        self.children.iter().map(|child| SubagentDefinition {
            name: child.name.text.clone(),
            agent: child.agent.text.clone(),
            task: child.task.text.trim().to_owned(),
        }).collect()
    }

    pub fn has_task_tabs(&self) -> bool {
        !self.is_list_maker() && !self.context_only
    }

    pub fn requires_context(&self) -> bool {
        self.is_list_maker() || self.task_kind != TaskKind::PromptUserToCompleteTask
    }

    pub fn requires_target(&self) -> bool {
        !self.context_only
            && (self.task_kind == TaskKind::AskUser
                || self.is_list_maker() && self.task_type_preferences.ask_user != 1)
    }

    pub fn uses_model(&self) -> bool {
        self.is_list_maker() || matches!(self.task_kind, TaskKind::Standard | TaskKind::AgenticLoop)
    }

    pub fn uses_managed_agent(&self) -> bool {
        self.has_task_tabs() && self.uses_model()
    }

    pub fn assignment(&self) -> Option<uuid::Uuid> {
        self.uses_managed_agent()
            .then_some(self.managed_agent_id)
            .flatten()
    }

    pub fn merge_managed_agents(&mut self, agents: &[herdr_trackr::types::ManagedAgent]) {
        if !self.has_task_tabs() {
            return;
        }
        self.managed_agents = agents.to_vec();
        if let Some(agent) = self
            .managed_agent_id
            .and_then(|id| self.managed_agents.iter().find(|agent| agent.id == id))
        {
            self.model = Some(agent.model.clone());
        }
        if let Some(index) = self
            .preferred_managed_agent
            .and_then(|id| self.managed_agents.iter().position(|agent| agent.id == id))
        {
            let agent = self.managed_agents.remove(index);
            self.managed_agents.insert(0, agent);
        }
    }

    pub fn select_managed_agent(&mut self, id: uuid::Uuid) {
        if self.task_id.is_some() || !self.has_task_tabs() {
            return;
        }
        if let Some(agent) = self.managed_agents.iter().find(|agent| agent.id == id) {
            self.managed_agent_id = Some(agent.id);
            self.model = Some(agent.model.clone());
            self.preferred_managed_agent = Some(id);
            let index = self
                .managed_agents
                .iter()
                .position(|agent| agent.id == id)
                .unwrap();
            let agent = self.managed_agents.remove(index);
            self.managed_agents.insert(0, agent);
        }
    }

    pub fn merge_prerequisites(&mut self, tasks: &[Task]) {
        let own_id = self
            .task_id
            .as_deref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok());
        let mut choices: Vec<_> = tasks
            .iter()
            .enumerate()
            .filter(|(_, task)| Some(task.id) != own_id && task.native_source.is_none())
            .map(|(index, task)| PrerequisiteChoice {
                id: task.id,
                label: format!(
                    "Task {} · {} · {} · {}",
                    index + 1,
                    task.title,
                    task.id,
                    super::inspector::status_name(task.status)
                ),
                available: true,
            })
            .collect();
        for id in &self.prerequisite_ids {
            if !choices.iter().any(|choice| choice.id == *id) {
                let retained = self
                    .prerequisite_choices
                    .iter()
                    .find(|choice| choice.id == *id);
                choices.push(PrerequisiteChoice {
                    id: *id,
                    label: retained
                        .map(|choice| choice.label.clone())
                        .unwrap_or_else(|| id.to_string()),
                    available: false,
                });
            }
        }
        if !choices
            .iter()
            .any(|choice| Some(choice.id) == self.selected_prerequisite)
        {
            self.selected_prerequisite = choices.first().map(|choice| choice.id);
        }
        self.prerequisite_choices = choices;
    }

    pub fn is_list_maker(&self) -> bool {
        self.goals.is_some()
    }

    pub(super) fn same_orchestration(&self, other: &Self) -> bool {
        self.goals.as_ref().zip(other.goals.as_ref())
            .is_some_and(|(a, b)| a.session == b.session && a.project_id == b.project_id)
    }

    pub fn workspace_key(&self) -> String {
        self.workspace.clone().unwrap_or_default()
    }
    pub fn tab_id(&self) -> Option<&str> {
        self.tabs
            .get(self.workspace.as_deref().unwrap_or_default())
            .and_then(Option::as_deref)
    }
    pub fn agent_id(&self) -> Option<&str> {
        self.agents.get(self.tab_id()?).and_then(Option::as_deref)
    }

    fn ensure_tab(&mut self) {
        let workspace = self.workspace_key();
        if !self.tabs.contains_key(&workspace) {
            if let Some(first) = self
                .hierarchy
                .tabs
                .iter()
                .find(|item| item.workspace_id == workspace)
                .map(|item| item.id.clone())
            {
                self.tabs.insert(workspace, Some(first));
            }
        }
    }

    pub fn ensure_children(&mut self) {
        if !self.requires_target() || self.workspace.is_none() {
            return;
        }
        self.ensure_tab();
        let Some(tab) = self.tab_id().map(str::to_owned) else {
            return;
        };
        if !self.agents.contains_key(&tab) {
            if let Some(first) = self
                .hierarchy
                .agents
                .iter()
                .find(|item| {
                    item.tab_id == tab && Some(&item.workspace_id) == self.workspace.as_ref()
                })
                .map(|item| item.id.clone())
            {
                self.agents.insert(tab, Some(first));
            }
        }
    }

    pub fn inherit_project(&mut self, project: Option<&Project>) {
        let workspace = project.and_then(|project| project.workspace_binding.workspace_id.clone());
        self.project_ready = project.is_some_and(|project| {
            let binding = &project.workspace_binding;
            binding.status == WorkspaceBindingStatus::Ready
                && binding
                    .workspace_id
                    .as_ref()
                    .is_some_and(|id| !id.trim().is_empty())
                && binding
                    .cwd
                    .as_ref()
                    .is_some_and(|cwd| !cwd.trim().is_empty())
        });
        self.inherited_context = match project {
            Some(project) => {
                let binding = &project.workspace_binding;
                let status = match binding.status {
                    WorkspaceBindingStatus::Unbound => "unbound",
                    WorkspaceBindingStatus::Ready => "ready",
                    WorkspaceBindingStatus::Disconnected => "disconnected",
                    WorkspaceBindingStatus::Missing => "missing",
                    WorkspaceBindingStatus::Conflict => "conflict",
                    WorkspaceBindingStatus::Uncertain => "uncertain",
                    WorkspaceBindingStatus::ReconnectRequired => "reconnect required",
                };
                let mut context = format!(
                    "{} · {} · Workspace: {} · {}",
                    project.name,
                    status,
                    binding.workspace_id.as_deref().unwrap_or("Unbound"),
                    binding.cwd.as_deref().unwrap_or("No working directory")
                );
                if let Some(error) = &binding.error {
                    context.push_str(" · Error: ");
                    context.push_str(error);
                }
                context
            }
            None => "No project selected".into(),
        };
        if self.workspace != workspace {
            // Binding changes must not redirect an existing Ask User draft.
            // Keep its exact target until the user explicitly selects another;
            // membership validation rejects it in an incompatible workspace.
            if let Some(target) = self.tab_id().map(str::to_owned) {
                self.tabs.insert(
                    workspace.as_deref().unwrap_or_default().to_owned(),
                    Some(target),
                );
            }
            self.workspace = workspace;
        }
        self.ensure_children();
        self.normalize_focus();
    }

    fn select_tab(&mut self, tab: Option<String>) {
        self.tabs.insert(self.workspace_key(), tab);
        self.ensure_children();
    }

    fn normalize_focus(&mut self) {
        if !self.fields().contains(&self.focus) {
            self.focus = if self.context_only {
                Field::Model
            } else if self.is_list_maker() {
                Field::WorkspaceGoals
            } else {
                Field::Title
            };
            self.follow_focus = true;
        }
    }

    pub fn merge_hierarchy(&mut self, hierarchy: HerdrHierarchy) {
        // An absent Ask User target must remain visibly unavailable, not silently
        // redirect a saved question to another agent.
        self.hierarchy = hierarchy;
        self.ensure_children();
        self.normalize_focus();
    }

    pub fn fields(&self) -> Vec<Field> {
        let mut fields = Vec::new();
        if self.has_task_tabs() {
            fields.push(Field::Mode);
        }
        if self.is_list_maker() {
            fields.push(Field::WorkspaceGoals);
        } else if !self.context_only {
            fields.extend([Field::Title, Field::Description]);
        }
        if !self.context_only && !self.is_list_maker() {
            fields.push(Field::TriggerMode);
            fields.extend([Field::Prerequisite, Field::TogglePrerequisite]);
        }
        if self.task_kind == TaskKind::AgenticLoop {
            fields.extend([
                Field::LoopPattern,
                Field::EndCondition,
                Field::TimeLimit,
                Field::MaxIterations,
            ]);
            match self.loop_pattern {
                AgenticLoopPattern::Monitor => fields.push(Field::PollInterval),
                AgenticLoopPattern::VerifyRepair => {
                    fields.extend([Field::VerificationCommand, Field::VerificationTimeout]);
                }
                AgenticLoopPattern::EscalationFallback => fields.extend([
                    Field::FallbackAgent,
                    Field::FallbackModel,
                    Field::EscalateAfterIterations,
                ]),
                _ => {}
            }
        }
        if self.has_plan_editor() {
            fields.push(Field::NativePlan);
        }
        if self.has_checklist() {
            fields.push(Field::TodoAddPhase);
            if let Some(phase) = self.todo_phases.get(self.selected_phase) {
                fields.extend([
                    Field::TodoPhase,
                    Field::TodoPhaseTitle,
                    Field::TodoRemovePhase,
                    Field::TodoAddItem,
                ]);
                if let Some(item) = phase.items.get(phase.selected_item) {
                    fields.extend([
                        Field::TodoItem,
                        Field::TodoItemContent,
                        Field::TodoAssignment,
                    ]);
                    if item.assigned {
                        fields.extend([
                            Field::TodoInstructions,
                            Field::TodoAgent,
                            Field::TodoModel,
                        ]);
                    }
                    fields.push(Field::TodoRemoveItem);
                }
            }
        }
        if self.has_subagents() {
            fields.push(Field::SubagentAdd);
            if !self.children.is_empty() {
                fields.extend([
                    Field::SubagentSelect,
                    Field::SubagentName,
                    Field::SubagentRole,
                    Field::SubagentTask,
                    Field::SubagentRemove,
                ]);
            }
        }
        if self.requires_target() {
            fields.extend([Field::Tab, Field::Agent]);
        }
        if self.uses_managed_agent() {
            fields.push(Field::ManagedAgent);
        }
        if self.uses_model() {
            fields.push(Field::Model);
        }
        if self.is_list_maker() {
            fields.push(Field::Usage);
            fields.extend([
                Field::TaskPreference(TaskKind::AgenticLoop),
                Field::TaskPreference(TaskKind::PromptUserToCompleteTask),
                Field::TaskPreference(TaskKind::AskUser),
            ]);
        }
        fields.extend([Field::Save, Field::Cancel]);
        fields
    }

    pub(super) fn stop(&self) -> FormStop {
        if self.header_close {
            FormStop::Close
        } else if self.focus == Field::Mode {
            FormStop::Kind(FORM_TASK_KINDS[self.focus_component as usize])
        } else if self.input(self.focus).is_some_and(Input::resize_focused) {
            FormStop::Resize(self.focus)
        } else {
            FormStop::Field(self.focus)
        }
    }

    pub(super) fn focus_stop(&mut self, stop: FormStop) {
        match stop {
            FormStop::Close => {
                self.focus_control(Field::Cancel, 0);
                self.header_close = true;
            }
            FormStop::Kind(kind) => {
                let index = FORM_TASK_KINDS.iter().position(|&tab| tab == kind).expect("task tab");
                self.focus_control(Field::Mode, index as i8);
            }
            FormStop::Resize(field) => {
                self.focus_control(field, 0);
                if let Some(input) = self.input_mut(field) {
                    input.focus_resize();
                }
            }
            FormStop::Field(field) => self.enter_field(field),
        }
    }

    pub(super) fn enabled(&self, field: Field) -> bool {
        match field {
            Field::Save => !self.uncertain && self.validation().is_none(),
            Field::Model => self.assignment().is_none(),
            _ => true,
        }
    }

    pub fn focus_control(&mut self, field: Field, component: i8) {
        if let Some(input) = self.input_mut(self.focus) {
            input.cancel_resize();
        }
        self.header_close = false;
        self.editing = false;
        self.focus = field;
        self.focus_component = component;
        self.follow_focus = true;
    }

    pub fn enter_field(&mut self, field: Field) {
        let component = if field == Field::Mode {
            FORM_TASK_KINDS.iter().position(|&kind| kind == self.task_kind).expect("task tab") as i8
        } else {
            0
        };
        self.focus_control(field, component);
    }

    pub fn select_kind(&mut self, kind: TaskKind) {
        self.task_kind = kind;
        self.enter_field(Field::Mode);
        self.ensure_children();
        if !self.uncertain {
            self.error.clear();
        }
    }

    pub fn input(&self, field: Field) -> Option<&Input> {
        match field {
            Field::Title => Some(&self.title),
            Field::Description => Some(&self.description),
            Field::WorkspaceGoals => self.goals.as_deref().map(|goals| &goals.input),
            Field::EndCondition => Some(&self.end_condition),
            Field::VerificationCommand => Some(&self.verification_command),
            Field::TodoPhaseTitle => self
                .todo_phases
                .get(self.selected_phase)
                .map(|phase| &phase.title),
            Field::TodoItemContent => self.todo_item().map(|item| &item.content),
            Field::TodoInstructions => self.todo_item().map(|item| &item.instructions),
            Field::SubagentName => self.children.get(self.selected_child).map(|c| &c.name),
            Field::SubagentRole => self.children.get(self.selected_child).map(|c| &c.agent),
            Field::SubagentTask => self.children.get(self.selected_child).map(|c| &c.task),
            _ => None,
        }
    }
    pub fn input_mut(&mut self, field: Field) -> Option<&mut Input> {
        match field {
            Field::Title => Some(&mut self.title),
            Field::Description => Some(&mut self.description),
            Field::WorkspaceGoals => self.goals.as_deref_mut().map(|goals| &mut goals.input),
            Field::EndCondition => Some(&mut self.end_condition),
            Field::VerificationCommand => Some(&mut self.verification_command),
            Field::TodoPhaseTitle => self
                .todo_phases
                .get_mut(self.selected_phase)
                .map(|phase| &mut phase.title),
            Field::TodoItemContent => self.todo_item_mut().map(|item| &mut item.content),
            Field::TodoInstructions => self.todo_item_mut().map(|item| &mut item.instructions),
            Field::SubagentName => self.children.get_mut(self.selected_child).map(|c| &mut c.name),
            Field::SubagentRole => self.children.get_mut(self.selected_child).map(|c| &mut c.agent),
            Field::SubagentTask => self.children.get_mut(self.selected_child).map(|c| &mut c.task),
            _ => None,
        }
    }
    pub fn multiline(field: Field) -> bool {
        matches!(
            field,
            Field::Description
                | Field::WorkspaceGoals
                | Field::EndCondition
                | Field::VerificationCommand
                | Field::TodoItemContent
                | Field::TodoInstructions
                | Field::SubagentTask
        )
    }

    pub fn cancel_input_resize(&mut self) {
        if let Some(goals) = &mut self.goals {
            goals.input.cancel_resize();
        }
        for input in [
            &mut self.description,
            &mut self.end_condition,
            &mut self.verification_command,
        ] {
            input.cancel_resize();
        }
        for phase in &mut self.todo_phases {
            for item in &mut phase.items {
                item.content.cancel_resize();
                item.instructions.cancel_resize();
            }
        }
        for child in &mut self.children {
            child.task.cancel_resize();
        }
    }

    pub fn resize_input_key(&mut self, key: crossterm::event::KeyEvent) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};
        if !Self::multiline(self.focus) {
            return false;
        }
        let editing = self.editing;
        let Some(input) = self.input_mut(self.focus) else { return false };
        if input.resizing() && key.code != KeyCode::Esc {
            input.cancel_resize();
            input.focus_resize();
        }
        let adjust = matches!(key.code, KeyCode::Up | KeyCode::Down)
            && (key.modifiers == KeyModifiers::ALT
                || key.modifiers.is_empty() && editing && input.resize_focused());
        if !input.resizing() && !adjust {
            return false;
        }
        let handled = input.resize_key(key);
        self.follow_focus |= handled;
        handled
    }

    pub fn resize_input_mouse(&mut self, mouse: crossterm::event::MouseEvent) -> bool {
        let field = self.focus;
        if Self::multiline(field)
            && self
                .input_mut(field)
                .is_some_and(|input| input.resize_mouse(mouse))
        {
            self.follow_focus |= self.input(field).is_some_and(Input::resize_focused);
            return true;
        }
        false
    }

    pub fn resize(&mut self) {
        if let Some(goals) = &mut self.goals {
            goals.input.invalidate_expansion_viewport();
        }
        for input in [
            &mut self.description,
            &mut self.end_condition,
            &mut self.verification_command,
        ] {
            input.invalidate_expansion_viewport();
        }
        for phase in &mut self.todo_phases {
            for item in &mut phase.items {
                item.content.invalidate_expansion_viewport();
                item.instructions.invalidate_expansion_viewport();
            }
        }
        for child in &mut self.children {
            child.task.invalidate_expansion_viewport();
        }
        self.follow_focus = true;
    }

    pub fn toggle_input_expansion(&mut self, field: Field) {
        if Self::multiline(field) {
            let scroll = usize::from(self.scroll);
            if let Some(input) = self.input_mut(field) {
                let restored = input.toggle_expanded_at(scroll);
                self.focus = field;
                if let Some(scroll) = restored {
                    self.scroll = scroll.min(usize::from(u16::MAX)) as u16;
                }
                self.follow_focus = restored.is_none();
            }
        }
    }
    pub fn maximum(field: Field) -> usize {
        match field {
            Field::Title => 200,
            Field::WorkspaceGoals => herdr_trackr::types::MAX_PROJECT_GOALS_CHARS,
            Field::VerificationCommand => 2_000,
            Field::Description | Field::EndCondition => 5_000,
            // Todo text is retained in full; validation rejects over-limit input visibly.
            Field::TodoPhaseTitle | Field::TodoItemContent | Field::TodoInstructions => usize::MAX,
            Field::SubagentName | Field::SubagentRole | Field::SubagentTask => usize::MAX,
            _ => 100,
        }
    }

    pub fn validation(&self) -> Option<&'static str> {
        if self.has_task_tabs() && self.prerequisite_ids.len() > 64 {
            return Some("At most 64 prerequisites are allowed.");
        }
        if self.has_task_tabs()
            && (self.task_id.is_none() || self.prerequisites_edited)
            && self.prerequisite_ids.iter().any(|id| {
                !self
                    .prerequisite_choices
                    .iter()
                    .any(|choice| choice.id == *id && choice.available)
            })
        {
            return Some("A prerequisite is unavailable. Refresh or remove it.");
        }
        if self.uses_managed_agent()
            && self.managed_agent_id.is_none()
            && !self.preserve_existing_ownership
        {
            return Some("Select a named agent. If there are none, create one in Agents.");
        }
        if self.uses_managed_agent()
            && let Some(id) = self.managed_agent_id
        {
            let Some(agent) = self.managed_agents.iter().find(|agent| agent.id == id) else {
                return Some(
                    "The assigned agent is unavailable. Choose another agent.",
                );
            };
            if self.model.as_deref() != Some(agent.model.as_str()) {
                return Some(
                    "The model doesn't match the agent. Select the agent again.",
                );
            }
        }
        if let Some(goals) = &self.goals {
            match goals.base {
                GoalsBase::Loading => return Some("Loading workspace goals…"),
                GoalsBase::Reopen => return Some("Copy your draft, then reopen Orchestrate to read the current workspace goals."),
                GoalsBase::Ready(_) => {}
            }
            if goals.input.text.chars().count() > Self::maximum(Field::WorkspaceGoals) {
                return Some("Workspace Goals can have up to 10,000 characters.");
            }
        }
        if self.is_list_maker() && !self.images.is_empty() {
            Some("Orchestration doesn't support images. Remove the image markers or create a task.")
        } else if self.description.expanded_len() > Self::maximum(Field::Description) {
            Some("Description exceeds 5000 characters, including image markers.")
        } else if self.has_task_tabs() && self.title.text.trim().is_empty() {
            Some("A title is required.")
        } else if self.task_kind == TaskKind::AgenticLoop
            && self.end_condition.text.trim().is_empty()
        {
            Some("An end condition is required.")
        } else if self.task_kind == TaskKind::AgenticLoop
            && self.loop_pattern == AgenticLoopPattern::VerifyRepair
            && (self.verification_command.text.trim().is_empty()
                || self.verification_command.text.chars().count() > 2_000)
        {
            Some("Enter a verification command of up to 2,000 characters.")
        } else if self.task_kind == TaskKind::AgenticLoop
            && self.loop_pattern == AgenticLoopPattern::VerifyRepair
            && !(5..=300).contains(&self.verification_timeout_seconds)
        {
            Some("Verification timeout must be between 5 and 300 seconds.")
        } else if self.task_kind == TaskKind::AgenticLoop
            && self.loop_pattern == AgenticLoopPattern::EscalationFallback
            && self.fallback_model.is_none()
        {
            Some("A fallback model is required.")
        } else if self.task_kind == TaskKind::AgenticLoop
            && self.loop_pattern == AgenticLoopPattern::EscalationFallback
            && !(1..self.max_iterations).contains(&self.escalate_after_iterations)
        {
            Some("Set the escalation threshold to at least 1 and below the iteration limit.")
        } else if self.has_checklist() && self.model.is_none() {
            Some("An owning OMP model is required.")
        } else if self.is_list_maker() && self.model.is_none() {
            Some("An Orchestrator model is required.")
        } else if self.requires_context() && !self.project_ready {
            Some("Connect the project to a workspace with a working directory.")
        } else if self.requires_target() && self.tab_id().is_none() {
            Some("Select an existing tab for Ask User.")
        } else if self.requires_target()
            && self.tab_id().is_some_and(|id| {
                !self.hierarchy.tabs.iter().any(|item| {
                    item.id == id && Some(&item.workspace_id) == self.workspace.as_ref()
                })
            })
        {
            Some("The selected tab is unavailable in this workspace. Choose another tab.")
        } else if self.requires_target() && self.agent_id().is_none() {
            Some("Select an existing OMP agent for Ask User.")
        } else if self.requires_target()
            && self.agent_id().is_some_and(|id| {
                !self.hierarchy.agents.iter().any(|item| {
                    item.id == id
                        && Some(item.tab_id.as_str()) == self.tab_id()
                        && Some(&item.workspace_id) == self.workspace.as_ref()
                })
            })
        {
            Some("The selected agent is unavailable in this tab. Choose another agent.")
        } else if self.has_subagents() {
            self.subagent_issue().map(|(_, error)| error)
        } else {
            self.has_checklist()
                .then(|| self.todo_validation())
                .flatten()
        }
    }

    fn subagent_issue(&self) -> Option<(Option<usize>, &'static str)> {
        if self.children.is_empty() || self.children.len() > MAX_SUBAGENTS {
            return Some((None, "Add 1–16 subagents or select None to remove the plan."));
        }
        for (index, child) in self.children.iter().enumerate() {
            if let Err(error) = SubagentDefinition::validate_fields(
                &child.name.text, &child.agent.text, &child.task.text,
            ) {
                return Some((Some(index), error));
            }
            if self.children[..index].iter().any(|other| other.name.text == child.name.text) {
                return Some((Some(index), "Give each child a unique name. Names are case-sensitive."));
            }
        }
        None
    }

    pub fn focus_invalid_subagent(&mut self) -> Field {
        if let Some((Some(index), _)) = self.subagent_issue() {
            self.selected_child = index;
            Field::SubagentName
        } else {
            Field::SubagentAdd
        }
    }

    fn todo_validation(&self) -> Option<&'static str> {
        if self.todo_phases.len() > MAX_TODO_PHASES {
            return Some("Todo lists support at most 256 phases.");
        }
        let mut titles = HashSet::new();
        let mut contents = HashSet::new();
        let mut ids = HashSet::new();
        let mut count = 0usize;
        for phase in &self.todo_phases {
            count = count.saturating_add(phase.items.len());
            if phase.items.is_empty() || count > MAX_TODO_ITEMS {
                return Some("Each phase needs at least one item. The whole list can have up to 4,096.");
            }
            let title = phase.title.text.trim();
            if title.is_empty() || title.len() > MAX_TODO_PHASE_BYTES || title.contains('\0') {
                return Some(
                    "Enter a phase title of up to 4,096 UTF-8 bytes, without NUL characters.",
                );
            }
            if !titles.insert(title) {
                return Some("Use unique phase titles. Leading and trailing whitespace doesn't count.");
            }
            if phase.id.is_nil() || !ids.insert(phase.id) {
                return Some("Each phase and item needs a unique, nonzero UUID.");
            }
            for item in &phase.items {
                let content = item.content.text.trim();
                if content.is_empty()
                    || content.len() > MAX_TODO_ITEM_BYTES
                    || content.contains('\0')
                {
                    return Some(
                        "Enter item text of up to 32,768 UTF-8 bytes, without NUL characters.",
                    );
                }
                if !contents.insert(content) {
                    return Some(
                        "Use unique text for each item in the plan. Leading and trailing whitespace doesn't count.",
                    );
                }
                if item.id.is_nil() || !ids.insert(item.id) {
                    return Some("Each phase and item needs a unique, nonzero UUID.");
                }
                if item.assigned {
                    if item.instructions.text.trim().is_empty()
                        || item.instructions.text.chars().count() > 5_000
                    {
                        return Some(
                            "Add instructions for each assigned item (up to 5,000 Unicode characters).",
                        );
                    }
                    if !item.model.as_deref().is_some_and(|model| {
                        model.split_once('/').is_some_and(|(provider, name)| {
                            !provider.is_empty() && !name.is_empty()
                        }) && !model.chars().any(char::is_whitespace)
                    }) {
                        return Some("Choose a model for each assigned item in provider/model format.");
                    }
                }
            }
        }
        None
    }

    pub fn todo_item(&self) -> Option<&TodoItemDraft> {
        let phase = self.todo_phases.get(self.selected_phase)?;
        phase.items.get(phase.selected_item)
    }

    fn todo_item_mut(&mut self) -> Option<&mut TodoItemDraft> {
        let phase = self.todo_phases.get_mut(self.selected_phase)?;
        phase.items.get_mut(phase.selected_item)
    }

    pub fn todo_phases(&self) -> Vec<TodoPhaseDefinition> {
        self.todo_phases
            .iter()
            .map(|phase| TodoPhaseDefinition {
                id: phase.id,
                title: phase.title.text.clone(),
                items: phase
                    .items
                    .iter()
                    .map(|item| TodoItemDefinition {
                        id: item.id,
                        content: item.content.text.clone(),
                        execution: item.assigned.then(|| TodoItemExecution {
                            instructions: item.instructions.text.clone(),
                            agent: item.agent,
                            model: item.model.clone().unwrap_or_default(),
                        }),
                    })
                    .collect(),
            })
            .collect()
    }

    pub fn is_action(field: Field) -> bool {
        Self::is_todo_action(field) || matches!(field, Field::TogglePrerequisite | Field::SubagentAdd | Field::SubagentRemove)
    }

    pub fn prerequisite_toggled(&self) -> bool {
        self.selected_prerequisite.is_some_and(|id| self.prerequisite_ids.contains(&id))
    }

    pub fn action(&mut self, field: Field) {
        match field {
            Field::TogglePrerequisite => {
                if let Some(id) = self.selected_prerequisite {
                    if let Some(index) = self
                        .prerequisite_ids
                        .iter()
                        .position(|selected| *selected == id)
                    {
                        self.prerequisite_ids.remove(index);
                        self.prerequisites_edited = true;
                        self.error.clear();
                    } else if self.prerequisite_ids.len() < 64
                        && self
                            .prerequisite_choices
                            .iter()
                            .any(|choice| choice.id == id && choice.available)
                    {
                        self.prerequisite_ids.push(id);
                        self.prerequisites_edited = true;
                        self.error.clear();
                    } else {
                        self.error = "Select up to 64 available prerequisites.".into();
                    }
                }
            }
            Field::SubagentAdd if self.has_subagents() => {
                if self.children.len() >= MAX_SUBAGENTS {
                    self.error = format!("At most {MAX_SUBAGENTS} subagents may be requested.");
                    return;
                }
                self.children.push(SubagentDraft::default());
                self.selected_child = self.children.len() - 1;
                self.focus = Field::SubagentName;
                if !self.uncertain { self.error.clear(); }
            }
            Field::SubagentRemove if self.has_subagents() && !self.children.is_empty() => {
                self.children.remove(self.selected_child);
                self.selected_child = self.selected_child.min(self.children.len().saturating_sub(1));
                self.focus = if self.children.is_empty() {
                    self.plan = NativePlan::None;
                    Field::NativePlan
                } else {
                    Field::SubagentSelect
                };
                if !self.uncertain { self.error.clear(); }
            }
            _ => self.todo_action(field),
        }
        self.follow_focus = true;
    }

    /// Remove unreferenced attachments in original attachment order and rewrite
    /// every registered occurrence together. Literal marker-like text is untouched.
    pub fn sync_images(&mut self) {
        composer::sync(
            &mut self.description,
            &mut self.images,
            &mut self.image_dimensions,
        );
    }

    pub fn paste(&mut self, text: &str) {
        use herdr_trackr::task_images::parse_image_paths;
        if self.header_close || matches!(self.stop(), FormStop::Resize(_)) {
            return;
        }
        if self.focus == Field::WorkspaceGoals {
            let Some(goals) = &mut self.goals else { return };
            if !goals.editable() || text.is_empty() { return; }
            match super::project_goals::insert_goals(&mut goals.input, text) {
                Ok(()) => {
                    self.error.clear();
                    self.editing = true;
                    self.follow_focus = true;
                }
                Err(error) => self.error = error.into(),
            }
            return;
        }
        // Child fields are native text, never parent image attachments.
        let image_paths = if matches!(self.focus, Field::SubagentName | Field::SubagentRole | Field::SubagentTask) {
            Ok(None)
        } else {
            parse_image_paths(text)
        };
        let paths = match image_paths {
            Ok(paths) => paths,
            Err(error) => {
                self.error = error.to_string();
                return;
            }
        };
        if let Some(paths) = paths {
            if self.is_list_maker() || self.context_only {
                self.error =
                    "To attach images, add them to a task's Description.".into();
                return;
            }
            self.focus = Field::Description;
            self.editing = true;
            self.description.cancel_resize();
            if let Err(error) = composer::import_paths(
                &mut self.description,
                &mut self.images,
                &mut self.image_dimensions,
                &paths,
                Self::maximum(Field::Description),
            ) {
                self.error = error;
                return;
            }
            self.error.clear();
            self.follow_focus = true;
            return;
        }
        let field = self.focus;
        if let Some(input) = self.input_mut(field) {
            input.insert(text, Self::maximum(field), Self::multiline(field));
            self.editing = true;
            self.sync_images();
            if !self.uncertain {
                self.error.clear();
            }
            self.follow_focus = true;
        }
    }

    pub fn is_todo_action(field: Field) -> bool {
        matches!(
            field,
            Field::TodoAddPhase
                | Field::TodoRemovePhase
                | Field::TodoAddItem
                | Field::TodoRemoveItem
        )
    }

    pub fn todo_action(&mut self, field: Field) {
        let total = self
            .todo_phases
            .iter()
            .map(|phase| phase.items.len())
            .sum::<usize>();
        match field {
            Field::TodoAddPhase => {
                if self.todo_phases.len() >= MAX_TODO_PHASES || total >= MAX_TODO_ITEMS {
                    self.error = format!(
                        "At most {MAX_TODO_PHASES} phases and {MAX_TODO_ITEMS} items are allowed."
                    );
                    return;
                }
                self.todo_phases.push(TodoPhaseDraft {
                    id: uuid::Uuid::new_v4(),
                    title: Input::default(),
                    items: vec![TodoItemDraft::new(self.model.clone())],
                    selected_item: 0,
                });
                self.plan = NativePlan::Checklist;
                self.selected_phase = self.todo_phases.len() - 1;
                self.focus = Field::TodoPhaseTitle;
            }
            Field::TodoRemovePhase if self.selected_phase < self.todo_phases.len() => {
                self.todo_phases.remove(self.selected_phase);
                self.selected_phase = self
                    .selected_phase
                    .min(self.todo_phases.len().saturating_sub(1));
                self.focus = if self.todo_phases.is_empty() {
                    Field::TodoAddPhase
                } else {
                    Field::TodoPhase
                };
            }
            Field::TodoAddItem => {
                if total >= MAX_TODO_ITEMS {
                    self.error = format!("At most {MAX_TODO_ITEMS} items are allowed.");
                    return;
                }
                if let Some(phase) = self.todo_phases.get_mut(self.selected_phase) {
                    phase.items.push(TodoItemDraft::new(self.model.clone()));
                    phase.selected_item = phase.items.len() - 1;
                    self.focus = Field::TodoItemContent;
                }
            }
            Field::TodoRemoveItem => {
                if let Some(phase) = self.todo_phases.get_mut(self.selected_phase) {
                    if phase.items.len() <= 1 {
                        self.error = "Each phase needs an item. Delete the phase to remove its last item.".into();
                        return;
                    }
                    phase.items.remove(phase.selected_item);
                    phase.selected_item = phase.selected_item.min(phase.items.len() - 1);
                    self.focus = Field::TodoItem;
                }
            }
            _ => return,
        }
        if !self.uncertain {
            self.error.clear();
        }
        self.follow_focus = true;
    }

    pub fn preference(&self, kind: TaskKind) -> u8 {
        match kind {
            TaskKind::AgenticLoop => self.task_type_preferences.agentic_loop,
            TaskKind::PromptUserToCompleteTask => {
                self.task_type_preferences.prompt_user_to_complete_task
            }
            TaskKind::AskUser => self.task_type_preferences.ask_user,
            TaskKind::Standard => 1,
        }
    }

    fn set_preference(&mut self, kind: TaskKind, value: u8) {
        match kind {
            TaskKind::AgenticLoop => self.task_type_preferences.agentic_loop = value,
            TaskKind::PromptUserToCompleteTask => {
                self.task_type_preferences.prompt_user_to_complete_task = value
            }
            TaskKind::AskUser => self.task_type_preferences.ask_user = value,
            TaskKind::Standard => {}
        }
    }

    pub fn change(&mut self, field: Field, forward: bool, models: &[Model]) {
        let wrap = self.context_only;
        let choose = |current: Option<&str>, choices: &[String], forward: bool| -> Option<String> {
            if let Some(missing) = current.filter(|id| !choices.iter().any(|choice| choice == *id))
            {
                return if forward && wrap {
                    choices.first().cloned()
                } else if forward {
                    Some(missing.to_owned())
                } else {
                    choices.last().cloned()
                };
            }
            if choices.is_empty() {
                return None;
            }
            let index = current
                .and_then(|id| choices.iter().position(|item| item == id))
                .unwrap_or(0);
            let next = if wrap {
                let count = choices.len();
                if forward {
                    (index + 1) % count
                } else {
                    (index + count - 1) % count
                }
            } else if forward {
                (index + 1).min(choices.len() - 1)
            } else {
                index.saturating_sub(1)
            };
            choices.get(next).cloned()
        };
        match field {
            Field::TriggerMode => {
                let current = TaskTriggerMode::ALL
                    .iter()
                    .position(|mode| *mode == self.trigger_mode)
                    .unwrap();
                let next = if forward {
                    (current + 1) % 4
                } else {
                    (current + 3) % 4
                };
                self.trigger_mode = TaskTriggerMode::ALL[next];
            }
            Field::Prerequisite => {
                let index = self
                    .prerequisite_choices
                    .iter()
                    .position(|choice| Some(choice.id) == self.selected_prerequisite)
                    .unwrap_or(0);
                let next = if forward {
                    (index + 1).min(self.prerequisite_choices.len().saturating_sub(1))
                } else {
                    index.saturating_sub(1)
                };
                self.selected_prerequisite =
                    self.prerequisite_choices.get(next).map(|choice| choice.id);
            }
            Field::NativePlan if self.has_plan_editor() => {
                self.plan = self.plan.step(forward);
                self.normalize_focus();
            }
            Field::Mode if self.has_task_tabs() => {
                const KINDS: [TaskKind; 4] = [
                    TaskKind::Standard,
                    TaskKind::AgenticLoop,
                    TaskKind::PromptUserToCompleteTask,
                    TaskKind::AskUser,
                ];
                let index = KINDS
                    .iter()
                    .position(|kind| *kind == self.task_kind)
                    .unwrap_or_default();
                let next = if forward {
                    (index + 1).min(KINDS.len() - 1)
                } else {
                    index.saturating_sub(1)
                };
                self.task_kind = KINDS[next];
                self.ensure_children();
                self.normalize_focus();
            }
            Field::Tab if self.requires_target() => {
                let choices = self
                    .hierarchy
                    .tabs
                    .iter()
                    .filter(|item| Some(&item.workspace_id) == self.workspace.as_ref())
                    .map(|item| item.id.clone())
                    .collect::<Vec<_>>();
                let selected = choose(self.tab_id(), &choices, forward);
                self.select_tab(selected);
            }
            Field::Agent if self.requires_target() => {
                let choices = self
                    .hierarchy
                    .agents
                    .iter()
                    .filter(|item| {
                        Some(item.tab_id.as_str()) == self.tab_id()
                            && Some(&item.workspace_id) == self.workspace.as_ref()
                    })
                    .map(|item| item.id.clone())
                    .collect::<Vec<_>>();
                let selected = choose(self.agent_id(), &choices, forward);
                if let Some(tab) = self.tab_id().map(str::to_owned) {
                    self.agents.insert(tab, selected);
                }
            }
            Field::ManagedAgent if self.uses_managed_agent() => {
                if !self.managed_agents.is_empty() {
                    let current = self
                        .managed_agent_id
                        .and_then(|id| self.managed_agents.iter().position(|agent| agent.id == id));
                    let next = match (current, forward) {
                        (Some(index), true) => (index + 1).min(self.managed_agents.len() - 1),
                        (Some(index), false) => index.saturating_sub(1),
                        (None, _) => 0,
                    };
                    let agent = &self.managed_agents[next];
                    self.managed_agent_id = Some(agent.id);
                    self.model = Some(agent.model.clone());
                }
            }
            Field::Model if self.assignment().is_some() => {}
            Field::Model => {
                let choices = self
                    .model_options(models)
                    .into_iter()
                    .map(|(selector, _)| selector.to_owned())
                    .collect::<Vec<_>>();
                self.model = choose(self.model.as_deref(), &choices, forward);
            }
            Field::FallbackModel => {
                let choices = models
                    .iter()
                    .map(|model| model.selector.clone())
                    .collect::<Vec<_>>();
                self.fallback_model = choose(self.fallback_model.as_deref(), &choices, forward);
            }
            Field::FallbackAgent => {
                let current = SpecialistAgent::ALL
                    .iter()
                    .position(|agent| *agent == self.fallback_agent)
                    .unwrap_or_default();
                let next = if forward {
                    (current + 1).min(SpecialistAgent::ALL.len() - 1)
                } else {
                    current.saturating_sub(1)
                };
                self.fallback_agent = SpecialistAgent::ALL[next];
            }
            Field::SubagentSelect => {
                self.selected_child = if forward {
                    (self.selected_child + 1).min(self.children.len().saturating_sub(1))
                } else {
                    self.selected_child.saturating_sub(1)
                };
            }
            Field::TodoPhase => {
                self.selected_phase = if forward {
                    (self.selected_phase + 1).min(self.todo_phases.len().saturating_sub(1))
                } else {
                    self.selected_phase.saturating_sub(1)
                };
            }
            Field::TodoItem => {
                if let Some(phase) = self.todo_phases.get_mut(self.selected_phase) {
                    phase.selected_item = if forward {
                        (phase.selected_item + 1).min(phase.items.len().saturating_sub(1))
                    } else {
                        phase.selected_item.saturating_sub(1)
                    };
                }
            }
            Field::TodoAssignment => {
                if let Some(item) = self.todo_item_mut() {
                    item.assigned = forward;
                }
            }
            Field::TodoAgent => {
                let Some(step) = self.todo_item_mut() else {
                    return;
                };
                let current = SpecialistAgent::ALL
                    .iter()
                    .position(|agent| *agent == step.agent)
                    .unwrap_or_default();
                let next = if forward {
                    (current + 1).min(SpecialistAgent::ALL.len() - 1)
                } else {
                    current.saturating_sub(1)
                };
                step.agent = SpecialistAgent::ALL[next];
            }
            Field::TodoModel => {
                let choices = self
                    .model_options(models)
                    .into_iter()
                    .map(|(selector, _)| selector.to_owned())
                    .collect::<Vec<_>>();
                let current = self.todo_item().and_then(|item| item.model.clone());
                let selected = choose(current.as_deref(), &choices, forward);
                if let Some(step) = self.todo_item_mut() {
                    step.model = selected;
                }
            }
            Field::LoopPattern => {
                let index = AgenticLoopPattern::ALL
                    .iter()
                    .position(|pattern| *pattern == self.loop_pattern)
                    .expect("loop pattern is listed");
                let next = if forward {
                    (index + 1).min(AgenticLoopPattern::ALL.len() - 1)
                } else {
                    index.saturating_sub(1)
                };
                let pattern = AgenticLoopPattern::ALL[next];
                if pattern != self.loop_pattern {
                    self.loop_pattern = pattern;
                    // Hidden pattern fields remain part of this open draft.
                    // Serialization includes only the currently selected pattern.
                    if pattern == AgenticLoopPattern::EscalationFallback
                        && self.fallback_model.is_none()
                    {
                        self.fallback_model = models.first().map(|model| model.selector.clone());
                    }
                }
                self.normalize_focus();
            }
            Field::TimeLimit => {
                const LIMITS: [u16; 9] = [5, 15, 30, 60, 120, 240, 480, 720, 1_440];
                let index = LIMITS
                    .iter()
                    .position(|limit| *limit == self.time_limit_minutes)
                    .unwrap_or(3);
                let next = if forward {
                    (index + 1).min(LIMITS.len() - 1)
                } else {
                    index.saturating_sub(1)
                };
                self.time_limit_minutes = LIMITS[next];
            }
            Field::MaxIterations => {
                const LIMITS: [u16; 8] = [1, 2, 3, 5, 10, 20, 50, 100];
                let minimum =
                    usize::from(self.loop_pattern == AgenticLoopPattern::EscalationFallback);
                let index = LIMITS
                    .iter()
                    .position(|limit| *limit == self.max_iterations)
                    .unwrap_or(4)
                    .max(minimum);
                let next = if forward {
                    (index + 1).min(LIMITS.len() - 1)
                } else {
                    index.saturating_sub(1).max(minimum)
                };
                self.max_iterations = LIMITS[next];
                if self.loop_pattern == AgenticLoopPattern::EscalationFallback {
                    self.escalate_after_iterations = self
                        .escalate_after_iterations
                        .min(self.max_iterations.saturating_sub(1))
                        .max(1);
                }
            }
            Field::PollInterval => {
                const LIMITS: [u16; 8] = [5, 15, 30, 60, 300, 900, 1_800, 3_600];
                let index = LIMITS
                    .iter()
                    .position(|limit| *limit == self.poll_interval_seconds)
                    .unwrap_or(3);
                let next = if forward {
                    (index + 1).min(LIMITS.len() - 1)
                } else {
                    index.saturating_sub(1)
                };
                self.poll_interval_seconds = LIMITS[next];
            }
            Field::Usage => {
                let index = UsagePolicy::ALL
                    .iter()
                    .position(|policy| *policy == self.usage_policy)
                    .expect("usage policy is listed");
                let next = if forward {
                    (index + 1).min(UsagePolicy::ALL.len() - 1)
                } else {
                    index.saturating_sub(1)
                };
                self.usage_policy = UsagePolicy::ALL[next];
            }
            Field::VerificationTimeout => {
                const LIMITS: [u16; 6] = [5, 15, 30, 60, 120, 300];
                let index = LIMITS
                    .iter()
                    .position(|limit| *limit == self.verification_timeout_seconds)
                    .unwrap_or(3);
                let next = if forward {
                    (index + 1).min(LIMITS.len() - 1)
                } else {
                    index.saturating_sub(1)
                };
                self.verification_timeout_seconds = LIMITS[next];
            }
            Field::EscalateAfterIterations => {
                let maximum = self.max_iterations.saturating_sub(1).max(1);
                self.escalate_after_iterations = if forward {
                    self.escalate_after_iterations
                        .saturating_add(1)
                        .min(maximum)
                } else {
                    self.escalate_after_iterations.saturating_sub(1).max(1)
                };
            }
            Field::TaskPreference(kind) => {
                let current = self.preference(kind);
                let next = if forward {
                    current.saturating_add(1).min(5)
                } else {
                    current.saturating_sub(1)
                };
                self.set_preference(kind, next);
                self.ensure_children();
                self.normalize_focus();
            }
            _ => return,
        }
        if !self.uncertain {
            self.error.clear();
        }
        self.follow_focus = true;
    }

    fn model_options<'a>(&'a self, models: &'a [Model]) -> Vec<(&'a str, &'a str)> {
        let mut choices = models
            .iter()
            .map(|model| (model.selector.as_str(), model.name.as_str()))
            .collect::<Vec<_>>();
        for selector in [self.retained_model.as_deref(), self.model.as_deref()]
            .into_iter()
            .flatten()
            .chain(
                self.todo_phases
                    .iter()
                    .flat_map(|phase| &phase.items)
                    .filter_map(|item| item.model.as_deref()),
            )
        {
            if !choices.iter().any(|(id, _)| *id == selector) {
                choices.insert(0, (selector, "Saved model (unavailable)"));
            }
        }
        choices
    }

    fn empty_target_hint(&self) -> String {
        if !self.project_ready {
            return "Ask User needs a ready workspace connection.".into();
        }
        if let Some(tab) = self.hierarchy.tabs.iter().find(|tab| {
            Some(&tab.workspace_id) == self.workspace.as_ref()
                && self.hierarchy.agents.iter().any(|agent| {
                    agent.workspace_id == tab.workspace_id && agent.tab_id == tab.id
                })
        }) {
            return format!("Choose another tab. “{}” has an OMP agent.", tab.name);
        }
        if self.is_list_maker() {
            "Start an OMP agent in this workspace or set Ask User to Disabled.".into()
        } else {
            "Start an OMP agent in this workspace to use Ask User.".into()
        }
    }

    pub fn selector(
        &self,
        field: Field,
        models: &[Model],
        loading: bool,
    ) -> (String, String, usize, usize) {
        let (selected, options, create): (Option<&str>, Vec<(&str, &str)>, &str) = match field {
            Field::TriggerMode => {
                return (
                    self.trigger_mode.label().into(),
                    format!(
                        "{} entry · {} exit · Prerequisites and pause still apply.",
                        if self.trigger_mode.fifo_entry() {
                            "FIFO"
                        } else {
                            "Connection-only"
                        },
                        if self.trigger_mode.fifo_exit() {
                            "FIFO"
                        } else {
                            "Connection-only"
                        }
                    ),
                    TaskTriggerMode::ALL
                        .iter()
                        .position(|mode| *mode == self.trigger_mode)
                        .unwrap()
                        + 1,
                    TaskTriggerMode::ALL.len(),
                );
            }
            Field::Prerequisite => {
                let index = self
                    .prerequisite_choices
                    .iter()
                    .position(|choice| Some(choice.id) == self.selected_prerequisite);
                return (
                    index
                        .map(|index| {
                            let choice = &self.prerequisite_choices[index];
                            format!(
                                "{} {}{}",
                                if self.prerequisite_ids.contains(&choice.id) {
                                    "[selected]"
                                } else {
                                    "[ ]"
                                },
                                choice.label,
                                if choice.available {
                                    ""
                                } else {
                                    " (unavailable)"
                                }
                            )
                        })
                        .unwrap_or_else(|| "No ordinary tasks available".into()),
                    String::new(),
                    index.map_or(0, |index| index + 1),
                    self.prerequisite_choices.len(),
                );
            }
            Field::Tab => (
                self.tab_id(),
                self.hierarchy
                    .tabs
                    .iter()
                    .filter(|item| Some(&item.workspace_id) == self.workspace.as_ref())
                    .map(|item| (item.id.as_str(), item.name.as_str()))
                    .collect(),
                "No tabs available",
            ),
            Field::Agent => (
                self.agent_id(),
                self.hierarchy
                    .agents
                    .iter()
                    .filter(|item| {
                        Some(item.tab_id.as_str()) == self.tab_id()
                            && Some(&item.workspace_id) == self.workspace.as_ref()
                    })
                    .map(|item| (item.id.as_str(), item.name.as_str()))
                    .collect(),
                if self.tab_id().is_some() {
                    "No OMP agents on this tab"
                } else {
                    "No OMP agent selected"
                },
            ),
            Field::ManagedAgent => {
                let index = self
                    .managed_agent_id
                    .and_then(|id| self.managed_agents.iter().position(|agent| agent.id == id));
                return match (self.managed_agent_id, index) {
                    (_, Some(index)) => {
                        let agent = &self.managed_agents[index];
                        (
                            herdr_trackr::model_catalog::agent_display_label(&agent.name, &agent.model).into_owned(),
                            if agent.paused {
                                "Agent paused"
                            } else {
                                "Agent permitted"
                            }
                            .into(),
                            index + 1,
                            self.managed_agents.len(),
                        )
                    }
                    (Some(id), None) => (
                        format!("Unavailable agent {id}"),
                        "Select an available agent".into(),
                        0,
                        self.managed_agents.len(),
                    ),
                    (None, None) => (
                        if self.preserve_existing_ownership {
                            "Keep current model owner"
                        } else {
                            "Select agent"
                        }
                        .into(),
                        if self.preserve_existing_ownership {
                            "Unchanged unless you select a named agent"
                        } else {
                            if self.managed_agents.is_empty() {
                                "Create an agent in Agents"
                            } else {
                                "Select a named agent"
                            }
                        }
                        .into(),
                        0,
                        self.managed_agents.len(),
                    ),
                };
            }
            Field::Model if self.assignment().is_some() => {
                return (
                    format!("{} (locked)", self.model.as_deref().unwrap_or_default()),
                    String::new(),
                    1,
                    1,
                );
            }
            Field::Model => {
                let choices = self.model_options(models);
                let index = self
                    .model
                    .as_deref()
                    .and_then(|id| choices.iter().position(|(item, _)| *item == id));
                return index
                    .map(|index| {
                        (
                            choices[index].1.to_owned(),
                            choices[index].0.to_owned(),
                            index + 1,
                            choices.len(),
                        )
                    })
                    .unwrap_or_else(|| {
                        (
                            (if loading {
                                "Loading models…"
                            } else {
                                "No available models"
                            })
                            .into(),
                            String::new(),
                            0,
                            choices.len(),
                        )
                    });
            }
            Field::FallbackModel => {
                let mut choices = models
                    .iter()
                    .map(|model| (model.selector.as_str(), model.name.as_str()))
                    .collect::<Vec<_>>();
                if let Some(saved) = self
                    .fallback_model
                    .as_deref()
                    .filter(|saved| !choices.iter().any(|(selector, _)| selector == saved))
                {
                    choices.insert(0, (saved, "Saved model (unavailable)"));
                }
                let index = self
                    .fallback_model
                    .as_deref()
                    .and_then(|id| choices.iter().position(|(item, _)| *item == id));
                return index
                    .map(|index| {
                        (
                            choices[index].1.to_owned(),
                            choices[index].0.to_owned(),
                            index + 1,
                            choices.len(),
                        )
                    })
                    .unwrap_or_else(|| {
                        (
                            (if loading {
                                "Checking which models you can access…"
                            } else {
                                "No models available with your credentials"
                            })
                            .into(),
                            String::new(),
                            0,
                            choices.len(),
                        )
                    });
            }
            Field::TodoModel => {
                let choices = self.model_options(models);
                let selected = self.todo_item().and_then(|item| item.model.as_deref());
                let index =
                    selected.and_then(|id| choices.iter().position(|(item, _)| *item == id));
                return index
                    .map(|index| {
                        (
                            choices[index].1.to_owned(),
                            choices[index].0.to_owned(),
                            index + 1,
                            choices.len(),
                        )
                    })
                    .unwrap_or_else(|| {
                        (
                            (if loading {
                                "Loading models…"
                            } else {
                                "No available models"
                            })
                            .into(),
                            String::new(),
                            0,
                            choices.len(),
                        )
                    });
            }
            Field::TodoAgent => {
                let agent = self.todo_item().map(|item| item.agent).unwrap_or_default();
                let position = SpecialistAgent::ALL
                    .iter()
                    .position(|candidate| *candidate == agent)
                    .unwrap_or_default();
                return (
                    agent.label().into(),
                    agent.as_str().into(),
                    position + 1,
                    SpecialistAgent::ALL.len(),
                );
            }
            Field::FallbackAgent => {
                let position = SpecialistAgent::ALL
                    .iter()
                    .position(|candidate| *candidate == self.fallback_agent)
                    .unwrap_or_default();
                return (
                    self.fallback_agent.label().into(),
                    self.fallback_agent.as_str().into(),
                    position + 1,
                    SpecialistAgent::ALL.len(),
                );
            }
            Field::NativePlan => {
                let (name, index) = match self.plan {
                    NativePlan::None => ("None", 1),
                    NativePlan::Checklist => ("Todo checklist", 2),
                    NativePlan::Subagents => ("Subagents", 3),
                };
                return (name.into(), "Switching keeps both drafts. Only the selected plan is saved. Subagents start when the task runs, not when you save.".into(), index, 3);
            }
            Field::SubagentSelect => {
                return self.children.get(self.selected_child).map(|child| (
                    if child.name.text.is_empty() { "Unnamed child".into() } else { child.name.text.clone() },
                    String::new(), self.selected_child + 1, self.children.len(),
                )).unwrap_or_default();
            }
            Field::TodoPhase => {
                return self
                    .todo_phases
                    .get(self.selected_phase)
                    .map(|phase| {
                        (
                            phase.title.text.clone(),
                            format!("Phase ID: {}", phase.id),
                            self.selected_phase + 1,
                            self.todo_phases.len(),
                        )
                    })
                    .unwrap_or_default();
            }
            Field::TodoItem => {
                return self
                    .todo_phases
                    .get(self.selected_phase)
                    .and_then(|phase| {
                        phase.items.get(phase.selected_item).map(|item| {
                            (
                                item.content.text.clone(),
                                format!("Item ID: {}", item.id),
                                phase.selected_item + 1,
                                phase.items.len(),
                            )
                        })
                    })
                    .unwrap_or_default();
            }
            Field::TodoAssignment => {
                return (
                    if self.todo_item().is_some_and(|item| item.assigned) {
                        "Specialist"
                    } else {
                        "Owning OMP"
                    }
                    .into(),
                    "Items run in order. Choosing a specialist delegates only this item."
                        .into(),
                    if self.todo_item().is_some_and(|item| item.assigned) {
                        2
                    } else {
                        1
                    },
                    2,
                );
            }
            Field::LoopPattern => {
                let index = AgenticLoopPattern::ALL
                    .iter()
                    .position(|pattern| *pattern == self.loop_pattern)
                    .expect("loop pattern is listed");
                return (
                    self.loop_pattern.label().into(),
                    self.loop_pattern.description().into(),
                    index + 1,
                    AgenticLoopPattern::ALL.len(),
                );
            }
            Field::TimeLimit => {
                const LIMITS: [u16; 9] = [5, 15, 30, 60, 120, 240, 480, 720, 1_440];
                let index = LIMITS
                    .iter()
                    .position(|limit| *limit == self.time_limit_minutes)
                    .unwrap_or(3);
                let label = match self.time_limit_minutes {
                    minutes if minutes < 60 => format!("{minutes} minutes"),
                    60 => "1 hour".into(),
                    minutes if minutes % 60 == 0 => format!("{} hours", minutes / 60),
                    minutes => format!("{}h {}m", minutes / 60, minutes % 60),
                };
                return (
                    label,
                    "Pauses and returns to To do at the limit.".into(),
                    index + 1,
                    LIMITS.len(),
                );
            }
            Field::MaxIterations => {
                const LIMITS: [u16; 8] = [1, 2, 3, 5, 10, 20, 50, 100];
                let choices = if self.loop_pattern == AgenticLoopPattern::EscalationFallback {
                    &LIMITS[1..]
                } else {
                    &LIMITS[..]
                };
                let index = choices
                    .iter()
                    .position(|limit| *limit == self.max_iterations)
                    .unwrap_or(if choices.len() == LIMITS.len() { 4 } else { 3 });
                return (
                    format!("{} iterations", self.max_iterations),
                    "Pauses and returns to To do if the end condition is still unmet.".into(),
                    index + 1,
                    choices.len(),
                );
            }
            Field::PollInterval => {
                const LIMITS: [u16; 8] = [5, 15, 30, 60, 300, 900, 1_800, 3_600];
                let index = LIMITS
                    .iter()
                    .position(|limit| *limit == self.poll_interval_seconds)
                    .unwrap_or(3);
                let label = if self.poll_interval_seconds < 60 {
                    format!("{} seconds", self.poll_interval_seconds)
                } else if self.poll_interval_seconds == 60 {
                    "1 minute".into()
                } else if self.poll_interval_seconds < 3_600 {
                    format!("{} minutes", self.poll_interval_seconds / 60)
                } else {
                    "1 hour".into()
                };
                return (
                    label,
                    "How long to wait after each monitoring check.".into(),
                    index + 1,
                    LIMITS.len(),
                );
            }
            Field::VerificationTimeout => {
                const LIMITS: [u16; 6] = [5, 15, 30, 60, 120, 300];
                let index = LIMITS
                    .iter()
                    .position(|limit| *limit == self.verification_timeout_seconds)
                    .unwrap_or(3);
                return (
                    format!("{} seconds", self.verification_timeout_seconds),
                    "Maximum time allowed for each verification command.".into(),
                    index + 1,
                    LIMITS.len(),
                );
            }
            Field::EscalateAfterIterations => {
                let total = self.max_iterations.saturating_sub(1).max(1);
                return (
                    format!("After iteration {}", self.escalate_after_iterations),
                    "One fallback subagent starts on the next iteration.".into(),
                    usize::from(self.escalate_after_iterations),
                    usize::from(total),
                );
            }
            Field::Usage => {
                let index = UsagePolicy::ALL
                    .iter()
                    .position(|policy| *policy == self.usage_policy)
                    .expect("usage policy is listed");
                return (
                    self.usage_policy.label().into(),
                    self.usage_policy.description().into(),
                    index + 1,
                    UsagePolicy::ALL.len(),
                );
            }
            Field::TaskPreference(kind) => {
                let value = self.preference(kind);
                let (label, description) = task_preference_copy(kind, value);
                return (label.into(), description.into(), usize::from(value) + 1, 6);
            }
            _ => return (String::new(), String::new(), 0, 0),
        };
        let detail = if field == Field::Agent && options.is_empty() {
            self.empty_target_hint()
        } else {
            String::new()
        };
        match selected {
            Some(selected) => options
                .iter()
                .position(|(id, _)| *id == selected)
                .map(|index| {
                    (
                        options[index].1.to_owned(),
                        String::new(),
                        index + 1,
                        options.len(),
                    )
                })
                .unwrap_or_else(|| {
                    (
                        format!("{selected} (unavailable)"),
                        detail,
                        options.len() + 1,
                        options.len() + 1,
                    )
                }),
            None if !options.is_empty() => {
                let prompt = if field == Field::Agent {
                    "Select an OMP agent"
                } else {
                    "Select a tab"
                };
                (prompt.into(), detail, 0, options.len())
            }
            None => (create.into(), detail, 0, 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_path_drop_focuses_description_without_changing_the_title() {
        use base64::Engine;
        let data = "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==";
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reference.gif");
        std::fs::write(
            &path,
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap(),
        )
        .unwrap();
        let mut form = Form::new(TaskKind::Standard, None, None, hierarchy(), &[]);
        form.focus = Field::Title;
        form.title = Input::new("Keep this title");
        form.description = Input::new("before after");
        form.description.cursor = 7;
        form.paste(path.to_str().unwrap());
        assert_eq!(form.focus, Field::Description);
        assert_eq!(form.title.text, "Keep this title");
        assert_eq!(
            form.description.expanded_text(),
            "before [Image #1, 1x1] after"
        );
        assert_eq!(form.images[0].data, data);
        assert!(form.error.is_empty());
    }

    #[test]
    fn prerequisite_selection_retains_uuid_across_reorder_type_changes_and_disappearance() {
        let mut own = saved_task();
        let mut first = own.clone();
        first.id = uuid::Uuid::from_u128(2);
        let mut second = first.clone();
        second.id = uuid::Uuid::from_u128(3);
        own.prerequisite_ids = vec![first.id];
        let native = super::super::tests::observed_task(4);
        let mut form = Form::new(TaskKind::Standard, Some(&own), None, hierarchy(), &[]);
        form.merge_prerequisites(&[own.clone(), first.clone(), native, second.clone()]);
        assert_eq!(
            form.prerequisite_choices
                .iter()
                .map(|choice| choice.id)
                .collect::<Vec<_>>(),
            vec![first.id, second.id]
        );
        form.change(Field::Prerequisite, true, &[]);
        form.action(Field::TogglePrerequisite);
        form.change(Field::Mode, true, &[]);
        form.merge_prerequisites(&[second.clone(), own, first.clone()]);
        assert_eq!(form.selected_prerequisite, Some(second.id));
        assert_eq!(form.prerequisite_ids, vec![first.id, second.id]);
        form.merge_prerequisites(&[first.clone()]);
        assert_eq!(form.selected_prerequisite, Some(second.id));
        form.action(Field::TogglePrerequisite);
        assert_eq!(form.prerequisite_ids, vec![first.id]);
    }

    #[test]
    fn prerequisite_selection_caps_additions_but_allows_removal_at_capacity() {
        let tasks: Vec<_> = (1..=65)
            .map(|id| {
                let mut task = saved_task();
                task.id = uuid::Uuid::from_u128(id);
                task
            })
            .collect();
        let mut form = Form::new(TaskKind::Standard, None, None, hierarchy(), &[]);
        form.merge_prerequisites(&tasks);
        for _ in 0..65 {
            form.action(Field::TogglePrerequisite);
            form.change(Field::Prerequisite, true, &[]);
        }
        assert_eq!(
            form.prerequisite_ids,
            tasks[..64].iter().map(|task| task.id).collect::<Vec<_>>()
        );
        form.change(Field::Prerequisite, false, &[]);
        form.action(Field::TogglePrerequisite);
        assert!(!form.prerequisite_ids.contains(&tasks[63].id));
        form.change(Field::Prerequisite, true, &[]);
        form.action(Field::TogglePrerequisite);
        assert!(form.prerequisite_ids.contains(&tasks[64].id));
    }

    #[test]
    fn assignment_label_refreshes_from_raw_roster_name_and_model() {
        let mut agent = herdr_trackr::types::ManagedAgent {
            id: uuid::Uuid::from_u128(1),
            project_id: herdr_trackr::types::DEFAULT_PROJECT_ID,
            name: "Architecture".into(),
            model: String::new(),
            color: "#89b4fa".into(),
            paused: false,
        };
        let mut form = Form::new(TaskKind::Standard, None, None, hierarchy(), &[]);
        form.managed_agent_id = Some(agent.id);
        for (name, model, expected) in [
            ("Architecture", "openai-codex/gpt-6.2-astra", "Architecture (Astra)"),
            ("Engineering", "openai-codex/gpt-6-sol", "Engineering (Sol)"),
            ("Engineering", "openai-codex/gpt-6-luna", "Engineering (Luna)"),
            ("Engineering", "openai-codex/gpt-6.1-terra", "Engineering (Terra)"),
            ("Quality", "provider/custom", "Quality (provider/custom)"),
            ("Quality", "", "Quality"),
        ] {
            agent.name = name.into();
            agent.model = model.into();
            form.merge_managed_agents(std::slice::from_ref(&agent));
            assert_eq!(form.selector(Field::ManagedAgent, &[], false).0, expected);
            assert_eq!(form.assignment(), Some(agent.id));
            assert_eq!(form.managed_agents[0].name, name);
            assert_eq!(form.managed_agents[0].model, model);
            assert_eq!(form.model.as_deref(), Some(model));
        }
    }

    #[test]
    fn named_assignment_locks_model_preserves_kind_drafts_and_rejects_stale_ids() {
        use herdr_trackr::types::ManagedAgent;
        let models = vec![
            Model {
                selector: "provider/one".into(),
                name: "One".into(),
            },
            Model {
                selector: "provider/two".into(),
                name: "Two".into(),
            },
        ];
        let agents = [1, 2].map(|id| ManagedAgent {
            id: uuid::Uuid::from_u128(id),
            project_id: herdr_trackr::types::DEFAULT_PROJECT_ID,
            name: "Same name".into(),
            model: models[1].selector.clone(),
            color: "#89b4fa".into(),
            paused: false,
        });
        let mut saved = saved_task();
        let mut retired = agents[0].clone();
        retired.id = uuid::Uuid::from_u128(3);
        saved.agent_id = Some(retired.id);
        saved.assigned_agent = Some(retired);
        let mut form = Form::new(
            TaskKind::Standard,
            Some(&saved),
            None,
            hierarchy(),
            &models,
        );
        form.project_ready = true;
        assert!(form.managed_agents.is_empty(), "an edited task cannot populate its own assignment picker");
        assert!(form.validation().is_some());
        form.merge_managed_agents(&agents);
        form.change(Field::ManagedAgent, true, &models);
        assert_eq!(form.assignment(), Some(agents[0].id));
        assert_eq!(form.model.as_deref(), Some("provider/two"));
        form.change(Field::Model, false, &models);
        assert_eq!(form.model.as_deref(), Some("provider/two"));
        form.change(Field::ManagedAgent, true, &models);
        assert_eq!(form.assignment(), Some(agents[1].id));
        assert!(form.validation().is_none());
        for kind in [TaskKind::AskUser, TaskKind::PromptUserToCompleteTask] {
            form.task_kind = kind;
            assert_eq!(form.assignment(), None);
            assert!(!form.fields().contains(&Field::ManagedAgent));
        }
        form.task_kind = TaskKind::Standard;
        assert_eq!(form.assignment(), Some(agents[1].id));
        form.merge_managed_agents(&[]);
        assert_eq!(form.assignment(), Some(agents[1].id));
        assert!(
            form.validation().is_some(),
            "disappearing owners must not silently become Shared"
        );
        form.change(Field::ManagedAgent, false, &models);
        assert_eq!(form.assignment(), Some(agents[1].id));
        assert!(form.validation().is_some());
        form.change(Field::Model, false, &models);
        assert_eq!(form.model.as_deref(), Some("provider/two"));
    }

    #[test]
    fn initial_owner_order_survives_toggling_and_roster_refresh_without_null_choice() {
        let models = vec![Model {
            selector: "provider/model".into(),
            name: "Model".into(),
        }];
        let agents = [1, 2, 3].map(|id| herdr_trackr::types::ManagedAgent {
            id: uuid::Uuid::from_u128(id),
            project_id: herdr_trackr::types::DEFAULT_PROJECT_ID,
            name: format!("Owner {id}"),
            model: "provider/model".into(),
            color: "#89b4fa".into(),
            paused: false,
        });
        let mut form = Form::new(TaskKind::Standard, None, None, hierarchy(), &models);
        assert!(form.validation().is_some());
        form.merge_managed_agents(&agents);
        assert_eq!(
            form.assignment(),
            None,
            "roster refresh cannot choose an unrelated owner"
        );
        form.select_managed_agent(agents[1].id);
        assert_eq!(form.assignment(), Some(agents[1].id));
        form.change(Field::ManagedAgent, true, &models);
        assert_eq!(form.assignment(), Some(agents[0].id));
        form.merge_managed_agents(&agents);
        form.change(Field::ManagedAgent, true, &models);
        assert_eq!(form.assignment(), Some(agents[2].id));
        form.change(Field::ManagedAgent, false, &models);
        form.change(Field::ManagedAgent, false, &models);
        form.change(Field::ManagedAgent, false, &models);
        assert_eq!(form.assignment(), Some(agents[1].id));
    }

    #[test]
    fn roster_refresh_cannot_replace_orchestrator_model() {
        let mut form = Form::new_orchestrate(
            uuid::Uuid::from_u128(1),
            uuid::Uuid::from_u128(2),
            Some("provider/orchestrator"),
            hierarchy(),
            &[],
            UsagePolicy::default(),
            TaskTypePreferences::default(),
        );
        form.merge_managed_agents(&[herdr_trackr::types::ManagedAgent {
            id: uuid::Uuid::from_u128(99),
            project_id: herdr_trackr::types::DEFAULT_PROJECT_ID,
            name: "Different owner".into(),
            model: "provider/different".into(),
            color: "#89b4fa".into(),
            paused: false,
        }]);
        assert_eq!(form.model.as_deref(), Some("provider/orchestrator"));
        assert_eq!(form.assignment(), None);
    }

    fn saved_task() -> Task {
        serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Saved task", "description": "Saved description",
            "model": "provider/old", "space_id": "w", "space_name": "Workspace",
            "task_kind": "standard", "task_config": null, "subtasks": [],
            "status": "todo", "execution_state": "idle",
            "execution_error": null, "execution_output": null
        }))
        .unwrap()
    }

    #[test]
    fn workspace_default_and_explicit_selection_preserve_exact_codex_models() {
        let models = vec![
            Model {
                selector: "openai-codex/gpt-6-luna".into(),
                name: "GPT-6-Luna".into(),
            },
            Model {
                selector: "openai-codex/gpt-6-astra".into(),
                name: "GPT-6-Astra".into(),
            },
            Model {
                selector: "openai-codex/gpt-5.6-luna".into(),
                name: "GPT-5.6-Luna".into(),
            },
        ];
        let mut form = Form::new(
            TaskKind::Standard,
            None,
            Some("openai-codex/gpt-6-luna"),
            hierarchy(),
            &models,
        );
        assert_eq!(form.model.as_deref(), Some("openai-codex/gpt-6-luna"));
        let (name, selector, _, _) = form.selector(Field::Model, &models, false);
        assert_eq!(name, "GPT-6-Luna");
        assert_eq!(selector, "openai-codex/gpt-6-luna");
        form.change(Field::Model, true, &models);
        form.change(Field::Model, true, &models);
        assert_eq!(form.model.as_deref(), Some("openai-codex/gpt-5.6-luna"));

        let mut saved = saved_task();
        saved.model = Some("openai-codex/gpt-5.6-luna".into());
        let edited = Form::new(
            TaskKind::Standard,
            Some(&saved),
            Some("openai-codex/gpt-6-luna"),
            hierarchy(),
            &models,
        );
        assert_eq!(edited.model, saved.model);
        let first = Form::new(TaskKind::Standard, None, None, hierarchy(), &models);
        assert_eq!(first.model.as_deref(), Some("openai-codex/gpt-6-luna"));
        let unavailable = Form::new(
            TaskKind::Standard,
            None,
            Some("openai-codex/gpt-6.1-sol"),
            hierarchy(),
            &models,
        );
        assert_eq!(
            unavailable.model.as_deref(),
            Some("openai-codex/gpt-6.1-sol")
        );
        assert_eq!(
            unavailable.selector(Field::Model, &models, false).0,
            "Saved model (unavailable)"
        );
    }

    fn project(workspace: &str) -> Project {
        Project {
            id: uuid::Uuid::from_u128(1),
            name: "Project".into(),
            max_parallel_tasks: 1,
            max_agents: 16,
            workspace_binding: herdr_trackr::types::WorkspaceBinding {
                status: WorkspaceBindingStatus::Ready,
                workspace_id: Some(workspace.into()),
                cwd: Some("/project".into()),
                ..Default::default()
            },
        }
    }

    fn hierarchy() -> HerdrHierarchy {
        serde_json::from_value(serde_json::json!({
            "workspaces": [
                {"id":"w","name":"Workspace","endpoint":"http://127.0.0.1:7777","server_incarnation":"test-incarnation"},
                {"id":"other","name":"Other","endpoint":"http://127.0.0.1:7777","server_incarnation":"test-incarnation"}
            ],
            "tabs": [
                {"id":"t","workspace_id":"w","name":"Tab"},
                {"id":"other-t","workspace_id":"other","name":"Other tab"}
            ],
            "panes": [],
            "agents": [
                {"id":"a","workspace_id":"w","tab_id":"t","pane_id":"p","name":"agent"},
                {"id":"other-a","workspace_id":"other","tab_id":"other-t","pane_id":"other-p","name":"other-agent"}
            ]
        })).unwrap()
    }

    fn new_and_edit(hierarchy: HerdrHierarchy) -> [Form; 2] {
        let task = saved_task();
        [
            Form::new(
                TaskKind::Standard,
                None,
                task.model.as_deref(),
                hierarchy.clone(),
                &[],
            ),
            Form::new(TaskKind::Standard, Some(&task), None, hierarchy, &[]),
        ]
        .map(|mut form| {
            form.inherit_project(Some(&project("w")));
            form
        })
    }

    #[test]
    fn optional_checklist_retains_explicit_empty_and_disabled_drafts() {
        let mut form = Form::new(TaskKind::Standard, None, None, hierarchy(), &[]);
        assert!(!form.has_checklist());
        form.change(Field::NativePlan, true, &[]);
        assert!(form.has_checklist());
        assert!(form.todo_phases().is_empty());
        form.todo_action(Field::TodoAddPhase);
        let phases = form.todo_phases();
        form.change(Field::NativePlan, false, &[]);
        assert!(!form.has_checklist());
        form.change(Field::NativePlan, true, &[]);
        assert_eq!(form.todo_phases(), phases);
        form.todo_action(Field::TodoRemovePhase);
        assert!(form.has_checklist());

        let mut saved = saved_task();
        saved.task_config = Some(TaskConfig::TodoList { phases: Vec::new() });
        let mut edit = Form::new(TaskKind::Standard, Some(&saved), None, hierarchy(), &[]);
        assert!(edit.has_checklist());
        edit.change(Field::Mode, true, &[]);
        assert!(!edit.has_checklist());
        edit.change(Field::Mode, false, &[]);
        assert!(edit.has_checklist());
        assert!(edit.todo_phases().is_empty());
    }

    #[test]
    fn multi_child_editor_retains_invalid_text_selects_the_error_and_enforces_limits() {
        let mut form = Form::new(TaskKind::Standard, None, None, hierarchy(), &[]);
        form.change(Field::NativePlan, true, &[]);
        form.change(Field::NativePlan, true, &[]);
        assert!(form.subagent_issue().is_some());
        for index in 0..MAX_SUBAGENTS {
            form.action(Field::SubagentAdd);
            form.paste(&format!("Child{index}"));
            form.enter_field(Field::SubagentRole);
            form.paste("custom-Role_2");
            form.enter_field(Field::SubagentTask);
            form.paste("/tmp/review.png");
            assert_eq!(form.input(Field::SubagentTask).unwrap().text, "/tmp/review.png");
        }
        assert!(form.subagent_issue().is_none());
        form.action(Field::SubagentAdd);
        assert_eq!(form.children.len(), MAX_SUBAGENTS);
        assert!(!form.error.is_empty());
        *form.input_mut(Field::SubagentName).unwrap() = Input::new("Child0");
        form.change(Field::SubagentSelect, false, &[]);
        assert_eq!(form.focus_invalid_subagent(), Field::SubagentName);
        assert_eq!(form.selected_child, MAX_SUBAGENTS - 1);
        *form.input_mut(Field::SubagentName).unwrap() = Input::new("child0");
        assert!(form.subagent_issue().is_none());
        let too_long = "界".repeat(5_001);
        form.focus = Field::SubagentTask;
        *form.input_mut(Field::SubagentTask).unwrap() = Input::default();
        form.paste(&too_long);
        assert_eq!(form.input(Field::SubagentTask).unwrap().text, too_long);
        assert!(form.subagent_issue().is_some());
        form.change(Field::Mode, true, &[]);
        assert!(!form.fields().contains(&Field::SubagentAdd));
        form.change(Field::Mode, false, &[]);
        assert_eq!(form.input(Field::SubagentTask).unwrap().text, too_long);
    }

    #[test]
    fn todo_drafts_keep_identity_and_hidden_execution_across_navigation_and_errors() {
        let mut form = Form::new(TaskKind::Standard, None, None, hierarchy(), &[]);
        form.inherit_project(Some(&project("w")));
        form.title = Input::new("Release");
        form.model = Some("provider/setup".into());
        super::super::tests::assign_form_owner(&mut form);
        form.todo_action(Field::TodoAddPhase);
        form.todo_phases[0].title = Input::new("Release checks");
        let instructions = format!("  {}\n", "🦀".repeat(4_997));
        for index in 0..7 {
            if index > 0 {
                form.todo_action(Field::TodoAddItem);
            }
            form.todo_item_mut().unwrap().content = Input::new(format!("Check {index}"));
        }
        form.change(Field::TodoItem, false, &[]);
        form.change(Field::TodoAssignment, true, &[]);
        let assigned_id = form.todo_item().unwrap().id;
        form.todo_item_mut().unwrap().instructions = Input::new(instructions.clone());
        form.todo_item_mut().unwrap().agent = SpecialistAgent::Reviewer;
        form.todo_item_mut().unwrap().model = Some("provider/exact".into());
        let before = form.todo_phases();
        form.change(Field::TodoAssignment, false, &[]);
        assert!(form.todo_phases()[0].items[5].execution.is_none());
        form.change(Field::Mode, true, &[]);
        form.error = "Stale revision; refresh before retrying".into();
        let mut retry = form.clone();
        retry.change(Field::Mode, false, &[]);
        retry.change(Field::TodoAssignment, true, &[]);
        assert_eq!(retry.todo_item().unwrap().id, assigned_id);
        assert_eq!(retry.todo_phases(), before);
        assert_eq!(retry.validation(), None);
        let config = TaskConfig::TodoList {
            phases: retry.todo_phases(),
        }
        .normalize()
        .unwrap();
        let TaskConfig::TodoList { phases } = config else {
            unreachable!()
        };
        assert_eq!(
            phases[0].items[5].execution.as_ref().unwrap().instructions,
            instructions
        );
        assert!(phases[0].items[6].execution.is_none());
        let mut saved = saved_task();
        saved.task_kind = TaskKind::Standard;
        saved.task_config = Some(TaskConfig::TodoList { phases });
        let reopened = Form::new(TaskKind::Standard, Some(&saved), None, hierarchy(), &[]);
        assert_eq!(reopened.todo_phases(), before);
        retry.todo_action(Field::TodoRemoveItem);
        assert_eq!(retry.todo_phases()[0].items[5].id, before[0].items[6].id);
    }

    #[test]
    fn todo_authoring_rejects_byte_duplicates_and_count_bounds_without_truncation() {
        let mut form = Form::new(TaskKind::Standard, None, None, hierarchy(), &[]);
        form.inherit_project(Some(&project("w")));
        form.title = Input::new("Checklist");
        form.model = Some("provider/setup".into());
        super::super::tests::assign_form_owner(&mut form);
        assert_eq!(form.validation(), None);
        form.todo_action(Field::TodoAddPhase);
        form.todo_phases[0].title = Input::new("Phase");
        let content = "🦀".repeat(MAX_TODO_ITEM_BYTES / 4);
        form.todo_item_mut().unwrap().content = Input::new(content.clone());
        assert_eq!(form.validation(), None);
        form.input_mut(Field::TodoItemContent).unwrap().insert(
            "x",
            Form::maximum(Field::TodoItemContent),
            true,
        );
        assert_eq!(
            form.todo_item().unwrap().content.text,
            format!("{content}x")
        );
        assert!(form.validation().is_some());
        form.todo_item_mut().unwrap().content = Input::new("Same");
        form.todo_action(Field::TodoAddItem);
        form.todo_item_mut().unwrap().content = Input::new(" Same ");
        assert!(form.validation().is_some());
        form.todo_action(Field::TodoRemoveItem);
        let last_id = form.todo_item().unwrap().id;
        form.todo_action(Field::TodoRemoveItem);
        assert_eq!(form.todo_item().unwrap().id, last_id);
        assert!(!form.error.is_empty());
        for _ in 1..MAX_TODO_ITEMS {
            form.todo_action(Field::TodoAddItem);
        }
        let last_id = form.todo_item().unwrap().id;
        form.todo_action(Field::TodoAddItem);
        assert_eq!(form.todo_item().unwrap().id, last_id);
        assert_eq!(form.todo_phases[0].items.len(), MAX_TODO_ITEMS);
        assert!(!form.error.is_empty());
        form.todo_action(Field::TodoRemovePhase);
        assert!(form.todo_phases().is_empty());
        assert_eq!(form.validation(), None);
    }

    #[test]
    fn unavailable_saved_model_remains_a_bounded_choice_after_switching_away() {
        let models = vec![Model {
            selector: "provider/live".into(),
            name: "Live".into(),
        }];
        for mut form in new_and_edit(HerdrHierarchy::default()) {
            form.change(Field::Model, true, &models);
            assert_eq!(form.model.as_deref(), Some("provider/live"));
            form.change(Field::Model, true, &models);
            assert_eq!(form.model.as_deref(), Some("provider/live"));
            form.change(Field::Model, false, &models);
            assert_eq!(form.model.as_deref(), Some("provider/old"));
            form.change(Field::Model, false, &models);
            assert_eq!(form.model.as_deref(), Some("provider/old"));
        }
    }

    #[test]
    fn new_and_edit_type_round_trips_keep_unsaved_text_and_settings() {
        for mut form in new_and_edit(hierarchy()) {
            form.title = Input::new("Unsaved title");
            form.description = Input::new("First line\nSecond line");
            form.model = Some("provider/chosen".into());
            form.todo_action(Field::TodoAddPhase);
            form.todo_phases[0].title = Input::new("Review");
            form.todo_item_mut().unwrap().content = Input::new("Inspect without losing notes");
            form.todo_item_mut().unwrap().agent = SpecialistAgent::Reviewer;
            form.todo_action(Field::TodoAddItem);
            form.todo_item_mut().unwrap().content = Input::new("Keep the second item");
            let phases = form.todo_phases();
            form.change(Field::Mode, true, &[]);
            assert_eq!(form.task_kind, TaskKind::AgenticLoop);
            form.end_condition = Input::new("User-entered completion condition");
            form.time_limit_minutes = 120;
            form.max_iterations = 20;
            form.change(Field::Mode, true, &[]);
            assert_eq!(form.task_kind, TaskKind::PromptUserToCompleteTask);
            form.change(Field::Mode, true, &[]);
            assert_eq!(form.task_kind, TaskKind::AskUser);
            form.change(Field::Mode, false, &[]);
            form.change(Field::Mode, false, &[]);
            assert_eq!(form.task_kind, TaskKind::AgenticLoop);
            assert_eq!(form.end_condition.text, "User-entered completion condition");
            assert_eq!((form.time_limit_minutes, form.max_iterations), (120, 20));
            form.change(Field::Mode, false, &[]);
            assert_eq!(form.todo_phases(), phases);
            assert_eq!(form.task_kind, TaskKind::Standard);
            assert_eq!(form.title.text, "Unsaved title");
            assert_eq!(form.description.text, "First line\nSecond line");
            assert_eq!(form.model.as_deref(), Some("provider/chosen"));
            assert_eq!(form.workspace.as_deref(), Some("w"));
            assert_eq!(form.tab_id(), Some("t"));
            assert_eq!(form.agent_id(), Some("a"));
        }
    }

    #[test]
    fn project_binding_is_required_without_inferring_historical_or_open_workspaces() {
        let task = saved_task();
        for edit in [None, Some(&task)] {
            let mut form = Form::new(
                TaskKind::Standard,
                edit,
                task.model.as_deref(),
                hierarchy(),
                &[],
            );
            super::super::tests::assign_form_owner(&mut form);
            form.title = Input::new("Keep the draft");
            form.description = Input::new("Unsaved details");
            assert_eq!(form.workspace, None);
            assert!(form.validation().is_some());
            form.merge_hierarchy(hierarchy());
            assert_eq!(form.workspace, None);
            assert!(form.validation().is_some());
            let mut selected = project("other");
            form.inherit_project(Some(&selected));
            assert_eq!(form.validation(), None);
            for status in [
                WorkspaceBindingStatus::Unbound,
                WorkspaceBindingStatus::Disconnected,
                WorkspaceBindingStatus::Missing,
                WorkspaceBindingStatus::Conflict,
                WorkspaceBindingStatus::Uncertain,
                WorkspaceBindingStatus::ReconnectRequired,
            ] {
                selected.workspace_binding.status = status;
                form.inherit_project(Some(&selected));
                form.merge_hierarchy(hierarchy());
                assert!(form.validation().is_some());
            }
            selected.workspace_binding.status = WorkspaceBindingStatus::Ready;
            selected.workspace_binding.cwd = None;
            form.inherit_project(Some(&selected));
            assert!(form.validation().is_some());
            selected.workspace_binding.cwd = Some("/project".into());
            selected.workspace_binding.workspace_id = None;
            form.inherit_project(Some(&selected));
            assert!(form.validation().is_some());
            form.inherit_project(Some(&project("other")));
            assert_eq!(form.workspace.as_deref(), Some("other"));
            assert_eq!(form.validation(), None);
            form.inherit_project(None);
            assert!(form.validation().is_some());
            assert_eq!(form.title.text, "Keep the draft");
            assert_eq!(form.description.text, "Unsaved details");
            assert_eq!(form.model.as_deref(), Some("provider/old"));
        }
    }

    #[test]
    fn empty_ask_user_target_guides_without_redirecting_the_draft() {
        let mut catalog = hierarchy();
        let mut tab = catalog.tabs[0].clone();
        tab.id = "second".into();
        tab.name = "Planning".into();
        catalog.tabs.push(tab);
        catalog.agents[0].tab_id = "second".into();
        let selected = project("w");
        let mut form = Form::new_orchestrate(
            selected.id,
            uuid::Uuid::from_u128(2),
            Some("provider/orchestrator"),
            catalog.clone(),
            &[],
            UsagePolicy::default(),
            TaskTypePreferences::default(),
        );
        form.inherit_project(Some(&selected));
        form.goals.as_mut().unwrap().base = GoalsBase::Ready(1);
        assert!(form.selector(Field::Agent, &[], false).1.contains("Planning"));
        assert_eq!(form.tab_id(), Some("t"));
        assert_eq!(form.agent_id(), None);
        assert!(form.validation().is_some());

        form.change(Field::Tab, true, &[]);
        assert_eq!(form.agent_id(), Some("a"));
        assert!(form.selector(Field::Agent, &[], false).1.is_empty());
        assert_eq!(form.validation(), None);

        catalog.agents[0].tab_id = "missing".into();
        form.merge_hierarchy(catalog.clone());
        let (label, hint, _, _) = form.selector(Field::Agent, &[], false);
        assert!(label.contains("unavailable"));
        assert!(hint.contains("Disabled"));
        assert_eq!(form.agent_id(), Some("a"));
        assert!(form.validation().is_some());

        let mut task = Form::new(TaskKind::AskUser, None, None, catalog, &[]);
        task.inherit_project(Some(&selected));
        let hint = task.selector(Field::Agent, &[], false).1;
        assert!(hint.contains("Start an OMP agent"));
        assert!(!hint.contains("Disabled"));
    }

    #[test]
    fn ask_user_target_choices_stay_inside_the_inherited_project() {
        let mut form = Form::new(TaskKind::AskUser, None, None, hierarchy(), &[]);
        form.title = Input::new("Question");
        form.inherit_project(Some(&project("other")));
        for forward in [false, true] {
            form.change(Field::Tab, forward, &[]);
            form.change(Field::Agent, forward, &[]);
            assert_eq!(form.tab_id(), Some("other-t"));
            assert_eq!(form.agent_id(), Some("other-a"));
            assert_eq!(form.validation(), None);
        }
        let mut moved = hierarchy();
        moved.agents[1].workspace_id = "w".into();
        form.merge_hierarchy(moved);
        assert_eq!(form.agent_id(), Some("other-a"));
        assert!(form.validation().is_some());
        form.merge_hierarchy(hierarchy());
        assert_eq!(form.validation(), None);
    }

    #[test]
    fn rebinding_an_open_ask_user_draft_requires_explicit_target_reselection() {
        let mut form = Form::new(TaskKind::AskUser, None, None, hierarchy(), &[]);
        form.title = Input::new("Question");
        form.inherit_project(Some(&project("w")));
        assert_eq!(form.validation(), None);
        form.inherit_project(Some(&project("other")));
        form.merge_hierarchy(hierarchy());
        assert_eq!(form.workspace.as_deref(), Some("other"));
        assert_eq!(form.tab_id(), Some("t"));
        assert_eq!(form.agent_id(), Some("a"));
        assert!(form.validation().is_some());
        form.change(Field::Tab, false, &[]);
        assert_eq!(form.tab_id(), Some("other-t"));
        assert_eq!(form.agent_id(), Some("other-a"));
        assert_eq!(form.validation(), None);
    }

    #[test]
    fn connection_context_never_requires_or_creates_children() {
        let mut form =
            Form::connection_context(Some("provider/old".into()), HerdrHierarchy::default(), &[]);
        assert!(form.validation().is_some());
        form.inherit_project(Some(&project("w")));
        assert_eq!(form.validation(), None);
        assert!(!form.fields().contains(&Field::Tab));
        assert!(!form.fields().contains(&Field::Agent));
        form.merge_hierarchy(hierarchy());
        assert_eq!(form.tab_id(), None);
        assert_eq!(form.agent_id(), None);
        assert_eq!(form.model.as_deref(), Some("provider/old"));
    }

    #[test]
    fn editing_ask_user_keeps_saved_nondefault_target_across_type_switches() {
        let mut hierarchy = hierarchy();
        let mut tab = hierarchy.tabs[0].clone();
        tab.id = "saved-tab".into();
        hierarchy.tabs.push(tab);
        let mut agent = hierarchy.agents[0].clone();
        agent.id = "saved-agent".into();
        agent.tab_id = "saved-tab".into();
        hierarchy.agents.push(agent);
        let mut task = saved_task();
        task.task_kind = TaskKind::AskUser;
        task.task_config = Some(TaskConfig::AskUser {
            tab_id: "saved-tab".into(),
            agent_id: "saved-agent".into(),
            agent_name: "agent".into(),
        });
        let mut form = Form::new(TaskKind::Standard, Some(&task), None, hierarchy, &[]);
        form.inherit_project(Some(&project("w")));
        assert_eq!(form.tab_id(), Some("saved-tab"));
        assert_eq!(form.agent_id(), Some("saved-agent"));
        assert_eq!(form.validation(), None);
        form.merge_hierarchy(HerdrHierarchy::default());
        assert_eq!(form.tab_id(), Some("saved-tab"));
        assert_eq!(form.agent_id(), Some("saved-agent"));
        assert!(form.validation().is_some());
        form.change(Field::Mode, false, &[]);
        assert_eq!(form.task_kind, TaskKind::PromptUserToCompleteTask);
        form.change(Field::Mode, true, &[]);
        assert_eq!(form.task_kind, TaskKind::AskUser);
        assert_eq!(form.tab_id(), Some("saved-tab"));
        assert_eq!(form.agent_id(), Some("saved-agent"));
        form.merge_hierarchy(self::hierarchy());
        assert_eq!(form.tab_id(), Some("saved-tab"));
        assert_eq!(form.agent_id(), Some("saved-agent"));
        assert!(form.validation().is_some());
    }

    #[test]
    fn loop_pattern_round_trips_preserve_hidden_settings_and_validate_active_fields() {
        let models = vec![
            Model {
                selector: "provider/primary".into(),
                name: "Primary".into(),
            },
            Model {
                selector: "provider/fallback".into(),
                name: "Fallback".into(),
            },
        ];
        let mut form = Form::new(TaskKind::AgenticLoop, None, None, hierarchy(), &models);
        super::super::tests::assign_form_owner(&mut form);
        form.inherit_project(Some(&project("w")));
        form.title = Input::new("Repair until verified");
        form.end_condition = Input::new("The verifier succeeds");
        form.poll_interval_seconds = 900;
        for _ in 0..5 {
            form.change(Field::LoopPattern, true, &models);
        }
        assert_eq!(form.loop_pattern, AgenticLoopPattern::VerifyRepair);
        assert!(form.validation().is_some());
        form.verification_command = Input::new("cargo test\n--workspace");
        form.verification_timeout_seconds = 4;
        assert!(form.validation().is_some());
        form.change(Field::LoopPattern, true, &models);
        assert_eq!(form.validation(), None);
        form.change(Field::LoopPattern, false, &models);
        assert_eq!(form.verification_command.text, "cargo test\n--workspace");
        assert_eq!(form.verification_timeout_seconds, 4);
        assert!(form.validation().is_some());
        form.verification_timeout_seconds = 300;
        assert_eq!(form.validation(), None);

        form.change(Field::LoopPattern, true, &models);
        form.change(Field::LoopPattern, true, &models);
        assert_eq!(form.loop_pattern, AgenticLoopPattern::EscalationFallback);
        form.change(Field::FallbackModel, true, &models);
        form.fallback_agent = SpecialistAgent::Reviewer;
        form.escalate_after_iterations = 4;
        for _ in 0..4 {
            form.change(Field::LoopPattern, false, &models);
        }
        assert_eq!(form.loop_pattern, AgenticLoopPattern::Monitor);
        assert_eq!(form.poll_interval_seconds, 900);
        for _ in 0..4 {
            form.change(Field::LoopPattern, true, &models);
        }
        assert_eq!(form.fallback_model.as_deref(), Some("provider/fallback"));
        assert_eq!(form.fallback_agent, SpecialistAgent::Reviewer);
        assert_eq!(form.escalate_after_iterations, 4);
        assert_eq!(form.validation(), None);
        form.change(Field::LoopPattern, false, &models);
        form.change(Field::LoopPattern, false, &models);
        assert_eq!(form.loop_pattern, AgenticLoopPattern::VerifyRepair);
        assert_eq!(form.verification_command.text, "cargo test\n--workspace");
        assert_eq!(form.verification_timeout_seconds, 300);
        assert_eq!(form.validation(), None);
    }
}
