mod context;
mod summary;

use std::{
    collections::{HashMap, HashSet},
    sync::mpsc::Sender,
};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use herdr_trackr::types::{
    AvailableAgent, ExecutionState, HerdrHierarchy, ManagedAgent, NativeAgentTarget,
    NativeTaskActivity, Project, Status, Task, TaskExecutionActivity, UpdateNativeAgent,
    WorkspaceBindingStatus,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::Color,
    text::Line,
    widgets::{Block, Borders, Paragraph, Wrap},
};
use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

use super::{
    Clipboard,
    input::Input,
    menu_layout,
    models::{Model, RosterOrder},
    network::{Failure, Work},
    view,
};

pub enum Request {
    Create(Value),
    Edit(uuid::Uuid, Value),
    Delete(uuid::Uuid),
    Playback(uuid::Uuid, bool),
}

pub enum NativeRequest {
    Edit(String, UpdateNativeAgent),
    Delete(String, NativeAgentTarget, uuid::Uuid),
    Focus(u64, String, herdr_trackr::types::FocusNativeAgent),
}

pub enum Change {
    Saved(ManagedAgent),
    Deleted(uuid::Uuid),
}

struct Draft {
    id: Option<uuid::Uuid>,
    native: Option<NativeAgent>,
    name_only: bool,
    name: Input,
    color: Input,
    model: Option<String>,
    focus: usize,
    editing_text: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Select(uuid::Uuid),
    SelectNative(usize),
    Details,
    New,
    Edit,
    Delete,
    Playback(uuid::Uuid, bool),
    ProjectPlayback,
    Close,
    LimitFocus(bool),
    ParallelStep(bool),
    CapacityStep(bool),
    Color(bool),
    ColorFocus,
    Field(usize),
    Model(bool),
    Save,
    Cancel,
    HeaderClose,
}

impl Action {
    /// Mouse arrows stay individually clickable; the entire selector is one keyboard stop.
    fn focus_stop(self) -> Self {
        match self {
            Self::Model(_) => Self::Field(1),
            Self::Color(_) => Self::ColorFocus,
            Self::ParallelStep(_) => Self::LimitFocus(true),
            Self::CapacityStep(_) => Self::LimitFocus(false),
            action => action,
        }
    }

    fn overview_slot(self) -> Option<usize> {
        Some(match self.focus_stop() {
            Self::Select(_) | Self::SelectNative(_) => 0,
            Self::New => 1,
            Self::Details => 2,
            Self::Delete => 3,
            Self::Playback(_, _) => 4,
            Self::LimitFocus(true) => 5,
            Self::LimitFocus(false) => 6,
            Self::Close => 7,
            Self::Edit => 8,
            Self::ProjectPlayback => 9,
            _ => return None,
        })
    }
}

const FOCUS_NONE: usize = usize::MAX;
const HEADING_CONTROL_OFFSET: u16 = 1;

fn owned_attempt(task: &Task, agent: &ManagedAgent) -> bool {
    task.native_source.is_none()
        && task.project_id == agent.project_id
        && task.agent_id == Some(agent.id)
        && task.status == Status::Doing
        && task.execution_state == ExecutionState::Running
}

fn agent_activity(agent: &ManagedAgent, tasks: &[Task]) -> &'static str {
    let mut retained = false;
    let mut unknown = false;
    for task in tasks.iter().filter(|task| owned_attempt(task, agent)) {
        retained = true;
        match task.execution_activity {
            Some(TaskExecutionActivity::Running) => {
                return if agent.paused {
                    "Paused · Running"
                } else {
                    "Permitted · Running"
                };
            }
            None => unknown = true,
            Some(TaskExecutionActivity::Paused | TaskExecutionActivity::Waiting) => {}
        }
    }
    match (!agent.paused, retained, unknown) {
        (true, true, true) => "Permitted · Unknown",
        (false, true, true) => "Paused · Unknown",
        (true, true, false) => "Permitted · Armed",
        (false, _, _) => "Paused",
        (true, false, _) => "Permitted · Idle",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NativeKey {
    project: uuid::Uuid,
    endpoint: String,
    durable_id: Option<uuid::Uuid>,
    workspace_id: String,
    server_incarnation: String,
    agent_id: String,
    tab_id: String,
    occupancy_id: Option<uuid::Uuid>,
}

#[derive(Clone, Debug)]
struct NativeAgent {
    key: NativeKey,
    name: String,
    mutable: bool,
    context_eligible: bool,
    model: String,
    activity: Option<NativeTaskActivity>,
}

impl NativeAgent {
    fn status(&self) -> &'static str {
        match self.activity {
            Some(NativeTaskActivity::Working) => "Native · Working",
            Some(NativeTaskActivity::Blocked) => "Native · Blocked",
            Some(NativeTaskActivity::Idle) => "Native · Idle",
            Some(NativeTaskActivity::Offline) => "Native · Offline",
            Some(NativeTaskActivity::Archived) => "Native · Archived",
            None => "Native · Available",
        }
    }
}

/// Only backend-attested ownership can collapse a live pane into a managed row.
pub(super) fn live_display_agent<'a>(
    project: &Project,
    hierarchy: &HerdrHierarchy,
    agents: &'a [ManagedAgent],
    live: &AvailableAgent,
) -> Option<&'a ManagedAgent> {
    let id = live.managed_agent_id?;
    if live.pane_id != live.id || super::focus::workspace(project, hierarchy)? != live.workspace_id {
        return None;
    }
    agents.iter().find(|agent| agent.project_id == project.id && agent.id == id)
}

fn native_agents(
    project: Option<&Project>,
    hierarchy: &HerdrHierarchy,
    tasks: &[Task],
) -> (Vec<NativeAgent>, Vec<(uuid::Uuid, NativeKey)>) {
    let Some(project) = project else {
        return Default::default();
    };
    let binding = &project.workspace_binding;
    let Some(endpoint) = binding.endpoint.as_deref() else {
        return Default::default();
    };
    fn identity(agent: &AvailableAgent) -> (&str, &str) {
        (&agent.id, &agent.tab_id)
    }
    let workspace = hierarchy.workspaces.iter().find(|workspace| {
        binding.status == WorkspaceBindingStatus::Ready
            && binding.workspace_id.as_deref() == Some(workspace.id.as_str())
            && endpoint == workspace.endpoint
            && binding.server_incarnation.as_deref() == Some(workspace.server_incarnation.as_str())
    });
    let live: Vec<_> = hierarchy
        .agents
        .iter()
        .filter(|agent| workspace.is_some_and(|workspace| workspace.id == agent.workspace_id))
        .collect();
    let excluded: HashSet<_> = live
        .iter()
        .filter(|agent| agent.managed_agent_id.is_some())
        .map(|agent| identity(agent))
        .collect();
    let key = |agent: &AvailableAgent| NativeKey {
        project: project.id,
        endpoint: endpoint.to_owned(),
        durable_id: binding.durable_id,
        workspace_id: binding.workspace_id.clone().unwrap_or_default(),
        server_incarnation: binding.server_incarnation.clone().unwrap_or_default(),
        agent_id: agent.id.clone(),
        tab_id: agent.tab_id.clone(),
        occupancy_id: agent.occupancy_id,
    };
    let mut result: Vec<NativeAgent> = Vec::new();
    // A named row hides its pane, but Context still needs the hierarchy's
    // current occupancy to identify public prompts from that exact session.
    let mut managed = Vec::new();
    let mut present = HashSet::new();
    for agent in live {
        if let Some(id) = agent.managed_agent_id && agent.id == agent.pane_id {
            managed.push((id, key(agent)));
        }
        if excluded.contains(&identity(agent)) || !present.insert(agent.id.as_str()) {
            continue;
        }
        result.push(NativeAgent {
            key: key(agent),
            name: agent.name.clone(),
            mutable: agent.native_mutable,
            context_eligible: agent.context_eligible,
            model: String::new(),
            activity: None,
        });
    }
    // Task history enriches exact current runtimes; it never creates inventory.
    // Later observations replace metadata without overriding hierarchy names.
    let mut latest = HashMap::new();
    for task in tasks.iter().filter(|task| task.project_id == project.id) {
        let Some(source) = &task.native_source else {
            continue;
        };
        if source.agent_deleted
            || source.endpoint != endpoint
            || Some(source.workspace_durable_id) != binding.durable_id
            || excluded.contains(&(source.agent_id.as_str(), source.tab_id.as_str()))
        {
            continue;
        }
        if let Some(occupancy) = source.occupancy_id {
            latest.insert((source.agent_id.as_str(), source.tab_id.as_str(), occupancy), task);
        }
    }
    for row in &mut result {
        let Some(occupancy) = row.key.occupancy_id else { continue };
        let Some(task) = latest.get(&(row.key.agent_id.as_str(), row.key.tab_id.as_str(), occupancy)) else {
            continue;
        };
        let Some(source) = &task.native_source else {
            continue;
        };
        row.model = task.model.clone().unwrap_or_default();
        row.activity = Some(source.activity);
    }
    (result, managed)
}

enum RosterRow<'a> {
    Managed(&'a ManagedAgent),
    Native(&'a NativeAgent, usize),
}

fn roster_rows<'a>(
    agents: &'a [ManagedAgent],
    natives: &'a [NativeAgent],
) -> impl DoubleEndedIterator<Item = RosterRow<'a>> + Clone {
    agents.iter().map(RosterRow::Managed).chain(
        natives
            .iter()
            .enumerate()
            .map(|(index, agent)| RosterRow::Native(agent, index)),
    )
}

impl<'a> RosterRow<'a> {
    fn matches_owner(&self, owner: &context::Owner) -> bool {
        match (self, owner) {
            (Self::Managed(a), context::Owner::Managed(project, id)) => a.project_id == *project && a.id == *id,
            (Self::Native(a, _), context::Owner::Native(key)) => a.key == *key,
            _ => false,
        }
    }

    fn inspector(&self, api: &str) -> context::Inspector {
        let owner = match self {
            Self::Managed(a) => context::Owner::Managed(a.project_id, a.id),
            Self::Native(a, _) => context::Owner::Native(a.key.clone()),
        };
        context::Inspector::roster(owner, self.name().to_owned(), api)
    }

    fn name(&self) -> &'a str {
        match self {
            Self::Managed(agent) => &agent.name,
            Self::Native(agent, _) => &agent.name,
        }
    }
    fn label(&self) -> std::borrow::Cow<'a, str> {
        let model = match self {
            Self::Managed(agent) => agent.model.as_str(),
            Self::Native(agent, _) => agent.model.as_str(),
        };
        herdr_trackr::model_catalog::agent_display_label(self.name(), model)
    }
    fn model(&self) -> &str {
        match self {
            Self::Managed(agent) => &agent.model,
            Self::Native(agent, _) => if agent.model.is_empty() { "Not reported" } else { &agent.model },
        }
    }
    fn color(&self) -> Color {
        match self {
            Self::Managed(agent) => color(&agent.color).unwrap_or(PURPLE),
            Self::Native(agent, _) => view::agent_lane_color(Some(&agent.key.agent_id)),
        }
    }
    fn status(&self, tasks: &[Task]) -> &'static str {
        match self {
            Self::Managed(agent) => agent_activity(agent, tasks),
            Self::Native(agent, _) => agent.status(),
        }
    }
    fn paused(&self) -> bool {
        matches!(self, Self::Managed(agent) if agent.paused)
    }
}

#[derive(Default)]
pub struct State {
    pub active: bool,
    selected: Option<uuid::Uuid>,
    selected_native: Option<NativeKey>,
    row_picked: bool,
    // Browsing a row must not switch the dashboard owner or arm its mutations.
    row_cursor: Option<Action>,
    suppress_default_row: bool,
    natives: Vec<NativeAgent>,
    managed_panes: Vec<(uuid::Uuid, NativeKey)>,
    native_binding: Option<(uuid::Uuid, herdr_trackr::types::WorkspaceBinding)>,
    native_dirty: bool,
    hierarchy_unavailable: bool,
    native_reconcile: bool,
    draft: Option<Draft>,
    model_order: RosterOrder,
    focus: usize,
    pending: bool,
    uncertain: bool,
    error: String,
    hits: Vec<(Rect, Action)>,
    button_hits: Vec<Rect>,
    pointer: Option<(u16, u16)>,
    pub(super) context_origin: Option<(u16, u16)>,
    pressed: Option<Action>,
    elapsed_ms: u128,
    project: Option<uuid::Uuid>,
    capacity: Option<u16>,
    parallelism: u16,
    hex_focused: bool,
    palette_available: bool,
    limit_pending: bool,
    limit_uncertain: bool,
    details_open: bool,
    inspector: Option<context::Inspector>,
    context_api: String,
    context_reader: Option<(String, std::path::PathBuf)>,
    summary_hover: Option<Rect>,
    project_playback_requested: bool,
    pub project_playback_available: bool,
}

impl State {
    pub(super) fn for_context_reader(api: &str) -> Self {
        Self {
            context_api: api.to_owned(),
            context_reader: std::env::var_os("TRACKR_CONTEXT_TUI_GRANT_FILE")
                .map(|path| (api.to_owned(), path.into())),
            ..Self::default()
        }
    }

    pub(super) fn set_model_catalog(&mut self, order: RosterOrder, models: &[Model]) {
        self.model_order = order;
        // A New draft may open before discovery finishes. Never replace a selection on refresh.
        if let Some(draft) = &mut self.draft
            && draft.id.is_none() && draft.native.is_none() && draft.model.is_none()
        {
            draft.model = self.model_order.at(models, 0).map(|m| m.selector.clone());
        }
    }

    pub(super) fn reset_selection(&mut self) {
        // Keep operator configuration, not the selection, grants, or sampled contents.
        *self = Self { context_api: std::mem::take(&mut self.context_api),
            context_reader: self.context_reader.take(), ..Self::default() };
    }
}

pub fn color(value: &str) -> Option<Color> {
    let bytes = value.as_bytes();
    if bytes.len() != 7
        || bytes[0] != b'#'
        || !bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
    {
        return None;
    }
    let rgb = u32::from_str_radix(&value[1..], 16).ok()?;
    Some(Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
}

const PASTELS: [&str; 10] = [
    "#89b4fa", "#cba6f7", "#f5c2e7", "#f38ba8", "#fab387", "#f9e2af", "#a6e3a1", "#94e2d5",
    "#89dceb", "#b4befe",
];
const PURPLE: Color = Color::Rgb(137, 112, 180);

fn clipped(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut result = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let next = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + next >= width {
            break;
        }
        result.push(ch);
        used += next;
    }
    if width > 0 {
        result.push('…');
    }
    result
}

fn draw_control(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    rect: Rect,
    text: &str,
    focused: bool,
    pressed: bool,
    enabled: bool,
    compact: bool,
    hovered: bool,
    elapsed_ms: u128,
) {
    let animation = (hovered && enabled).then_some(view::MenuTextAnimation::Neutral);
    let color = if compact && focused {
        view::MENU_SELECTED_BORDER
    } else {
        Color::Reset
    };
    super::menu::scene_button(
        frame,
        scene,
        view::menu_control_line(text, color, animation, elapsed_ms),
        rect,
        super::menu::ButtonState::new(focused, pressed),
        enabled,
        compact,
    );
}

fn project_playback_label(playing: bool) -> &'static str {
    if playing { "⏸ Pause project" } else { "▶ Play project" }
}

impl State {
    pub(super) fn clear_button_press(&mut self) {
        self.pressed = None;
        if let Some(inspector) = &mut self.inspector { inspector.clear_button_press(); }
    }

    pub fn take_project_playback(&mut self) -> bool {
        std::mem::take(&mut self.project_playback_requested)
    }

    pub fn feedback(&mut self, message: &str) {
        self.error = message.to_owned();
    }

    pub fn sync_project(&mut self, project: Option<&Project>) {
        let binding = project.map(|project| (project.id, &project.workspace_binding));
        if self
            .native_binding
            .as_ref()
            .map(|(id, binding)| (*id, binding))
            != binding
        {
            self.native_binding = binding.map(|(id, binding)| (id, binding.clone()));
            self.native_dirty = true;
        }
        self.project = project.map(|project| project.id);
        self.capacity = project.map(|project| project.max_agents);
        self.parallelism = project.map_or(1, |project| project.max_parallel_tasks);
    }

    pub fn receive_project(&mut self, id: uuid::Uuid, result: &Result<Project, Failure>) {
        if self.project != Some(id) || !self.limit_pending {
            return;
        }
        self.limit_pending = false;
        match result {
            Ok(project) if project.id == id => {
                self.capacity = Some(project.max_agents);
                self.parallelism = project.max_parallel_tasks;
                self.limit_uncertain = false;
                self.error.clear();
            }
            Ok(_) => {
                self.limit_uncertain = true;
                self.error =
                    "The reply was for another project. Close Agents and refresh before trying again.".into();
            }
            Err(error) => {
                self.limit_uncertain = error.uncertain;
                self.error = if error.uncertain {
                    format!(
                        "{} Limit change not confirmed. Close Agents and refresh before trying again.",
                        error.message
                    )
                } else {
                    error.message.clone()
                };
            }
        }
    }

    pub fn projects_refreshed(&mut self) {
        if !self.limit_pending && self.limit_uncertain {
            self.limit_uncertain = false;
            self.error.clear();
        }
    }

    fn at_capacity(&self, count: usize) -> bool {
        self.capacity
            .is_some_and(|capacity| count >= usize::from(capacity))
    }

    fn limit_restriction(&self) -> Option<&'static str> {
        if self.pending || self.limit_pending {
            Some("Wait for the current change to finish before adjusting limits.")
        } else if self.limit_uncertain {
            Some("Limit change not confirmed. Close Agents and refresh before trying again.")
        } else if self.project.is_none() {
            Some("Select an available project before changing limits.")
        } else {
            None
        }
    }

    pub fn animation_active(&self) -> bool {
        if let Some(inspector) = &self.inspector {
            return self.active && inspector.animation_active();
        }
        self.active
            && !self.pending
            && self.pointer.is_some_and(|(x, y)| {
                self.button_hits
                    .iter()
                    .chain(self.summary_hover.iter())
                    .any(|rect| view::contains(*rect, x, y))
                    || self.hits.iter().any(|(rect, action)| {
                        matches!(
                            action,
                            Action::Model(_)
                                | Action::Color(_)
                                | Action::ParallelStep(_)
                                | Action::CapacityStep(_)
                        ) && view::contains(*rect, x, y)
                    })
            })
    }

    pub(super) fn renaming(&self) -> bool {
        self.active && self.draft.as_ref().is_some_and(|draft| draft.name_only)
    }

    pub fn header_close_visible(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| !draft.name_only)
    }

    pub fn close_focused(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| draft.focus == 5)
    }

    pub fn open(&mut self) {
        self.active = true;
        self.row_cursor = None;
        self.clear_hits();
        self.details_open = false;
        self.inspector = None;
        self.pointer = None;
        self.context_origin = None;
    }

    pub fn receive(&mut self, result: &Result<Change, Failure>) {
        self.pending = false;
        let close_rename = result.is_ok() && self.draft.as_ref().is_some_and(|draft| draft.name_only);
        if close_rename { self.active = false; }
        match result {
            Ok(change) => {
                // Keep a deleted identity selected but unavailable until the user picks
                // another row. A held Delete key must never cascade to its neighbor.
                self.selected = Some(match change {
                    Change::Saved(agent) => agent.id,
                    Change::Deleted(id) => *id,
                });
                self.selected_native = None;
                self.pointer = None;
                self.draft = None;
                self.uncertain = false;
                self.error.clear();
                self.focus = 0;
                self.row_cursor = None;
            }
            Err(error) => {
                self.uncertain = error.uncertain;
                self.error = if error.uncertain {
                    format!(
                        "{} Change not confirmed. Cancel any edits, close Agents and refresh before trying again.",
                        error.message
                    )
                } else {
                    error.message.clone()
                };
            }
        }
    }
    pub fn clear_hits(&mut self) {
        self.hits.clear();
        self.button_hits.clear();
        self.summary_hover = None;
    }
    pub fn refreshed(&mut self) {
        if !self.pending && self.draft.is_none() && self.uncertain {
            self.uncertain = false;
            self.error.clear();
        }
    }

    pub fn invalidate_native(&mut self) {
        self.native_dirty = true;
    }

    pub fn hierarchy_received(&mut self, available: bool) {
        self.hierarchy_unavailable = !available;
        if available {
            self.native_reconcile = false;
        }
        self.invalidate_native();
    }

    pub fn sync_native(
        &mut self,
        project: Option<&Project>,
        hierarchy: &HerdrHierarchy,
        tasks: &[Task],
    ) {
        if self.native_dirty {
            // A hierarchy/task refresh invalidates index-based mouse hit boxes.
            self.clear_hits();
            let unavailable = HerdrHierarchy::default();
            let hierarchy = if self.hierarchy_unavailable {
                &unavailable
            } else {
                hierarchy
            };
            let (natives, managed) = native_agents(project, hierarchy, tasks);
            self.managed_panes = managed;
            if let Some(Action::SelectNative(index)) = self.row_cursor {
                self.row_cursor = self.natives.get(index).and_then(|previous|
                    natives.iter().position(|agent| agent.key == previous.key)).map(Action::SelectNative);
            }
            self.natives = natives;
            self.native_dirty = false;
        }
    }

    pub(super) fn take_pick(&mut self) -> Option<super::KanbanAgent> {
        if !std::mem::take(&mut self.row_picked) {
            return None;
        }
        if let Some(key) = &self.selected_native {
            Some(super::KanbanAgent::Native(key.agent_id.clone()))
        } else {
            self.selected.map(super::KanbanAgent::Managed)
        }
    }

    /// Reflect another surface's owner without generating input or stealing keyboard focus.
    pub(super) fn reflect_owner(&mut self, owner: &super::KanbanAgent) {
        self.suppress_default_row = true;
        match owner {
            super::KanbanAgent::Managed(id) => {
                self.selected = Some(*id);
                self.selected_native = None;
            }
            super::KanbanAgent::Native(id) => {
                // A passive focus echo that reuses the same pane ID cannot
                // replace the selected occupancy's mutation authority.
                if self.selected_native.as_ref().is_none_or(|key| &key.agent_id != id) {
                    self.selected_native = self.natives.iter()
                        .find(|agent| &agent.key.agent_id == id)
                        .map(|agent| agent.key.clone());
                }
                self.selected = None;
            }
            super::KanbanAgent::Unassigned => {
                self.selected = None;
                self.selected_native = None;
            }
        }
    }

    pub(super) fn hierarchy_available(&self) -> bool {
        !self.hierarchy_unavailable && !self.native_reconcile
    }

    pub(super) fn editing_or_saving(&self) -> bool {
        // Mutation state is shared by roster and lane context actions.
        self.draft.is_some() || self.pending || self.limit_pending
    }


    pub(super) fn context_action(
        &mut self,
        owner: &super::KanbanAgent,
        rename: bool,
        agents: &[ManagedAgent],
        models: &[Model],
        work: &Sender<Work>,
    ) {
        if self.editing_or_saving() || self.uncertain { return; }
        self.selected_native = None;
        self.selected = None;
        self.reflect_owner(owner);
        if self.selected(agents).is_none()
            && (if rename { self.mutable_native() } else { self.deletable_native() }).is_none()
        {
            self.error = "This agent is protected or Trackr could not verify its identity.".into();
            self.open();
            return;
        }
        self.open();
        self.action(if rename { Action::Edit } else { Action::Delete }, agents, models, work);
        if rename && let Some(draft) = &mut self.draft {
            draft.name_only = true;
            draft.editing_text = true;
        }
    }
    fn initialize_selection(&mut self, agents: &[ManagedAgent]) {
        if !self.suppress_default_row && self.selected.is_none() && self.selected_native.is_none() {
            if let Some(agent) = agents.first() {
                self.selected = Some(agent.id);
            } else if let Some(agent) = self.natives.first() {
                self.selected_native = Some(agent.key.clone());
            }
        }
    }

    fn selected_index(&self, agents: &[ManagedAgent]) -> Option<usize> {
        if let Some(key) = &self.selected_native {
            self.natives
                .iter()
                .position(|agent| agent.key == *key)
                .map(|index| agents.len() + index)
        } else {
            self.selected
                .and_then(|id| agents.iter().position(|agent| agent.id == id))
        }
    }

    fn select_index(&mut self, index: usize, agents: &[ManagedAgent]) {
        self.row_cursor = None;
        if let Some(agent) = agents.get(index) {
            self.selected = Some(agent.id);
            self.selected_native = None;
            self.row_picked = true;
        } else if let Some(agent) = index
            .checked_sub(agents.len())
            .and_then(|index| self.natives.get(index))
        {
            self.selected_native = Some(agent.key.clone());
            self.selected = None;
            self.row_picked = true;
        }
    }

    fn selected<'a>(&self, agents: &'a [ManagedAgent]) -> Option<&'a ManagedAgent> {
        if self.selected_native.is_some() {
            return None;
        }
        self.selected
            .and_then(|id| agents.iter().find(|agent| agent.id == id))
    }

    fn mutable_native(&self) -> Option<&NativeAgent> {
        self.deletable_native().filter(|agent| agent.mutable)
    }

    fn deletable_native(&self) -> Option<&NativeAgent> {
        let key = self.selected_native.as_ref()?;
        if !self.native_key_in_scope(key) { return None; }
        self.natives.iter().find(|agent| &agent.key == key)
    }

    fn native_key_in_scope(&self, key: &NativeKey) -> bool {
        self.native_binding.as_ref().is_some_and(|(project, binding)| {
            !self.native_dirty
                && self.hierarchy_available()
                && key.occupancy_id.is_some()
                && self.project == Some(key.project)
                && *project == key.project
                && binding.status == WorkspaceBindingStatus::Ready
                && binding.endpoint.as_deref() == Some(key.endpoint.as_str())
                && binding.durable_id == key.durable_id
                && binding.workspace_id.as_deref() == Some(key.workspace_id.as_str())
                && binding.server_incarnation.as_deref() == Some(key.server_incarnation.as_str())
        })
    }

    fn context_rows<'a>(&'a self, agents: &'a [ManagedAgent]) -> impl DoubleEndedIterator<Item = RosterRow<'a>> + Clone {
        roster_rows(agents, &self.natives).filter(move |row| match row {
            RosterRow::Managed(agent) => self.project == Some(agent.project_id),
            RosterRow::Native(agent, _) => agent.context_eligible && agent.key.durable_id.is_some() && self.native_key_in_scope(&agent.key),
        })
    }

    fn selected_context_row<'a>(&'a self, agents: &'a [ManagedAgent]) -> Option<RosterRow<'a>> {
        self.context_rows(agents).find(|row| match row {
            RosterRow::Managed(a) => self.selected_native.is_none() && self.selected == Some(a.id),
            RosterRow::Native(a, _) => self.selected_native.as_ref() == Some(&a.key),
        })
    }

    pub(super) fn task_context_available(&self, agents: &[ManagedAgent]) -> bool {
        // Pinned task history needs no live owner. Disable entry only for a workspace
        // populated exclusively by native agents outside the Context roster.
        self.natives.is_empty() || self.context_rows(agents).next().is_some()
    }

    fn native_current(&self, target: &NativeAgent) -> bool {
        self.mutable_native()
            .is_some_and(|agent| agent.key == target.key && agent.name == target.name)
    }

    pub(super) fn send_native(&mut self, project: uuid::Uuid, request: NativeRequest, work: &Sender<Work>) {
        if self.pending || self.uncertain {
            return;
        }
        match work.send(Work::NativeAgent(project, request)) {
            Ok(()) => {
                self.pending = true;
                self.error.clear();
            }
            Err(_) => self.error = "The API worker stopped. Restart the dashboard.".into(),
        }
    }

    pub fn receive_native(&mut self, result: &Result<HerdrHierarchy, Failure>) {
        self.pending = false;
        if result.is_ok() && self.draft.as_ref().is_some_and(|draft| draft.name_only) {
            self.active = false;
        }
        match result {
            Ok(_) => {
                self.pointer = None;
                self.draft = None;
                self.uncertain = false;
                self.error.clear();
                self.focus = 0;
                self.row_cursor = None;
            }
            Err(error) => {
                self.uncertain = error.uncertain;
                self.native_reconcile |= error.uncertain;
                self.error = if error.uncertain {
                    format!(
                        "{} Change not confirmed. Trackr requested an update from Herdr. Cancel any edits and check the agent before trying again.",
                        error.message
                    )
                } else {
                    error.message.clone()
                };
            }
        }
    }
    pub(super) fn send(&mut self, request: Request, work: &Sender<Work>) {
        if self.pending || self.uncertain {
            return;
        }
        match work.send(Work::ManagedAgent(request)) {
            Ok(()) => {
                self.pending = true;
                self.error.clear();
            }
            Err(_) => self.error = "The API worker stopped. Restart the dashboard.".into(),
        }
    }

    fn action(
        &mut self,
        action: Action,
        agents: &[ManagedAgent],
        models: &[Model],
        work: &Sender<Work>,
    ) {
        if self.pending {
            if matches!(
                action,
                Action::LimitFocus(_) | Action::ParallelStep(_) | Action::CapacityStep(_)
            ) {
                self.error =
                    "Wait for the current change to finish before adjusting limits.".into();
            }
            return;
        }
        if matches!(
            action,
            Action::New | Action::Edit | Action::Delete | Action::Close | Action::Cancel
        ) {
            self.pointer = None;
        }
        match action {
            Action::Select(id) => {
                if !agents.iter().any(|agent| agent.id == id) { return; }
                self.row_cursor = None;
                self.selected_native = None;
                self.selected = Some(id);
                self.row_picked = true;
                self.focus = 0;
                self.details_open = true;
            }
            Action::SelectNative(index) => {
                if let Some(agent) = self.natives.get(index) {
                    self.row_cursor = None;
                    self.selected_native = Some(agent.key.clone());
                    self.selected = None;
                    self.row_picked = true;
                    self.focus = 0;
                    self.details_open = true;
                }
            }
            Action::Details => self.inspect_selected(agents),
            Action::ProjectPlayback => {
                self.focus = 9;
                if self.draft.is_none()
                    && self.project.is_some()
                    && self.project_playback_available
                {
                    self.project_playback_requested = true;
                }
            }
            Action::New | Action::Edit => {
                self.hex_focused = false;
                if matches!(action, Action::New) && self.at_capacity(agents.len()) {
                    self.error =
                        "This project is at its agent limit. Raise the limit to add another agent."
                            .into();
                    return;
                }
                let native = if matches!(action, Action::Edit) && self.selected_native.is_some() {
                    let Some(agent) = self.mutable_native() else {
                        return;
                    };
                    Some(agent.clone())
                } else {
                    None
                };
                let edit = if matches!(action, Action::Edit) && native.is_none() {
                    let Some(agent) = self.selected(agents) else {
                        return;
                    };
                    Some(agent)
                } else {
                    None
                };
                self.draft = Some(Draft {
                    id: edit.map(|agent| agent.id),
                    native: native.clone(),
                    name_only: false,
                    name: Input::new(
                        native
                            .as_ref()
                            .map(|agent| agent.name.clone())
                            .or_else(|| edit.map(|agent| agent.name.clone()))
                            .unwrap_or_default(),
                    ),
                    color: Input::new(
                        edit.map(|agent| agent.color.clone())
                            .unwrap_or_else(|| "#89b4fa".into()),
                    ),
                    model: edit.map(|agent| agent.model.clone())
                        .or_else(|| self.model_order.at(models, 0).map(|m| m.selector.clone())),
                    focus: 0,
                    editing_text: false,
                });
                self.clear_hits();
                self.error.clear();
                self.uncertain = false;
            }
            Action::Delete => {
                if self.draft.is_some() || self.uncertain {
                    return;
                }
                if let Some(agent) = self.deletable_native() {
                    let request = NativeRequest::Delete(
                        agent.key.agent_id.clone(),
                        NativeAgentTarget {
                            workspace_id: agent.key.workspace_id.clone(),
                            tab_id: agent.key.tab_id.clone(),
                            expected_name: agent.name.clone(),
                        },
                        agent.key.occupancy_id.expect("guarded live selection"),
                    );
                    self.send_native(agent.key.project, request, work);
                } else if let Some(agent) = self.selected(agents) {
                    self.send(Request::Delete(agent.id), work);
                }
            }
            Action::Playback(id, playing) => {
                if self.draft.is_none()
                    && self
                        .selected(agents)
                        .is_some_and(|agent| agent.id == id && agent.paused == playing)
                {
                    self.send(Request::Playback(id, playing), work);
                }
            }
            Action::LimitFocus(parallel) => {
                self.focus = if parallel { 5 } else { 6 };
            }
            Action::ParallelStep(forward) | Action::CapacityStep(forward) => {
                if self.draft.is_some() {
                    return;
                }
                let parallel = matches!(action, Action::ParallelStep(_));
                if !parallel && self.capacity.is_none() {
                    return;
                }
                self.focus = if parallel { 5 } else { 6 };
                if let Some(reason) = self.limit_restriction() {
                    self.error = reason.into();
                    return;
                }
                let Some(id) = self.project else { return };
                let current = if parallel {
                    self.parallelism
                } else {
                    let Some(capacity) = self.capacity else {
                        return;
                    };
                    capacity
                };
                let maximum = if parallel { 16 } else { u16::MAX };
                let next = if forward {
                    current.saturating_add(1).min(maximum)
                } else {
                    current.saturating_sub(1).max(1)
                };
                if next == current {
                    self.error = if parallel {
                        "Project concurrency must be between 1 and 16."
                    } else {
                        "The project agent limit must be between 1 and 65,535."
                    }
                    .into();
                    return;
                }
                if !parallel && usize::from(next) < agents.len() {
                    self.error =
                        "The limit cannot be lower than the number of managed agents in this project.".into();
                    return;
                }
                let request = if parallel {
                    Work::ProjectParallelism(id, next)
                } else {
                    Work::ProjectAgentLimit(id, next)
                };
                match work.send(request) {
                    Ok(()) => {
                        self.limit_pending = true;
                        self.error.clear();
                    }
                    Err(_) => self.error = "The API worker stopped. Restart the dashboard.".into(),
                }
            }
            Action::Color(forward) => {
                if let Some(draft) = &mut self.draft {
                    let current = PASTELS.iter().position(|color| *color == draft.color.text);
                    let next = match current {
                        Some(index) => {
                            (index + if forward { 1 } else { PASTELS.len() - 1 }) % PASTELS.len()
                        }
                        None => {
                            if forward {
                                0
                            } else {
                                PASTELS.len() - 1
                            }
                        }
                    };
                    draft.color = Input::new(PASTELS[next]);
                    draft.focus = 2;
                    self.hex_focused = false;
                }
            }
            Action::Close => {
                self.active = false;
                self.hits.clear();
            }
            Action::Cancel | Action::HeaderClose => {
                if self.draft.as_ref().is_some_and(|draft| draft.name_only) {
                    self.active = false;
                }
                self.draft = None;
                self.clear_hits();
                self.uncertain = false;
                self.error.clear();
                self.focus = 0;
            }
            Action::ColorFocus => {
                if let Some(draft) = &mut self.draft {
                    draft.focus = 2;
                    self.hex_focused = false;
                }
            }
            Action::Field(index) => {
                self.hex_focused = index == 2;
                if let Some(draft) = &mut self.draft {
                    draft.focus = index;
                    draft.editing_text = index == 0 || index == 2;
                }
            }
            Action::Model(forward) => {
                if let Some(draft) = &mut self.draft {
                    draft.focus = 1;
                    if let Some(next) = self.model_order.step(models, draft.model.as_deref(), forward) {
                        draft.model.get_or_insert_with(String::new).clone_from(&next.selector);
                    }
                }
            }
            Action::Save => {
                if self.uncertain { return; }
                let Some(draft) = &self.draft else {
                    return;
                };
                if draft.name_only && draft.name.text.trim() != draft.name.text {
                    self.error = "Remove whitespace from the start or end of the name.".into();
                    return;
                }
                if let Some(agent) = &draft.native {
                    if !self.native_current(agent) {
                        self.error = "This native agent changed or can no longer be renamed. Cancel and check the updated agent list.".into();
                        return;
                    }
                    let name = draft.name.text.as_str();
                    if name.is_empty()
                        || name.chars().count() > 512
                        || name.chars().any(char::is_control)
                    {
                        self.error =
                            "Enter a name of 1–512 characters without control characters.".into();
                        return;
                    }
                    let request = NativeRequest::Edit(
                        agent.key.agent_id.clone(),
                        UpdateNativeAgent {
                            workspace_id: agent.key.workspace_id.clone(),
                            tab_id: agent.key.tab_id.clone(),
                            expected_name: agent.name.clone(),
                            expected_occupancy_id: agent.key.occupancy_id.expect("guarded live selection"),
                            name: name.to_owned(),
                        },
                    );
                    self.send_native(agent.key.project, request, work);
                    return;
                }
                if draft.id.is_none() && self.at_capacity(agents.len()) {
                    self.error = "This project is at its agent limit. Cancel and raise the limit to add another agent.".into();
                    return;
                }
                let name = draft.name.text.trim();
                let color = draft.color.text.as_str();
                if name.is_empty()
                    || name.chars().count() > 100
                    || name.chars().any(char::is_control)
                {
                    self.error =
                        "Enter a name of 1–100 characters without control characters.".into();
                    return;
                }
                if draft.name_only {
                    let Some(agent) = draft.id.and_then(|id| agents.iter().find(|agent|
                        agent.id == id && Some(agent.project_id) == self.project))
                    else {
                        self.error = "This agent is no longer available in this workspace.".into();
                        return;
                    };
                    self.send(Request::Edit(agent.id, json!({
                        "name": name, "model": agent.model, "color": agent.color
                    })), work);
                    return;
                }
                if self::color(color).is_none() {
                    self.error = "Color must be lowercase #rrggbb, such as #89b4fa.".into();
                    return;
                }
                let Some(model) = &draft.model else {
                    self.error =
                        "Select a model. If none loaded, close Agents and refresh."
                            .into();
                    return;
                };
                if !models.iter().any(|available| available.selector == *model) {
                    self.error = "Choose a model you have credentials for.".into();
                    return;
                }
                let body = json!({"name": name, "model": model, "color": color});
                let request = if let Some(id) = draft.id {
                    Request::Edit(id, body)
                } else {
                    Request::Create(body)
                };
                self.send(request, work);
            }
        }
    }

    fn focus_stops(&self) -> impl Iterator<Item = (Rect, Action)> + Clone + '_ {
        let mut remaining = self.hits.as_slice();
        std::iter::from_fn(move || loop {
            let (&(mut area, first), tail) = remaining.split_first()?;
            remaining = tail;
            let stop = first.focus_stop();
            while let Some((&(rect, next), tail)) = remaining.split_first() {
                if next.focus_stop() != stop { break; }
                if !rect.is_empty() {
                    area = if area.is_empty() { rect } else { area.union(rect) };
                }
                remaining = tail;
            }
            if !area.is_empty() { return Some((area, stop)); }
        })
    }

    fn row_target(&self) -> Option<Action> {
        self.row_cursor.or_else(|| self.selected.map(Action::Select)).or_else(|| {
            let key = self.selected_native.as_ref()?;
            self.natives.iter().position(|agent| agent.key == *key).map(Action::SelectNative)
        })
    }

    fn cursor_index(&self, agents: &[ManagedAgent]) -> Option<usize> {
        match self.row_cursor {
            Some(Action::Select(id)) => agents.iter().position(|agent| agent.id == id),
            Some(Action::SelectNative(index)) if index < self.natives.len() => Some(agents.len() + index),
            None => self.selected_index(agents),
            _ => None,
        }
    }

    fn page_rows(&mut self, forward: bool, agents: &[ManagedAgent]) {
        let page = self.hits.iter().filter(|(_, action)|
            matches!(action, Action::Select(_) | Action::SelectNative(_))).count();
        if page == 0 { return; }
        let Some(last) = (agents.len() + self.natives.len()).checked_sub(1) else { return; };
        let current = self.cursor_index(agents).unwrap_or(0);
        let index = if forward { current.saturating_add(page) } else { current.saturating_sub(page) }
            .min(last);
        let target = agents.get(index).map_or_else(|| Action::SelectNative(index - agents.len()),
            |agent| Action::Select(agent.id));
        self.focus_action(target);
    }

    fn focused_action(&self) -> Option<Action> {
        if let Some(draft) = &self.draft {
            return Some(match draft.focus {
                0 | 1 => Action::Field(draft.focus),
                2 if self.hex_focused => Action::Field(2),
                2 => Action::ColorFocus,
                3 => Action::Save,
                4 => Action::Cancel,
                5 => Action::HeaderClose,
                _ => return None,
            });
        }
        if self.focus == 0 { return self.row_target(); }
        self.hits.iter().find(|(rect, action)| !rect.is_empty() && action.overview_slot() == Some(self.focus))
            .map(|(_, action)| action.focus_stop())
    }

    fn focus_action(&mut self, action: Action) {
        let action = action.focus_stop();
        if let Some(draft) = &mut self.draft {
            self.hex_focused = action == Action::Field(2);
            draft.editing_text = false;
            draft.focus = match action {
                Action::Field(index) => index,
                Action::ColorFocus => 2,
                Action::Save => 3,
                Action::Cancel => 4,
                Action::HeaderClose => 5,
                _ => return,
            };
        } else if let Some(slot) = action.overview_slot() {
            self.focus = slot;
            if slot == 0 { self.row_cursor = Some(action); }
        }
    }

    fn move_focus(&mut self, code: KeyCode) {
        let next = {
            let focused = self.focused_action();
            let mut stops = self.focus_stops();
            let current = stops.clone().position(|(_, action)| Some(action) == focused);
            view::directional_index(stops.clone().map(|(rect, _)| rect), current, code)
                .and_then(|index| stops.nth(index)).map(|(_, action)| action)
        };
        if let Some(action) = next { self.focus_action(action); }
    }

    fn focus_is_visible(&self, focus: usize) -> bool {
        self.hits.iter().any(|(rect, action)| !rect.is_empty() && action.overview_slot() == Some(focus))
    }

    fn focus_is_reachable(&self, focus: usize, agents: &[ManagedAgent]) -> bool {
        let action = match focus {
            1 => Action::New,
            2 => Action::Details,
            8 => Action::Edit,
            3 => Action::Delete,
            7 => Action::Close,
            _ => return self.focus_is_visible(focus),
        };
        self.button_enabled(action, agents)
    }

    fn fallback_focus(&self) -> usize {
        [8, 4, 2, 1, 7, 0, 5, 6, 9]
            .into_iter()
            .find(|focus| self.focus_is_visible(*focus))
            .unwrap_or(FOCUS_NONE)
    }

    pub fn key(
        &mut self,
        key: KeyEvent,
        agents: &[ManagedAgent],
        models: &[Model],
        work: &Sender<Work>,
        clipboard: &mut Clipboard,
    ) {
        if self.inspector.is_some() {
            if self.refresh_context_choices(agents) {
                let exit = self.inspector.as_mut().unwrap().key(key, clipboard);
                self.context_exit(exit, agents);
            }
            return;
        }
        if self.pending {
            return;
        }
        if key.code == KeyCode::Esc {
            self.action(
                if self.draft.is_some() {
                    Action::Cancel
                } else {
                    Action::Close
                },
                agents,
                models,
                work,
            );
            return;
        }
        if let Some(draft) = &mut self.draft {
            if let Some(forward) = view::selector_adjustment(key)
                && !self.uncertain
                && (draft.focus == 1
                    || draft.focus == 2
                        && !self.hex_focused
                        && self.palette_available)
            {
                let action = if draft.focus == 1 {
                    Action::Model(forward)
                } else {
                    Action::Color(forward)
                };
                if self.hits.iter().any(|(rect, hit)| !rect.is_empty() && *hit == action) {
                    self.action(action, agents, models, work);
                }
                return;
            }
            if draft.focus == 2
                && !self.uncertain
                && key.modifiers == KeyModifiers::ALT
                && matches!(key.code, KeyCode::Left | KeyCode::Right)
            {
                let hex = self.hex_focused;
                self.action(
                    Action::Color(key.code == KeyCode::Right),
                    agents,
                    models,
                    work,
                );
                self.hex_focused = hex;
                return;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('s' | 'S'))
            {
                self.action(Action::Save, agents, models, work);
                return;
            }
            if key.modifiers.is_empty()
                && matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down)
            {
                let editing = draft.editing_text && matches!(key.code, KeyCode::Left | KeyCode::Right)
                    && (draft.focus == 0 || draft.focus == 2 && self.hex_focused);
                if !editing {
                    self.move_focus(key.code);
                    return;
                }
            }
            if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
                // Tab can also reveal fields in a vertically scrolled editor.
                let forward = key.code == KeyCode::Tab && !key.modifiers.contains(KeyModifiers::SHIFT);
                let slots = [Action::Field(0), Action::Field(1), Action::ColorFocus, Action::Field(2),
                    Action::Save, Action::Cancel, Action::HeaderClose];
                let full = !draft.name_only && draft.native.is_none();
                let header = !draft.name_only;
                let can_save = self.button_enabled(Action::Save, agents);
                let current = self.focused_action();
                let index = slots.iter().position(|action| Some(*action) == current).unwrap_or(0);
                for offset in 1..=slots.len() {
                    let slot = slots[(index + if forward { offset } else { slots.len() - offset }) % slots.len()];
                    if match slot {
                        Action::ColorFocus => full && self.palette_available && !self.uncertain,
                        Action::Field(1) => full && !self.uncertain && !models.is_empty(),
                        Action::Field(2) => full && !self.uncertain,
                        Action::Field(0) => !self.uncertain,
                        Action::HeaderClose => header,
                        Action::Save => can_save,
                        _ => true,
                    } {
                        self.focus_action(slot);
                        break;
                    }
                }
                return;
            }
            if key.code == KeyCode::Enter {
                if !draft.name_only && draft.editing_text && (draft.focus == 0 || draft.focus == 2 && self.hex_focused) {
                    draft.editing_text = false;
                    return;
                }
                let save_rename = draft.name_only && draft.focus == 0 && draft.editing_text;
                let action = self.focused_action().filter(|action|
                    self.focus_stops().any(|(_, visible)| visible == *action));
                if let Some(action) = action {
                    self.action(if save_rename { Action::Save } else { action }, agents, models, work);
                }
                return;
            }
            match draft.focus {
                0 | 2 if draft.focus == 0 || self.hex_focused => {
                    if self.uncertain { return; }
                    draft.editing_text = true;
                    let maximum = if draft.focus == 0 {
                        if draft.native.is_some() { 512 } else { 100 }
                    } else {
                        7
                    };
                    let input = if draft.focus == 0 {
                        &mut draft.name
                    } else {
                        &mut draft.color
                    };
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(key.code, KeyCode::Char('c' | 'C' | 'x' | 'X' | 'v' | 'V'))
                    {
                        if matches!(key.code, KeyCode::Char('v' | 'V')) {
                            match clipboard.paste() {
                                Ok(text) => input.insert(&text, maximum, false),
                                Err(error) => self.error = error,
                            }
                        } else if let Some(text) = input.selected_text() {
                            match clipboard.copy(&text) {
                                Ok(()) => {
                                    if matches!(key.code, KeyCode::Char('x' | 'X')) {
                                        input.delete_selection();
                                    }
                                }
                                Err(error) => self.error = error,
                            }
                        }
                    } else {
                        input.key(key, maximum, false);
                    }
                }
                _ => {}
            }
            return;
        }
        if let Some(forward) = view::selector_adjustment(key)
            && matches!(self.focus, 5 | 6)
        {
            let action = if self.focus == 5 { Action::ParallelStep(forward) } else { Action::CapacityStep(forward) };
            if self.hits.iter().any(|(rect, hit)| !rect.is_empty() && *hit == action) {
                self.action(action, agents, models, work);
            }
            return;
        }
        let delete_letter = matches!(key.code, KeyCode::Char('d' | 'D'));
        if self.focus == 0 && self.row_cursor.is_some() && self.cursor_index(agents) != self.selected_index(agents)
            && (delete_letter || matches!(key.code, KeyCode::Delete | KeyCode::Char(' ' | 'c' | 'C' | 'e' | 'E')))
        {
            // A row under the cursor is not the armed owner until Enter (or a click).
            return;
        }
        if delete_letter || key.code == KeyCode::Delete || key.code == KeyCode::Enter && self.focus == 3 {
            // Do not initialize a default selection as a side effect of a destructive key.
            if key.kind == KeyEventKind::Press
                && (key.code != KeyCode::Enter || self.focus_is_visible(3))
                && (key.modifiers.is_empty() || delete_letter && key.modifiers == KeyModifiers::SHIFT)
            {
                self.action(Action::Delete, agents, models, work);
            }
            return;
        }
        self.initialize_selection(agents);
        let action = match key.code {
            KeyCode::Char('c' | 'C') if !key.modifiers.contains(KeyModifiers::CONTROL) => Some(Action::Details),
            KeyCode::Char('n' | 'N') => Some(Action::New),
            KeyCode::Char('e' | 'E') => Some(Action::Edit),
            KeyCode::Char(' ') if key.modifiers.is_empty() => {
                if self.focus == 9 {
                    Some(Action::ProjectPlayback)
                } else if self.focus == 4
                    && self.details_open
                    && self
                        .hits
                        .iter()
                        .any(|(_, action)| matches!(action, Action::Playback(_, _)))
                {
                    self.selected(agents)
                        .map(|agent| Action::Playback(agent.id, agent.paused))
                } else if self.focus == 0 {
                    self.selected(agents)
                        .map(|agent| Action::Playback(agent.id, agent.paused))
                } else {
                    None
                }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down if key.modifiers.is_empty() => {
                self.move_focus(key.code);
                None
            }
            KeyCode::PageUp | KeyCode::PageDown if key.modifiers.is_empty() => {
                self.page_rows(key.code == KeyCode::PageDown, agents);
                None
            }
            KeyCode::Tab | KeyCode::BackTab => {
                let mut order = [0; 10];
                let mut order_len = 0;
                for focus in [5, 6, 9, 0, 1, 2, 8, 3, 7, 4] {
                    if self.focus_is_reachable(focus, agents) {
                        order[order_len] = focus;
                        order_len += 1;
                    }
                }
                if order_len > 0 {
                    let forward =
                        key.code == KeyCode::Tab && !key.modifiers.contains(KeyModifiers::SHIFT);
                    let index = order[..order_len]
                        .iter()
                        .position(|focus| *focus == self.focus)
                        .unwrap_or(if forward { order_len - 1 } else { 0 });
                    self.focus =
                        order[(index + if forward { 1 } else { order_len - 1 }) % order_len];
                }
                None
            }
            KeyCode::Enter => self.focused_action().filter(|action|
                self.focus_stops().any(|(_, visible)| visible == *action)
                    && self.button_enabled(*action, agents)),
            _ => None,
        };
        if let Some(action) = action {
            self.action(action, agents, models, work);
        }
    }

    pub fn paste(&mut self, text: &str, agents: &[ManagedAgent]) {
        if self.pending {
            return;
        }
        if self.inspector.is_some() {
            if self.refresh_context_choices(agents) {
                self.inspector.as_mut().unwrap().paste(text);
            }
            return;
        }
        if let Some(draft) = &mut self.draft && !self.uncertain {
            draft.editing_text = draft.focus == 0 || draft.focus == 2 && self.hex_focused;
            match draft.focus {
                0 => draft
                    .name
                    .insert(text, if draft.native.is_some() { 512 } else { 100 }, false),
                2 if self.hex_focused => draft.color.insert(text, 7, false),
                _ => {}
            }
        }
    }

    pub(super) fn inspect_task(&mut self, task: &Task) {
        let name = task.native_source.as_ref().map(|s| s.agent_name.clone())
            .or_else(|| task.assigned_agent.as_ref().map(|a| a.name.clone()))
            .or_else(|| task.agent_id.map(|id| id.to_string())).unwrap_or_else(|| "Unassigned".into());
        self.open();
        self.inspector = Some(context::Inspector::new(context::Owner::pinned(task), name));
    }

    fn inspect_selected(&mut self, agents: &[ManagedAgent]) {
        self.inspector = self.selected_context_row(agents).map(|row| row.inspector(&self.context_api));
    }

    pub(super) fn show_legacy_context(&mut self, project: uuid::Uuid) {
        if let Some(view) = &mut self.inspector { view.show_legacy_history(project); }
    }

    fn refresh_context_choices(&mut self, agents: &[ManagedAgent]) -> bool {
        let Some(view) = &self.inspector else { return false };
        let can_switch = match &view.owner {
            // An already pinned historical snapshot is not a live owner selection.
            context::Owner::Task { project, .. } => (self.project == Some(*project)).then_some(false),
            owner => {
                let mut rows = self.context_rows(agents);
                rows.position(|row| row.matches_owner(owner))
                    .map(|index| index > 0 || rows.next().is_some())
            }
        };
        if let Some(can_switch) = can_switch {
            self.inspector.as_mut().unwrap().set_owner_switching(can_switch);
            true
        } else {
            self.context_exit(context::Exit::Close, agents);
            false
        }
    }

    fn context_exit(&mut self, exit: context::Exit, agents: &[ManagedAgent]) {
        if let context::Exit::Step(forward) = exit {
            fn adjacent<'a>(mut rows: impl Iterator<Item = RosterRow<'a>> + Clone, owner: &context::Owner) -> Option<RosterRow<'a>> {
                let mut wrap = rows.clone();
                rows.find(|row| row.matches_owner(owner))?;
                rows.next().or_else(|| wrap.next()).filter(|row| !row.matches_owner(owner))
            }
            let Some(view) = &self.inspector else { return };
            let rows = self.context_rows(agents);
            let next = if forward { adjacent(rows, &view.owner) } else { adjacent(rows.rev(), &view.owner) };
            let Some(row) = next else { return };
            let mut next_view = row.inspector(&self.context_api);
            if view.page == context::Page::LegacyHistory {
                if let context::Owner::Managed(project, _) = view.owner { next_view.show_legacy_history(project); }
            } else { next_view.page = view.page; }
            next_view.focus_owner();
            match row {
                RosterRow::Managed(a) => { self.selected = Some(a.id); self.selected_native = None; }
                RosterRow::Native(a, _) => { self.selected_native = Some(a.key.clone()); self.selected = None; }
            }
            self.row_cursor = None;
            self.row_picked = false; // Inspecting an owner must not focus its live pane.
            self.inspector = Some(next_view);
            return;
        }
        if matches!(exit, context::Exit::Stay) { return; }
        let pinned = self.inspector.as_ref().is_some_and(|i| matches!(i.owner, context::Owner::Task { .. }));
        self.inspector = None;
        self.clear_hits();
        self.focus = 2;
        if pinned { self.active = false; }
    }

    pub(super) fn context_mouse(&mut self, mouse: MouseEvent, agents: &[ManagedAgent], clipboard: &mut Clipboard) -> bool {
        if self.inspector.is_none() { return false; }
        if self.refresh_context_choices(agents) {
            let exit = self.inspector.as_mut().unwrap().mouse(mouse, clipboard);
            self.context_exit(exit, agents);
        }
        true
    }

    pub fn mouse(
        &mut self,
        mouse: MouseEvent,
        agents: &[ManagedAgent],
        models: &[Model],
        work: &Sender<Work>,
    ) {
        if mouse.kind == MouseEventKind::Moved {
            self.pointer = Some((mouse.column, mouse.row));
            return;
        }
        if self.pending {
            if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                self.error =
                    "Wait for the current change to finish before adjusting limits.".into();
            }
            return;
        }
        if let Some(draft) = &mut self.draft
            && matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            )
        {
            let forward = mouse.kind == MouseEventKind::ScrollDown;
            draft.focus = if draft.name_only || draft.native.is_some() {
                match (forward, draft.focus) {
                    (true, 0 | 5) => 3,
                    (true, _) => 4,
                    (false, 4) => 3,
                    (false, _) => 0,
                }
            } else if forward {
                (draft.focus + 1).min(4)
            } else {
                draft.focus.saturating_sub(1)
            };
            self.hex_focused = draft.focus == 2 && !self.palette_available;
            draft.editing_text = false;
            return;
        }
        if self.draft.is_none()
            && matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            )
        {
            let index = self.selected_index(agents).unwrap_or(0);
            let next = if mouse.kind == MouseEventKind::ScrollDown {
                (index + 1).min((agents.len() + self.natives.len()).saturating_sub(1))
            } else {
                index.saturating_sub(1)
            };
            self.select_index(next, agents);
            self.focus = 0;
            return;
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            if let Some((rect, action)) = self
                .hits
                .iter()
                .rev()
                .find(|(rect, _)| view::contains(*rect, mouse.column, mouse.row))
                .copied()
            {
                self.pressed = Some(action);
                self.focus_action(action);
                self.action(action, agents, models, work);
                if let Action::Field(index @ (0 | 2)) = action
                    && let Some(draft) = &mut self.draft
                {
                    let input = if index == 0 {
                        &mut draft.name
                    } else {
                        &mut draft.color
                    };
                    let padding = u16::from(draft.name_only || rect.height >= view::MENU_CONTROL_HEIGHT);
                    let lines = input.lines(usize::from(rect.width.saturating_sub(padding * 2)));
                    let (row, _) = input.cursor_position(&lines);
                    input.place_cursor_selecting(
                        &lines,
                        row,
                        usize::from(mouse.column.saturating_sub(rect.x + padding)),
                        mouse.modifiers.contains(KeyModifiers::SHIFT),
                    );
                }
            }
        }
    }

    fn draw_rename(
        &mut self,
        frame: &mut Frame,
        scene: &mut super::graphics::Scene,
        agents: &[ManagedAgent],
    ) {
        let area = frame.area();
        let width = 38.min(area.width);
        let status = if !self.error.is_empty() { self.error.as_str() }
            else if self.pending { "Saving…" } else { "" };
        let status_rows = if status.is_empty() { 0 } else {
            Paragraph::new(status).wrap(Wrap { trim: false })
                .line_count(width.saturating_sub(2).max(1)).min(u16::MAX as usize) as u16
        };
        let title = view::CompactTitle::new("Rename Agent", width, scene.enabled);
        let body_rows = 6u16.saturating_add(status_rows);
        let height = title.panel_height(body_rows).min(area.height);
        let panel = self.context_origin.map_or_else(
            || Rect::new(area.x + area.width.saturating_sub(width) / 2,
                area.y + area.height.saturating_sub(height) / 2, width, height),
            |(x, y)| view::project_popup_rect(Rect::new(x, y, 0, 0), width, height, area));
        let inner = view::compact_dialog_header(frame, scene, panel, &title,
            super::graphics::IconKind::Edit, body_rows);
        if inner.is_empty() { return; }
        let draft = self.draft.as_ref().expect("rename draft");
        let focus = draft.focus;
        let [field_row, feedback, save, cancel] = view::rename_controls(inner, status_rows);
        let editable = !self.pending && !self.uncertain;
        let (control, field) = view::rename_field(frame, field_row, editable && focus == 0);
        let lines = draft.name.lines(usize::from(field.width.max(1)));
        let (row, column) = draft.name.cursor_position(&lines);
        if let Some(line) = lines.get(row) {
            frame.render_widget(Paragraph::new(view::input_line(
                &draft.name.text, line, draft.name.selection(), self.elapsed_ms)), field);
        }
        if editable && !field.is_empty() {
            self.hits.push((control, Action::Field(0)));
            if focus == 0 && draft.editing_text {
                frame.set_cursor_position((field.x + (column as u16).min(field.width - 1), field.y));
            }
        }
        frame.render_widget(Paragraph::new(status).wrap(Wrap { trim: false })
            .style(view::normal().fg(view::MUTED)), feedback);
        self.button(scene, frame, save, "Save", Action::Save, focus == 3, agents);
        self.button(scene, frame, cancel, "Cancel", Action::Cancel, matches!(focus, 4 | 5), agents);
    }

    pub(super) fn draw_context_dialog(&mut self, frame: &mut Frame, scene: &mut super::graphics::Scene) {
        if let Some(inspector) = &mut self.inspector { inspector.draw_dialog(frame, scene); }
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame,
        scene: &mut super::graphics::Scene,
        agents: &[ManagedAgent],
        tasks: &[Task],
        models: &[Model],
        loading: bool,
        project_playing: bool,
        parallelism: u16,
    ) {
        self.clear_hits();
        self.elapsed_ms = scene.elapsed_ms;
        if self.refresh_context_choices(agents) {
            let pane = self.inspector.as_ref().and_then(|v| match &v.owner {
                context::Owner::Managed(project, id) => {
                    let mut matches = self.managed_panes.iter().filter(|(a, k)| a == id && k.project == *project);
                    let (_, key) = matches.next()?;
                    matches.next().is_none().then_some(key)
                }
                _ => None,
            }).filter(|key| self.native_key_in_scope(key));
            if let Some(inspector) = &mut self.inspector {
                inspector.load(tasks, self.context_reader.as_ref());
                inspector.sync_public_sources(tasks, pane);
                // Resolve by scoped identity each frame so a recolor does not require reopening Context.
                use herdr_trackr::inspection::ContextOwner;
                inspector.agent_ink = match &inspector.owner {
                    context::Owner::Managed(project, id) |
                    context::Owner::Task { project, owner: Some(ContextOwner::Managed { agent_id: id }), .. } => {
                        let live = agents.iter().find(|a| a.project_id == *project && a.id == *id);
                        let pinned = || match &inspector.owner {
                            context::Owner::Task { id: task, .. } => tasks.iter().find(|t| t.project_id == *project && t.id == *task && t.agent_id == Some(*id))
                                .and_then(|t| t.assigned_agent.as_ref()).filter(|a| a.project_id == *project && a.id == *id),
                            _ => None,
                        };
                        live.or_else(pinned).map_or(Color::White, |a| RosterRow::Managed(a).color())
                    }
                    context::Owner::Native(key) => view::agent_lane_color(Some(&key.agent_id)),
                    context::Owner::Task { project, id, owner: Some(ContextOwner::Native { occupancy_id, .. }), .. } => {
                        let source = tasks.iter().find(|t| t.project_id == *project && t.id == *id)
                            .and_then(|t| t.native_source.as_ref()).filter(|s| !s.agent_deleted && s.occupancy_id == Some(*occupancy_id));
                        source.filter(|s| self.natives.iter().any(|a| a.key.project == *project && a.key.endpoint == s.endpoint
                            && a.key.durable_id == Some(s.workspace_durable_id) && a.key.tab_id == s.tab_id
                            && a.key.agent_id == s.agent_id && a.key.occupancy_id == s.occupancy_id))
                            .map_or(Color::White, |s| view::agent_lane_color(Some(&s.agent_id)))
                    }
                    _ => Color::White,
                };
                inspector.draw(frame, scene);
                context::Inspector::pin_surface(frame, scene);
                return;
            }
        }
        if self.draft.as_ref().is_some_and(|draft| draft.name_only) {
            self.draw_rename(frame, scene, agents);
            return;
        }
        let editing = self.header_close_visible();
        // Creation and editing mirror their action artwork; only Agents keeps the bot.
        let (title, icon) = if let Some(draft) = &self.draft {
            if draft.id.is_some() || draft.native.is_some() {
                ("Edit Agent", super::graphics::IconKind::Edit)
            } else {
                ("New Agent", super::graphics::IconKind::New)
            }
        } else {
            ("Agents", super::graphics::IconKind::BotCompact)
        };
        let inner = view::editor_header(
            frame,
            scene,
            Line::styled(title, view::normal()),
            Some(icon),
            editing.then_some(!self.pending),
        );
        if editing && !self.pending {
            self.hits
                .push((view::editor_close(frame.area()), Action::HeaderClose));
        }
        if inner.is_empty() {
            return;
        }
        let compact = inner.height < 24;
        let control_height = if compact {
            1
        } else {
            view::MENU_CONTROL_HEIGHT
        };
        let compact_footer = compact && inner.width < 64;
        let padding = if compact_footer {
            0
        } else if !editing && inner.width >= 96 {
            0
        } else if inner.width >= 96 {
            2
        } else {
            1
        };
        let hint = if self
            .draft
            .as_ref()
            .is_some_and(|draft| draft.native.is_some())
        {
            "↑↓←→ or Tab focus · Enter edit/finish · Ctrl-S save · Esc cancel"
        } else if self.draft.is_some() {
            "↑↓←→ focus · Shift←/→ or </> adjust · Enter edit/use · Ctrl-S save · Esc cancel"
        } else if compact && inner.width < 64 {
            "N/E/D · Space · C · Esc"
        } else {
            "↑↓←→ / Tab / Shift+Tab focus · Enter select/activate · Shift←/→ adjust · PgUp/PgDn browse agents · Space Play/Pause · C Context · Esc close"
        };
        let hint_width = inner.width.saturating_sub(padding * 2);
        let minimum_body = if self.draft.is_some() {
            2.min(
                inner
                    .height
                    .saturating_sub(control_height + 1 + super::menu::FOOTER_ACTION_BLANK_ROWS),
            )
        } else {
            0
        };
        let hint_rows = super::keycaps::hint_rows(hint, hint_width);
        let status = if !self.error.is_empty() {
            self.error.as_str()
        } else if self.pending || self.limit_pending {
            "Saving…"
        } else {
            ""
        };
        let status_text = Paragraph::new(status)
            .style(view::normal().fg(if self.error.is_empty() {
                view::MUTED
            } else {
                Color::Rgb(243, 139, 168)
            }))
            .wrap(Wrap { trim: false });
        let feedback_rows = if status.is_empty() {
            0
        } else {
            status_text
                .line_count(inner.width.saturating_sub(padding * 2).max(1))
                .min(u16::MAX as usize) as u16
        };
        let layout = menu_layout::action_bar(inner, feedback_rows, hint_rows, minimum_body);
        debug_assert_eq!(layout.compact, compact);
        let status_height = layout.feedback.height;
        let status_y = layout.feedback.y;
        let divider = layout.divider;
        if !divider.is_empty() {
            frame.render_widget(
                Block::default()
                    .borders(Borders::TOP)
                    .border_style(view::normal().fg(view::MENU_DIVIDER)),
                divider,
            );
        }
        let mut hint_rect = layout.hints;
        hint_rect.x = inner.x + padding;
        hint_rect.width = hint_width;
        super::keycaps::draw_scene_hint(frame, scene, hint_rect, hint);
        frame.render_widget(
            status_text,
            Rect::new(
                inner.x + padding,
                status_y,
                inner.width.saturating_sub(padding * 2),
                status_height,
            ),
        );
        let action_width = (inner.width.saturating_sub(3) / 2).min(16);
        let actions_y = layout.actions.y;
        let actions_height = layout.actions.height;
        let cancel_rect = Rect::new(
            inner.right().saturating_sub(action_width + padding),
            actions_y,
            action_width,
            actions_height,
        );
        let save_rect = Rect::new(
            cancel_rect.x.saturating_sub(action_width + 1),
            actions_y,
            action_width,
            actions_height,
        );
        let mut body = layout.body;
        body.x = inner.x + padding;
        body.width = inner.width.saturating_sub(padding * 2);
        self.palette_available = body.width >= 24;
        if !self.palette_available && self.draft.as_ref().is_some_and(|draft| draft.focus == 2) {
            self.hex_focused = true;
        }
        if let Some(draft) = &self.draft {
            let focus = draft.focus;
            let edit = draft.id.is_some() || draft.native.is_some();
            let field_height = control_height + 2;
            let visible = usize::from(body.height / field_height).max(1);
            let fields = if draft.native.is_some() { 1 } else { 3 };
            let start = focus.min(fields - 1).saturating_sub(visible - 1);
            for index in start..fields.min(start + visible) {
                let y = body.y + (index - start) as u16 * field_height;
                let label = match index {
                    0 => view::menu_label(
                        "Name",
                        Some("Required"),
                        Some((
                            draft.name.text.chars().count(),
                            if draft.native.is_some() { 512 } else { 100 },
                            "",
                        )),
                        body.width,
                    ),
                    1 => view::menu_label("Model Selection", None, None, body.width),
                    _ => view::menu_label(
                        "Color (HEX)",
                        Some("Required"),
                        Some((draft.color.text.chars().count(), 7, "")),
                        body.width,
                    ),
                };
                frame.render_widget(
                    Paragraph::new(label).style(view::normal().fg(view::MUTED)),
                    Rect::new(body.x, y, body.width, 1).intersection(body),
                );
                let rect = Rect::new(body.x, y + 1, body.width, control_height).intersection(body);
                if rect.is_empty() {
                    continue;
                }
                let input_focused =
                    focus == index && (index != 2 || self.hex_focused);
                let group_enabled = !self.pending && !self.uncertain;
                if index == 1 {
                    let group_enabled = group_enabled && !models.is_empty();
                    let text = draft.model.as_deref().unwrap_or(if loading {
                        "Discovering available models…"
                    } else {
                        "No available models"
                    });
                    let [left, middle, right] = view::editor_selector(rect);
                    for (control, label, component) in
                        [(left, "‹", -1), (middle, text, 0), (right, "›", 1)]
                    {
                        let hovered = component != 0
                            && group_enabled
                            && self
                                .pointer
                                .is_some_and(|(x, y)| view::contains(control, x, y));
                        draw_control(
                            frame,
                            scene,
                            control,
                            label,
                            focus == index,
                            self.pressed == Some(if component == 0 { Action::Field(index) } else { Action::Model(component > 0) }),
                            group_enabled,
                            compact,
                            hovered,
                            self.elapsed_ms,
                        );
                    }
                    if group_enabled {
                        self.hits.extend([
                            (middle, Action::Field(index)),
                            (left, Action::Model(false)),
                            (right, Action::Model(true)),
                        ]);
                    }
                    continue;
                }
                let input_focused = input_focused && !self.pending && !self.uncertain;
                let border = view::normal().fg(view::button_border(input_focused));
                let input = if index == 0 {
                    &draft.name
                } else {
                    &draft.color
                };
                let input_rect = if index == 2 && rect.width >= 24 {
                    let palette = Rect::new(rect.x, rect.y, 21, rect.height);
                    let [left, swatch, right] = view::editor_selector(palette);
                    let group_selected =
                        focus == index && !self.hex_focused && group_enabled;
                    for (control, label) in [(left, "‹"), (right, "›")] {
                        let hovered = group_enabled
                            && self
                                .pointer
                                .is_some_and(|(x, y)| view::contains(control, x, y));
                        draw_control(
                            frame,
                            scene,
                            control,
                            label,
                            group_selected,
                            self.pressed == Some(Action::Color(control == right)),
                            group_enabled,
                            compact,
                            hovered,
                            self.elapsed_ms,
                        );
                    }
                    super::menu::scene_button(
                        frame,
                        scene,
                        Line::styled(
                            "██",
                            view::normal().fg(color(&input.text).unwrap_or(view::MUTED)),
                        ),
                        swatch,
                        super::menu::ButtonState::new(group_selected, self.pressed == Some(Action::ColorFocus)),
                        group_enabled,
                        compact,
                    );
                    if group_enabled {
                        self.hits.extend([
                            (left, Action::Color(false)),
                            (swatch, Action::ColorFocus),
                            (right, Action::Color(true)),
                        ]);
                    }
                    Rect::new(
                        palette.right() + 1,
                        rect.y,
                        rect.width.saturating_sub(22),
                        rect.height,
                    )
                } else {
                    rect
                };
                let content = if compact {
                    input_rect
                } else {
                    view::rounded().inner(input_rect)
                };
                if !compact {
                    frame.render_widget(view::rounded().border_style(border), input_rect);
                }
                let lines = input.lines(usize::from(content.width.max(1)));
                let (row, column) = input.cursor_position(&lines);
                if let Some(line) = lines.get(row) {
                    frame.render_widget(
                        Paragraph::new(view::input_line(&input.text, line, input.selection(), 0))
                            .style(if input_focused { view::normal().bg(super::menu::FOCUSED_FILL) } else { view::normal() }),
                        content,
                    );
                }
                if input_focused && draft.editing_text && !content.is_empty() {
                    frame.set_cursor_position((
                        content.x + (column as u16).min(content.width - 1),
                        content.y,
                    ));
                }
                if group_enabled {
                    self.hits.push((input_rect, Action::Field(index)));
                }
            }
            self.button(
                scene,
                frame,
                save_rect,
                if edit { "Save" } else { "Add Agent" },
                Action::Save,
                focus == 3,
                agents,
            );
            self.button(
                scene,
                frame,
                cancel_rect,
                "Cancel",
                Action::Cancel,
                focus == 4,
                agents,
            );
            return;
        }
        let hide_configuration_band = compact && self.details_open && inner.width < 64;
        if !body.is_empty() && !hide_configuration_band {
            const LABELS: [&str; 3] = ["Project concurrency", "Project agent limit", "Managed agents"];
            let managed_count = match self.capacity {
                Some(capacity) => format!(" ({}/{capacity})", agents.len()),
                None => format!(" ({}/unavailable)", agents.len()),
            };
            let playback_width = project_playback_label(project_playing).width() as u16 + 2;
            let compact_controls = summary::compact(inner);
            let cell = scene.enabled.then(super::graphics::Metrics::current).flatten();
            let mut minima = LABELS.map(|label| (label.len() + 1) as u16);
            minima[2] = playback_width.max(minima[2] + managed_count.len() as u16);
            let (band, fields) = summary::Band::policy(layout.body, compact_controls, compact, cell, minima);
            let limit_enabled = self.limit_restriction().is_none();
            let groups = [
                (Some(parallelism), 5usize),
                (self.capacity, 6usize),
                (None, 9usize),
            ];
            for (index, ((value, focus), field)) in groups.iter().zip(fields).enumerate() {
                summary::label(frame, scene, field.label, LABELS[index], if index == 2 { &managed_count } else { "" });
                let control = field.control;
                if control.is_empty() { continue; }
                if index == 2 {
                    let playback = Rect::new(
                        control.x,
                        control.y,
                        playback_width.min(control.width),
                        control.height,
                    );
                    self.draw_project_playback(scene, frame, playback, project_playing);
                    continue;
                }
                let [left, middle, right] = summary::selector(control);
                let Some(value) = value else {
                    super::menu::scene_button(
                        frame,
                        scene,
                        Line::styled("Unavailable", view::normal().fg(view::MUTED)),
                        control,
                        false,
                        false,
                        compact_controls,
                    );
                    continue;
                };
                let value_text = value.to_string();
                let parts = [
                    (-1i8, left, "‹"),
                    (0, middle, value_text.as_str()),
                    (1, right, "›"),
                ];
                let enabled = parts.map(|(part, rect, _)| {
                    !rect.is_empty()
                        && limit_enabled
                        && match part {
                            -1 => *value > 1 && (index == 0 || usize::from(*value) > agents.len()),
                            1 => *value < if index == 0 { 16 } else { u16::MAX },
                            _ => true,
                        }
                });
                let content = [0, 1, 2].map(|part_index| {
                    let (part, rect, text) = parts[part_index];
                    let hovered = enabled[part_index]
                        && part != 0
                        && self
                            .pointer
                            .is_some_and(|(px, py)| view::contains(rect, px, py));
                    view::menu_control_line(
                        text,
                        if enabled[part_index] {
                            Color::White
                        } else {
                            view::MUTED
                        },
                        hovered.then_some(view::MenuTextAnimation::Neutral),
                        self.elapsed_ms,
                    )
                });
                for (part_index, ((part, rect, _), line)) in parts.into_iter().zip(content).enumerate() {
                    let action = if part == 0 {
                        Action::LimitFocus(index == 0)
                    } else if index == 0 {
                        Action::ParallelStep(part > 0)
                    } else {
                        Action::CapacityStep(part > 0)
                    };
                    let state = super::menu::ButtonState::new(
                        self.focus == *focus && limit_enabled,
                        self.pressed == Some(action),
                    );
                    super::menu::scene_button(frame, scene, line, rect, state, enabled[part_index], compact_controls);
                    if enabled[part_index] {
                        self.hits.push((rect, action));
                    }
                }
            }
            band.divider(frame, scene);
            let remainder = if compact { band.body } else { menu_layout::after_divider(band.body) };
            body.y = remainder.y;
            body.height = remainder.height;
        }
        let model_x = body.x + body.width * 42 / 100;
        let status_x = body.right().saturating_sub(22);
        let wide = body.width >= 72;
        if !compact && wide && body.height > 1 {
            let heading_rows = HEADING_CONTROL_OFFSET.min(body.height);
            let divider_y = body.y.saturating_add(heading_rows);
            let columns = [
                (
                    "AGENT",
                    Rect::new(body.x + 2, body.y, body.width * 42 / 100 - 2, heading_rows),
                ),
                (
                    "MODEL",
                    Rect::new(
                        model_x,
                        body.y,
                        status_x.saturating_sub(model_x + 1),
                        heading_rows,
                    ),
                ),
                (
                    "STATUS",
                    Rect::new(
                        status_x,
                        body.y,
                        body.right().saturating_sub(status_x),
                        heading_rows,
                    ),
                ),
            ];
            body = super::menu::table_heading(
                frame,
                scene,
                body,
                HEADING_CONTROL_OFFSET,
                &columns,
                u32::from(divider_y) * 2 + 1,
            );
        }
        self.initialize_selection(agents);
        let index = self.cursor_index(agents);
        if self.focus == 0 && index.is_none() {
            self.row_cursor = agents.first().map(|agent| Action::Select(agent.id))
                .or_else(|| (!self.natives.is_empty()).then_some(Action::SelectNative(0)));
        }
        let cursor = self.row_target();
        let selected = index.unwrap_or(0);
        let natives = self.natives.as_slice();
        let rows: Vec<_> = roster_rows(agents, natives)
            .map(|agent| {
                let label = agent.label();
                (agent, label)
            })
            .collect();
        let model_width = if wide {
            status_x.saturating_sub(model_x + 1)
        } else {
            body.width.saturating_sub(if compact { 2 } else { 4 })
        };
        let model_rows = roster_rows(agents, natives)
            .map(|agent| {
                Paragraph::new(agent.model())
                    .wrap(Wrap { trim: false })
                    .line_count(model_width.max(1))
                    .min(u16::MAX as usize) as u16
            })
            .max()
            .unwrap_or(1);
        let name_rows = if wide {
            1
        } else {
            let width = body
                .width
                .saturating_sub(if compact { 2 } else { 4 })
                .max(1);
            rows.iter()
                .map(|(_, label)| {
                    Paragraph::new(label.as_ref())
                        .wrap(Wrap { trim: false })
                        .line_count(width)
                        .min(u16::MAX as usize) as u16
                })
                .max()
                .unwrap_or(1)
        };
        let status_rows = if wide {
            1
        } else {
            Paragraph::new("Permitted · Unknown")
                .wrap(Wrap { trim: false })
                .line_count(
                    body.width
                        .saturating_sub(if compact { 2 } else { 4 })
                        .max(1),
                )
                .min(u16::MAX as usize) as u16
        };
        let row_height = if wide {
            model_rows.max(if compact { 1 } else { 3 }) | 1
        } else {
            model_rows
                .saturating_add(name_rows)
                .saturating_add(status_rows)
        }
        .saturating_add(if compact { 0 } else { 2 });
        // Compact shells keep a selectable owner even when only its name fits.
        // Details retains the full model/status and owner-scoped actions.
        let row_height = if compact {
            row_height.min(body.height.max(1))
        } else {
            row_height
        };
        let mut details_rect = None;
        if self.details_open {
            // Keep at least one real table row and its scrolling selection.
            let detail_controls_height = if compact {
                1
            } else {
                view::MENU_CONTROL_HEIGHT
            };
            let detail_height = body
                .height
                .saturating_sub(row_height)
                .min(6 + detail_controls_height);
            if detail_height >= detail_controls_height + 1 {
                details_rect = Some(Rect::new(
                    body.x,
                    body.bottom() - detail_height,
                    body.width,
                    detail_height,
                ));
                body.height -= detail_height;
            }
        }
        let visible = usize::from(body.height / row_height);
        // Keep an adjacent row in view for directional navigation; paging covers one-row layouts.
        let start = selected.saturating_sub(visible / 2).min(rows.len().saturating_sub(visible));
        if agents.is_empty() && natives.is_empty() {
            frame.render_widget(
                Paragraph::new("No agents yet. Press N to add an idle agent without starting playback. If both sources are configured, first select an Editable workspace in the two-source Herdr viewer.")
                    .style(view::normal())
                    .wrap(Wrap { trim: true }),
                body,
            );
        }
        for (row, (agent, label)) in rows.into_iter()
            .skip(start)
            .take(visible)
            .enumerate()
        {
            let rect = Rect::new(
                body.x,
                body.y + row as u16 * row_height,
                body.width,
                row_height,
            );
            let row_action = match agent {
                RosterRow::Managed(agent) => Action::Select(agent.id),
                RosterRow::Native(_, index) => Action::SelectNative(index),
            };
            let selected = self.focus == 0 && cursor == Some(row_action);
            let style = view::normal().bg(if selected {
                Color::Rgb(30, 25, 41)
            } else {
                Color::Reset
            });
            let content = super::menu::table_row(frame, scene, rect, selected, compact);
            let identity_width = if wide {
                body.width * 42 / 100 - if compact { 2 } else { 7 }
            } else {
                content.width.saturating_sub(2)
            };
            let identity_x = if wide && !compact {
                content.x + 6
            } else {
                content.x + 2
            };
            let balanced = scene.enabled && wide && !compact;
            let identity_height = if wide { 1 } else { name_rows };
            let identity_y = content.y + if wide { content.height / 2 } else { 0 };
            let swatch = Rect::new(
                content.x + u16::from(!compact),
                if balanced { content.y } else { identity_y },
                if balanced { 4 } else { 1 },
                if balanced { content.height } else { 1 },
            )
            .intersection(content);
            if scene.enabled && wide && !compact {
                scene.icons.push(super::graphics::Icon {
                    heading: false,
                    rect: swatch,
                    kind: super::graphics::IconKind::Bot,
                    color: agent.color(),
                    background: style.bg.unwrap_or(Color::Reset),
                    gradient: None,
                });
            } else {
                frame.render_widget(Paragraph::new("●").style(style.fg(agent.color())), swatch);
            }
            let name = if wide || content.height < name_rows {
                Paragraph::new(clipped(&label, usize::from(identity_width)))
            } else {
                Paragraph::new(label).wrap(Wrap { trim: false })
            };
            let name_style = style.fg(agent.color());
            let armed = match &agent {
                RosterRow::Managed(agent) => self.selected == Some(agent.id),
                RosterRow::Native(agent, _) => self.selected_native.as_ref() == Some(&agent.key),
            };
            frame.render_widget(
                name.style(if armed { name_style.add_modifier(ratatui::style::Modifier::BOLD) } else { name_style }),
                Rect::new(identity_x, identity_y, identity_width, identity_height)
                    .intersection(content),
            );
            let status = agent.status(tasks);
            let status_x = if wide { status_x } else { content.x + 2 };
            let status_width = content.right().saturating_sub(status_x);
            let status_style = style.fg(if agent.paused() {
                Color::Rgb(249, 226, 175)
            } else {
                Color::Rgb(165, 175, 135)
            });
            frame.render_widget(
                Paragraph::new(status)
                    .style(status_style)
                    .wrap(Wrap { trim: false }),
                Rect::new(
                    status_x,
                    if wide {
                        content.y + content.height / 2
                    } else {
                        content.y + name_rows + model_rows
                    },
                    status_width,
                    status_rows,
                )
                .intersection(content),
            );
            let model_rect = if wide {
                let width = model_width;
                let rows = Paragraph::new(agent.model())
                    .wrap(Wrap { trim: false })
                    .line_count(width.max(1))
                    .min(usize::from(content.height)) as u16;
                let y = content.y + content.height.saturating_sub(rows) / 2;
                Rect::new(
                    body.x + body.width * 42 / 100,
                    y,
                    width,
                    content.bottom().saturating_sub(y),
                )
            } else {
                Rect::new(
                    content.x + 2,
                    content.y + name_rows,
                    content.width.saturating_sub(2),
                    model_rows.min(content.height.saturating_sub(name_rows)),
                )
            };
            frame.render_widget(
                Paragraph::new(agent.model())
                    .style(style)
                    .wrap(Wrap { trim: false }),
                model_rect,
            );
            self.hits.push((rect, row_action));
        }
        if let Some(details_rect) = details_rect {
            self.draw_details(scene, frame, details_rect, agents, tasks, compact);
        }
        let controls = [
            ("New", Some(Action::New), 1),
            ("Context", Some(Action::Details), 2),
            ("Edit", Some(Action::Edit), 8),
            ("Delete", Some(Action::Delete), 3),
            ("Close", Some(Action::Close), 7),
        ];
        let widths = if inner.width >= 96 {
            [ROSTER_ACTION_SLOT; 5]
        } else if compact_footer {
            controls.map(|(label, action, _)| {
                label.width() as u16
                    + action.and_then(Self::button_shortcut)
                        .map_or(0, |shortcut| 1 + super::keycaps::hint_width(shortcut) as u16)
                    + u16::from(action != Some(Action::Close))
            })
        } else {
            [13u16, 13, 12, 14, 10]
        };
        let area = Rect::new(inner.x + padding, actions_y, inner.width.saturating_sub(padding * 2), control_height);
        let start = if area.width < widths.iter().sum::<u16>() {
            controls
                .iter()
                .position(|item| item.2 == self.focus)
                .unwrap_or(0)
        } else {
            0
        };
        let slots = roster_action_slots(area, widths, start, compact_footer);
        for ((label, action, focus), rect) in controls.into_iter().zip(slots).skip(start) {
            if let Some(action) = action {
                self.button(
                    scene,
                    frame,
                    rect,
                    label,
                    action,
                    self.focus == focus,
                    agents,
                );
            }
        }
        if !self.pending
            && !self.limit_pending
            && !self.focus_is_visible(self.focus)
        {
            self.focus = self.fallback_focus();
        }
    }

    fn draw_project_playback(
        &mut self,
        scene: &mut super::graphics::Scene,
        frame: &mut Frame,
        state_rect: Rect,
        playing: bool,
    ) {
        if state_rect.is_empty() {
            return;
        }
        let enabled = !self.pending && self.project.is_some() && self.project_playback_available;
        let hovered = enabled
            && self
                .pointer
                .is_some_and(|(x, y)| view::contains(state_rect, x, y));
        let line = view::playback_line(project_playback_label(playing), playing, hovered, self.elapsed_ms);
        super::menu::scene_button(
            frame,
            scene,
            line,
            state_rect,
            super::menu::ButtonState::new(enabled && self.focus == 9, playing || self.pressed == Some(Action::ProjectPlayback)),
            enabled,
            false,
        );
        if enabled {
            self.summary_hover = Some(state_rect);
            self.hits.push((state_rect, Action::ProjectPlayback));
        }
    }

    fn draw_details(
        &mut self,
        scene: &mut super::graphics::Scene,
        frame: &mut Frame,
        rect: Rect,
        agents: &[ManagedAgent],
        tasks: &[Task],
        compact: bool,
    ) {
        let mut content_rect = rect;
        let control_height = if compact {
            1
        } else {
            view::MENU_CONTROL_HEIGHT
        };
        if rect.height >= control_height + 1 {
            if let Some(agent) = self.selected(agents) {
                let playback_label = if agent.paused {
                    "Play agent"
                } else {
                    "Pause agent"
                };
                let playback_width = playback_label.width() as u16 + 2;
                if playback_width <= rect.width {
                    self.button(
                        scene,
                        frame,
                        Rect::new(rect.right() - playback_width, rect.y, playback_width, control_height),
                        playback_label,
                        Action::Playback(agent.id, agent.paused),
                        self.focus == 4,
                        agents,
                    );
                    content_rect.y += control_height;
                    content_rect.height -= control_height;
                }
            }
        }
        if let Some(key) = &self.selected_native {
            if let Some(agent) = self.natives.iter().find(|agent| agent.key == *key) {
                let provenance = if agent.activity.is_some() {
                    "Name and tab from Herdr · model and activity from the last observed task"
                } else {
                    "Name and tab from Herdr · model and activity not reported"
                };
                frame.render_widget(
                    Paragraph::new(format!(
                        "Owner · {} · {}\nAgent: {} · Tab: {}\n{}\n{}\nWorkspace: {} · {}\n{}",
                        RosterRow::Native(agent, 0).label(),
                        if self.native_current(agent) { "Native" } else { "Native read-only" },
                        agent.key.agent_id, agent.key.tab_id, RosterRow::Native(agent, 0).model(), provenance,
                        agent.key.durable_id.map_or_else(|| "Not reported".into(), |id| id.to_string()),
                        agent.key.endpoint,
                        if self.native_current(agent) {
                            "Delete closes this pane and stops active work. You can rename the agent, but cannot change its model, color or playback."
                        } else {
                            "You cannot rename this agent. Delete requires Herdr to verify the pane and its owner. Saved task and session history stays intact."
                        },
                    )).style(view::normal()).wrap(Wrap { trim: false }),
                    content_rect,
                );
                return;
            }
        }
        let Some(agent) = self.selected(agents) else {
            frame.render_widget(
                Paragraph::new("No selected agent")
                    .style(view::normal().fg(view::MUTED)),
                content_rect,
            );
            return;
        };
        let retained = tasks.iter().filter(|task| owned_attempt(task, agent));
        let count = retained.clone().count();
        let heading = format!(
            "Owner · {} · Retained attempts: {}",
            RosterRow::Managed(agent).label(), count
        );
        frame.render_widget(
            Paragraph::new(clipped(&heading, usize::from(content_rect.width)))
                .style(view::normal().fg(view::MUTED)),
            Rect::new(content_rect.x, content_rect.y, content_rect.width, 1),
        );
        let slots = usize::from(content_rect.height.saturating_sub(1));
        if count == 0 {
            frame.render_widget(
                Paragraph::new("No retained tasks").style(view::normal()),
                Rect::new(content_rect.x, content_rect.y + 1, content_rect.width, 1),
            );
            return;
        }
        let mut y = content_rect.y + 1;
        let mut shown = 0;
        for task in retained {
            let activity = match task.execution_activity {
                Some(TaskExecutionActivity::Running) => "Running",
                Some(TaskExecutionActivity::Paused) => "Paused at boundary",
                Some(TaskExecutionActivity::Waiting) => "Waiting",
                None => "Unknown",
            };
            let text = format!(
                "{}\nDoing · {} · {activity}",
                task.title,
                task.execution_state.as_str()
            );
            let paragraph = Paragraph::new(text)
                .style(view::normal())
                .wrap(Wrap { trim: false });
            let rows = (paragraph
                .line_count(content_rect.width.max(1))
                .min(u16::MAX as usize) as u16)
                .min(content_rect.bottom().saturating_sub(y));
            // Preserve one overflow row when other retained attempts cannot fit.
            let rows = if shown + 1 < count && rows >= content_rect.bottom().saturating_sub(y) {
                rows.saturating_sub(1)
            } else {
                rows
            };
            if rows == 0 {
                break;
            }
            frame.render_widget(
                paragraph,
                Rect::new(content_rect.x, y, content_rect.width, rows),
            );
            shown += 1;
            y += rows;
            if y >= content_rect
                .bottom()
                .saturating_sub(u16::from(shown < count))
            {
                break;
            }
        }
        if shown < count && shown < slots && y < content_rect.bottom() {
            frame.render_widget(
                Paragraph::new(format!("More retained tasks: {}", count - shown))
                    .style(view::normal().fg(view::MUTED)),
                Rect::new(content_rect.x, y, content_rect.width, 1),
            );
        }
    }

    fn button_shortcut(action: Action) -> Option<&'static str> {
        match action {
            Action::New => Some("N"),
            Action::Details => Some("C"),
            Action::Edit => Some("E"),
            Action::Delete => Some("D"),
            _ => None,
        }
    }

    fn button_enabled(&self, action: Action, agents: &[ManagedAgent]) -> bool {
        !self.pending
            && (action != Action::Details || self.selected_context_row(agents).is_some())
            && (!matches!(action, Action::Playback(_, _) | Action::Save | Action::Delete)
                || !self.uncertain)
            && (!matches!(action, Action::Edit | Action::Delete)
                || self.selected(agents).is_some()
                || if matches!(action, Action::Delete) {
                    self.deletable_native().is_some()
                } else {
                    self.mutable_native().is_some()
                })
            && (!matches!(action, Action::New) || !self.at_capacity(agents.len()))
            && (!matches!(action, Action::Save)
                || self.draft.as_ref().is_none_or(|draft| {
                    draft.id.is_some()
                        || draft.native.is_some()
                        || !self.at_capacity(agents.len())
                }))
    }

    fn button(
        &mut self,
        scene: &mut super::graphics::Scene,
        frame: &mut Frame,
        rect: Rect,
        label: &str,
        action: Action,
        focused: bool,
        agents: &[ManagedAgent],
    ) {
        let enabled = self.button_enabled(action, agents);
        let target = match action {
            Action::New => view::Target::New,
            Action::Edit => view::Target::Edit,
            Action::Delete => view::Target::Delete,
            Action::Playback(_, _) => view::Target::Play,
            Action::Save => view::Target::Save,
            _ => view::Target::Cancel,
        };
        let state = super::menu::ButtonState::new(focused,
            matches!(action, Action::Playback(_, false)) || self.pressed == Some(action));
        if roster_button(frame, scene, rect, label, Self::button_shortcut(action), target, state, enabled, self.pointer) {
            self.button_hits.push(rect);
            self.hits.push((rect, action));
        }
    }
}

const ROSTER_ACTION_SLOT: u16 = 18;

/// Actions are left aligned with a one-cell gutter; Close hugs the right edge.
fn roster_action_slots<const N: usize>(area: Rect, widths: [u16; N], start: usize, compact: bool) -> [Rect; N] {
    let fits = widths.iter().sum::<u16>() <= area.width;
    let mut x = area.x;
    std::array::from_fn(|i| {
        if i < start { return Rect::default(); }
        let last = i + 1 == N;
        if last && fits { x = area.right() - widths[i]; }
        let width = widths[i].min(area.right().saturating_sub(x));
        let rect = Rect::new(x, area.y, width.saturating_sub(u16::from(!last || !compact)), area.height);
        x += width;
        rect
    })
}

/// The Agents and Context action bars share sizing, type, pointer animation and press treatment.
fn roster_button(
    frame: &mut Frame, scene: &mut super::graphics::Scene, rect: Rect, label: &str,
    shortcut: Option<&str>, target: view::Target, state: super::menu::ButtonState,
    enabled: bool, pointer: Option<(u16, u16)>,
) -> bool {
    let padding = if rect.height >= view::MENU_CONTROL_HEIGHT { 2 } else { 0 };
    let width = label.width() as u16 + shortcut.map_or(0, |s| 1 + super::keycaps::hint_width(s) as u16);
    if rect.is_empty() || rect.width < width + padding { return false; }
    let (color, _) = view::toolbar_control_colors(&target, enabled);
    let mut content = if enabled && pointer.is_some_and(|(x, y)| view::contains(rect, x, y)) {
        view::standard_hover_line(label, scene.elapsed_ms)
    } else {
        Line::from(label)
    };
    for span in &mut content.spans {
        if span.style.fg.is_none() { span.style = span.style.fg(color); }
    }
    if let Some(shortcut) = shortcut {
        super::menu::scene_shortcut_button(frame, scene, content, shortcut, rect, state, enabled, false);
    } else {
        super::menu::scene_button(frame, scene, content, rect, state, enabled, false);
    }
    enabled
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::mpsc;

    fn agent(id: u128) -> ManagedAgent {
        ManagedAgent {
            id: uuid::Uuid::from_u128(id),
            project_id: herdr_trackr::types::DEFAULT_PROJECT_ID,
            name: "Same name".into(),
            model: "provider/same".into(),
            color: "#89b4fa".into(),
            paused: false,
        }
    }

    fn models() -> [Model; 2] {
        [
            Model {
                selector: "provider/same".into(),
                name: "Same".into(),
            },
            Model {
                selector: "provider/other".into(),
                name: "Other".into(),
            },
        ]
    }

    #[test]
    fn roster_catalog_seeds_only_unselected_new_drafts() {
        use super::super::models::Catalog;

        let (work, _) = mpsc::channel();
        let mut state = State::default();
        let catalog = || serde_json::from_value::<Catalog>(json!({"models": [
            {"selector":"provider/old", "name":"Old"},
            {"selector":"openai-codex/gpt-6.3-new", "name":"New"}
        ]})).unwrap();
        let selected = |state: &State, id: &str| {
            assert_eq!(state.draft.as_ref().unwrap().model.as_deref(), Some(id));
        };
        state.action(Action::New, &[], &[], &work);
        let Catalog { models, roster_order } = catalog();
        state.set_model_catalog(roster_order, &models);
        selected(&state, "openai-codex/gpt-6.3-new");
        state.action(Action::Model(true), &[], &models, &work);
        state.set_model_catalog(catalog().roster_order, &models);
        selected(&state, "provider/old");

        state.action(Action::New, &[], &models, &work);
        selected(&state, "openai-codex/gpt-6.3-new");
        let agents = [agent(1)];
        state.selected = Some(agents[0].id);
        state.action(Action::Edit, &agents, &models, &work);
        state.set_model_catalog(catalog().roster_order, &models);
        selected(&state, &agents[0].model); // Saved selector is not advertised.
    }

    fn key(state: &mut State, code: KeyCode, agents: &[ManagedAgent], work: &Sender<Work>) {
        state.key(
            KeyEvent::new(code, KeyModifiers::NONE),
            agents,
            &models(),
            work,
            &mut Clipboard::Memory(String::new()),
        );
    }

    #[test]
    fn context_rename_preserves_current_exact_metadata_and_compact_focus() {
        let (work, requests) = mpsc::channel();
        let mut agents = [agent(1), agent(2)];
        let mut state = State { project: Some(agents[0].project_id), ..Default::default() };
        state.context_action(&super::super::KanbanAgent::Managed(agents[1].id),
            true, &agents, &models(), &work);
        assert!(requests.try_recv().is_err());
        assert!(state.draft.as_ref().unwrap().name_only);
        for size in [(120, 40), (38, 12), (20, 8)] {
            render_roster(&mut state, &agents, &[], size);
            assert!(state.hits.iter().all(|(rect, _)| rect.right() <= size.0 && rect.bottom() <= size.1));
            assert!(state.hits.iter().any(|(_, action)| *action == Action::Save));
            assert!(!state.hits.iter().any(|(_, action)| matches!(action, Action::Model(_) | Action::Color(_))));
        }
        key(&mut state, KeyCode::Tab, &agents, &work);
        assert_eq!(state.draft.as_ref().unwrap().focus, 3);
        key(&mut state, KeyCode::BackTab, &agents, &work);
        assert_eq!(state.draft.as_ref().unwrap().focus, 0);
        key(&mut state, KeyCode::Enter, &agents, &work); // Enter the focused input, not Save.
        assert!(requests.try_recv().is_err());
        agents[1].model = "unavailable-provider/exact-legacy-model".into();
        agents[1].color = "#f5c2e7".into();
        agents[1].paused = true;
        for name in [" padded", "padded "] {
            state.draft.as_mut().unwrap().name = Input::new(name);
            key(&mut state, KeyCode::Enter, &agents, &work);
            assert!(requests.try_recv().is_err(), "rename must not silently trim a name");
            assert!(!state.error.is_empty());
        }
        state.draft.as_mut().unwrap().name = Input::new("Renamed owner");
        key(&mut state, KeyCode::Enter, &agents, &work);
        let Work::ManagedAgent(Request::Edit(id, body)) = requests.try_recv().unwrap() else {
            panic!("name-only context must update the selected managed owner")
        };
        assert_eq!(id, agents[1].id);
        assert_eq!(body, json!({"name": "Renamed owner",
            "model": agents[1].model, "color": agents[1].color}));
        assert!(body.get("paused").is_none());
        state.receive(&Err(Failure { message: "Lost response".into(), uncertain: true }));
        key(&mut state, KeyCode::Enter, &agents, &work);
        assert!(requests.try_recv().is_err());
        key(&mut state, KeyCode::Esc, &agents, &work);
        assert!(!state.active);
    }

    #[test]
    fn rename_borders_share_input_cursor_and_full_button_hits() {
        for size in [(120, 40), (38, 12), (20, 8)] {
            for pixel_graphics in [false, true] {
                for action in [Action::Save, Action::Cancel] {
                    let (work, requests) = mpsc::channel();
                    let agents = [agent(1)];
                    let mut state = State { project: Some(agents[0].project_id), ..Default::default() };
                    state.context_action(&super::super::KanbanAgent::Managed(agents[0].id),
                        true, &agents, &models(), &work);
                    state.draft.as_mut().unwrap().name =
                        Input::new("abcdefghijklmnopqrstuvwxyz-TAIL");
                    let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).unwrap();
                    let mut scene = super::super::graphics::Scene::default();
                    scene.reset(pixel_graphics);
                    terminal.draw(|frame| state.draw(frame, &mut scene, &agents, &[], &models(),
                        false, false, 1)).unwrap();
                    let control = state.hits.iter().find(|(_, action)| *action == Action::Field(0)).unwrap().0;
                    let field = control.inner(ratatui::layout::Margin::new(1, u16::from(control.height >= 3)));
                    assert_eq!(field.height, 1, "the editable name stays on one visible line");
                    let cursor = terminal.get_cursor_position().unwrap();
                    assert!(field.contains(cursor));
                    assert_eq!(terminal.backend().buffer()[(control.x, field.y)].symbol(), "│");
                    assert_eq!(terminal.backend().buffer()[(control.x - 6, field.y)].symbol(), "N");
                    let lines = state.draft.as_ref().unwrap().name.lines(usize::from(field.width));
                    let row = state.draft.as_ref().unwrap().name.cursor_position(&lines).0;
                    state.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left),
                        column: field.x + 1, row: field.y, modifiers: KeyModifiers::NONE },
                        &agents, &models(), &work);
                    assert_eq!(state.draft.as_ref().unwrap().name.cursor_position(&lines), (row, 1));
                    let button = state.hits.iter().find(|(_, target)| *target == action).unwrap().0;
                    assert_eq!(button.height, 3);
                    assert_eq!(button.intersection(scene.clip), button);
                    if pixel_graphics {
                        assert!(scene.buttons.iter().any(|paint| paint.rect == button));
                    } else {
                        assert_eq!(terminal.backend().buffer()[(button.x, button.y)].symbol(), "╭");
                    }
                    state.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left),
                        column: button.right() - 1, row: button.bottom() - 1,
                        modifiers: KeyModifiers::NONE }, &agents, &models(), &work);
                    if action == Action::Save {
                        assert!(matches!(requests.try_recv(), Ok(Work::ManagedAgent(Request::Edit(id, _)))
                            if id == agents[0].id));
                    } else {
                        assert!(!state.active);
                        assert!(requests.try_recv().is_err());
                    }
                }
            }
        }
    }

    #[test]
    fn short_rename_retains_feedback_input_and_bordered_actions() {
        let (work, _) = mpsc::channel();
        let agents = [agent(1)];
        let mut state = State { project: Some(agents[0].project_id), ..Default::default() };
        state.context_action(&super::super::KanbanAgent::Managed(agents[0].id),
            true, &agents, &models(), &work);
        state.error = "Invalid name".into();
        let text = render_roster(&mut state, &agents, &[], (20, 8));
        assert!(text.contains(state.error.as_str()));
        assert!(state.hits.iter().any(|(rect, action)| *action == Action::Field(0) && !rect.is_empty()));
        for action in [Action::Save, Action::Cancel] {
            assert!(state.hits.iter().any(|(rect, target)| *target == action && rect.height == 3));
        }
    }

    #[test]
    fn context_native_rename_and_delete_retain_occupancy_and_reject_replacement() {
        let (project, mut hierarchy) = native_fixture();
        let (work, requests) = mpsc::channel();
        let owner = super::super::KanbanAgent::Native("native-b".into());
        let mut state = State::default();
        state.sync_project(Some(&project));
        state.sync_native(Some(&project), &hierarchy, &[]);
        state.context_action(&owner, true, &[], &models(), &work);
        state.draft.as_mut().unwrap().name = Input::new("New native name");
        render_roster(&mut state, &[], &[], (120, 40));
        key(&mut state, KeyCode::Enter, &[], &work);
        let Work::NativeAgent(id, NativeRequest::Edit(pane, body)) = requests.try_recv().unwrap() else {
            panic!("native context rename must use the existing guarded endpoint")
        };
        assert_eq!(id, project.id);
        assert_eq!(pane, "native-b");
        assert_eq!(body.tab_id, "tab-b");
        assert_eq!(body.expected_name, "Live Bex");
        assert_eq!(body.expected_occupancy_id, hierarchy.agents[1].occupancy_id.unwrap());
        state.receive_native(&Ok(hierarchy.clone()));
        state.context_action(&owner, true, &[], &models(), &work);
        hierarchy.agents[1].occupancy_id = Some(uuid::Uuid::from_u128(999));
        state.invalidate_native();
        state.sync_native(Some(&project), &hierarchy, &[]);
        render_roster(&mut state, &[], &[], (120, 40));
        key(&mut state, KeyCode::Enter, &[], &work);
        assert!(requests.try_recv().is_err());
        key(&mut state, KeyCode::Esc, &[], &work);
        hierarchy.agents[1].native_mutable = false;
        state.invalidate_native();
        state.sync_native(Some(&project), &hierarchy, &[]);
        state.context_action(&owner, true, &[], &models(), &work);
        assert!(state.draft.is_none());
        assert!(requests.try_recv().is_err());
        // Roster permits deleting an observed occupancy even if renaming is protected.
        state.context_action(&owner, false, &[], &models(), &work);
        let Work::NativeAgent(_, NativeRequest::Delete(pane, target, occupancy)) =
            requests.try_recv().unwrap() else { panic!("native delete expected") };
        assert_eq!(pane, "native-b");
        assert_eq!(target.tab_id, "tab-b");
        assert_eq!(occupancy, uuid::Uuid::from_u128(999));
    }

    #[test]
    fn overview_has_no_hidden_header_close_and_footer_close_stays_reachable() {
        let (work, requests) = mpsc::channel();
        let mut state = State {
            active: true,
            focus: 5,
            project: Some(herdr_trackr::types::DEFAULT_PROJECT_ID),
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| {
                state.draw(
                    frame,
                    &mut Default::default(),
                    &[],
                    &[],
                    &[],
                    false,
                    false,
                    1,
                )
            })
            .unwrap();
        let former_close = view::editor_close(Rect::new(0, 0, 120, 40));
        state.mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: former_close.x + former_close.width / 2,
                row: former_close.y + former_close.height / 2,
                modifiers: KeyModifiers::NONE,
            },
            &[],
            &models(),
            &work,
        );
        assert!(state.active, "the empty header corner cannot close Agents");
        key(&mut state, KeyCode::Up, &[], &work);
        key(&mut state, KeyCode::Enter, &[], &work);
        assert!(state.active, "Up cannot focus an invisible header control");
        key(&mut state, KeyCode::BackTab, &[], &work);
        key(&mut state, KeyCode::Enter, &[], &work);
        assert!(!state.active, "the footer Close remains keyboard reachable");
        assert!(requests.try_recv().is_err(),);
    }

    #[test]
    fn space_controls_exact_owner_and_never_retargets_a_missing_selection() {
        let (work, requests) = mpsc::channel();
        let mut agents = [agent(1), agent(2)];
        let mut state = State {
            selected: Some(agents[1].id),
            ..State::default()
        };
        key(&mut state, KeyCode::Char(' '), &agents, &work);
        assert!(matches!(
            requests.try_recv(),
            Ok(Work::ManagedAgent(Request::Playback(id, false))) if id == agents[1].id
        ));
        key(&mut state, KeyCode::Char(' '), &agents, &work);
        assert!(
            requests.try_recv().is_err(),
            "pending control is not duplicated"
        );
        agents[1].paused = true;
        state.receive(&Ok(Change::Saved(agents[1].clone())));
        key(&mut state, KeyCode::Char(' '), &agents, &work);
        assert!(matches!(
            requests.try_recv(),
            Ok(Work::ManagedAgent(Request::Playback(id, true))) if id == agents[1].id
        ));
        state.receive(&Ok(Change::Saved(agents[1].clone())));
        key(&mut state, KeyCode::Char(' '), &agents[..1], &work);
        assert!(
            requests.try_recv().is_err(),
            "missing owner must not target its neighbor"
        );
        assert_eq!(state.selected, Some(agents[1].id));
    }

    #[test]
    fn editor_space_never_controls_playback_and_failures_keep_drafts() {
        let (work, requests) = mpsc::channel();
        let agents = [agent(1)];
        let mut state = State {
            selected: Some(agents[0].id),
            ..State::default()
        };
        key(&mut state, KeyCode::Char('e'), &agents, &work);
        state.draft.as_mut().unwrap().name = Input::new("Keep");
        key(&mut state, KeyCode::End, &agents, &work);
        key(&mut state, KeyCode::Char(' '), &agents, &work);
        assert_eq!(state.draft.as_ref().unwrap().name.text, "Keep ");
        assert!(requests.try_recv().is_err());
        state.action(Action::Save, &agents, &models(), &work);
        assert!(matches!(
            requests.try_recv(),
            Ok(Work::ManagedAgent(Request::Edit(id, _))) if id == agents[0].id
        ));
        state.receive(&Err(Failure {
            message: "Rejected".into(),
            uncertain: false,
        }));
        assert_eq!(state.draft.as_ref().unwrap().name.text, "Keep ");
        key(&mut state, KeyCode::Delete, &agents, &work);
        assert!(state.draft.is_some());
        assert!(requests.try_recv().is_err(), "text editing never deletes the owner");
    }

    #[test]
    fn one_delete_activation_targets_only_the_selected_managed_owner() {
        let (work, requests) = mpsc::channel();
        let agents = [agent(1), agent(2)];
        key(&mut State::default(), KeyCode::Delete, &agents, &work);
        assert!(requests.try_recv().is_err(), "Delete cannot pick an owner");
        for (code, focus) in [(KeyCode::Char('d'), 0), (KeyCode::Delete, 0), (KeyCode::Enter, 3)] {
            let mut state = State { selected: Some(agents[1].id), focus, ..State::default() };
            render_roster(&mut state, &agents, &[], (120, 40));
            for ignored in [
                KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat),
                KeyEvent::new(code, KeyModifiers::CONTROL),
            ] {
                state.key(ignored, &agents, &[], &work, &mut Clipboard::Memory(String::new()));
            }
            assert!(requests.try_recv().is_err());
            key(&mut state, code, &agents, &work);
            assert!(matches!(
                requests.try_recv(),
                Ok(Work::ManagedAgent(Request::Delete(id))) if id == agents[1].id
            ));
            key(&mut state, code, &agents, &work);
            assert!(requests.try_recv().is_err(), "a pending delete is not repeated");
            state.receive(&Ok(Change::Deleted(agents[1].id)));
            render_roster(&mut state, &agents[..1], &[], (120, 40));
            key(&mut state, KeyCode::Delete, &agents[..1], &work);
            assert!(requests.try_recv().is_err(), "a removed owner never targets its neighbor");
            assert!(!state.hits.iter().any(|(_, hit)| *hit == Action::Delete));
            key(&mut state, KeyCode::Down, &agents[..1], &work);
            assert_eq!(state.selected, Some(agents[1].id), "moving focus must not arm a neighbor");
            assert!(state.take_pick().is_none());
        }
    }

    #[test]
    fn edited_identity_selects_model_and_submits_complete_replacement_without_retargeting() {
        let (work, requests) = mpsc::channel();
        let agents = [agent(1)];
        let mut state = State {
            selected: Some(agents[0].id),
            ..State::default()
        };
        key(&mut state, KeyCode::Char('e'), &agents, &work);
        render_roster(&mut state, &agents, &[], (120, 40));
        key(&mut state, KeyCode::Down, &agents, &work);
        assert_eq!(state.focused_action(), Some(Action::Field(1)));
        key(&mut state, KeyCode::Char('>'), &agents, &work);
        assert!(requests.try_recv().is_err());
        for _ in 0..3 { key(&mut state, KeyCode::Tab, &agents, &work); }
        assert_eq!(state.focused_action(), Some(Action::Save));
        key(&mut state, KeyCode::Enter, &agents, &work);
        let Work::ManagedAgent(Request::Edit(id, body)) = requests.try_recv().unwrap() else {
            panic!("edit expected")
        };
        assert_eq!(id, agents[0].id);
        assert_eq!(
            body,
            json!({"name":"Same name","color":"#89b4fa","model":"provider/other"})
        );
    }

    #[test]
    fn playback_mouse_hit_requires_visible_control_current_identity_and_known_outcome() {
        let (work, requests) = mpsc::channel();
        let agents = [agent(1), agent(2)];
        let mut state = State {
            selected: Some(agents[1].id),
            details_open: true,
            ..State::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| {
                state.draw(
                    frame,
                    &mut Default::default(),
                    &agents,
                    &[],
                    &[],
                    false,
                    false,
                    1,
                )
            })
            .unwrap();
        let rect = state
            .hits
            .iter()
            .find_map(|(rect, action)| matches!(action, Action::Playback(_, _)).then_some(*rect))
            .unwrap();
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        };
        state.selected = Some(agents[0].id);
        state.mouse(click, &agents, &[], &work);
        assert!(
            requests.try_recv().is_err(),
            "stale hit cannot control a different owner"
        );
        state.selected = Some(agents[1].id);
        state.mouse(click, &agents, &[], &work);
        assert!(matches!(
            requests.try_recv(),
            Ok(Work::ManagedAgent(Request::Playback(id, false))) if id == agents[1].id
        ));
        state.receive(&Err(Failure {
            message: "Timeout".into(),
            uncertain: true,
        }));
        key(&mut state, KeyCode::Char(' '), &agents, &work);
        assert!(requests.try_recv().is_err());
        terminal
            .draw(|frame| {
                state.draw(
                    frame,
                    &mut Default::default(),
                    &agents,
                    &[],
                    &[],
                    false,
                    false,
                    1,
                )
            })
            .unwrap();
        assert!(
            !state
                .hits
                .iter()
                .any(|(_, action)| matches!(action, Action::Playback(_, _)))
        );
        state.refreshed();
        state.focus = 4;
        terminal
            .draw(|frame| {
                state.draw(
                    frame,
                    &mut Default::default(),
                    &agents,
                    &[],
                    &[],
                    false,
                    false,
                    1,
                )
            })
            .unwrap();
        key(&mut state, KeyCode::Char(' '), &agents, &work);
        assert!(matches!(
            requests.try_recv(),
            Ok(Work::ManagedAgent(Request::Playback(_, false)))
        ));
        state.receive(&Ok(Change::Saved(agents[1].clone())));
        let mut tiny = Terminal::new(TestBackend::new(40, 8)).unwrap();
        state.focus = 4;
        tiny.draw(|frame| {
            state.draw(
                frame,
                &mut Default::default(),
                &agents,
                &[],
                &[],
                false,
                false,
                1,
            )
        })
        .unwrap();
        assert!(
            !state
                .hits
                .iter()
                .any(|(_, action)| matches!(action, Action::Playback(_, _)))
        );
        assert_ne!(state.focus, 4, "hidden playback must lose keyboard focus");
        assert!(state.focus_is_visible(state.focus),
            "focus must move to an action still visible in the narrow footer");
        key(&mut state, KeyCode::Char(' '), &[], &work);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn selected_scene_button_keeps_rounded_fill_out_of_ansi_corners() {
        let mut scene = super::super::graphics::Scene::default();
        scene.enabled = true;
        let rect = Rect::new(2, 1, 12, 3);
        let mut terminal = Terminal::new(TestBackend::new(16, 6)).unwrap();
        terminal
            .draw(|frame| {
                super::super::menu::scene_button(
                    frame,
                    &mut scene,
                    Line::from("Selected"),
                    rect,
                    true,
                    true,
                    false,
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(
            buffer[(rect.x, rect.y)].bg,
            Color::Reset,
            "the SIXEL renderer owns the rounded selected fill"
        );
        assert_eq!(
            buffer[(rect.x + 1, rect.y + 1)].bg,
            super::super::menu::FOCUSED_FILL
        );
        assert_eq!(
            scene.buttons[0].background,
            super::super::menu::FOCUSED_FILL
        );
    }

    #[test]
    fn compact_details_actions_remain_visible_and_keep_exact_owner() {
        let owner = agent(2);
        let agents = [agent(1), owner.clone()];
        for size in [(80, 24), (40, 16)] {
            let (work, requests) = mpsc::channel();
            let mut state = State {
                selected: Some(owner.id),
                details_open: true,
                focus: 4,
                ..State::default()
            };
            let _ = render_roster(&mut state, &agents, &[], size);
            for expected in [Action::Edit, Action::Playback(owner.id, owner.paused)] {
                let rect = state
                    .hits
                    .iter()
                    .find_map(|(rect, action)| (*action == expected).then_some(*rect))
                    .expect("compact Details action remains visible");
                assert!(rect.right() <= size.0 && rect.bottom() <= size.1);
            }
            assert!(
                state
                    .hits
                    .iter()
                    .any(|(_, action)| *action == Action::Select(owner.id)),
                "the selected owner row remains visible while Details is open"
            );
            assert_eq!(state.focus, 4, "visible owner playback retains focus");
            key(&mut state, KeyCode::Enter, &agents, &work);
            assert!(matches!(
                requests.try_recv(),
                Ok(Work::ManagedAgent(Request::Playback(id, false))) if id == owner.id
            ));
        }
    }

    #[test]
    fn overview_actions_traverse_in_order_and_edit_exact_selected_owner() {
        let agents = [agent(1), agent(2)];
        for size in [(120, 40), (80, 24), (40, 16), (20, 12)] {
            for navigation in [KeyCode::Tab, KeyCode::Right] {
                let (work, requests) = mpsc::channel();
                let mut state = State {
                    project: Some(agents[1].project_id),
                    selected: Some(agents[1].id),
                    focus: 1,
                    ..Default::default()
                };
                render_roster(&mut state, &agents, &[], size);
                for (focus, action) in [
                    (2, Action::Details), (8, Action::Edit),
                    (3, Action::Delete), (7, Action::Close),
                ] {
                    if navigation == KeyCode::Right && !state.focus_is_visible(focus) {
                        // Tab scrolls the narrow footer; a geometric arrow cannot target a clipped button.
                        let previous = state.focus;
                        key(&mut state, navigation, &agents, &work);
                        assert_ne!(state.focus, focus);
                        assert!(requests.try_recv().is_err());
                        state.focus = previous;
                        key(&mut state, KeyCode::Tab, &agents, &work);
                    } else {
                        key(&mut state, navigation, &agents, &work);
                    }
                    render_roster(&mut state, &agents, &[], size);
                    assert_eq!(state.focus, focus);
                    let rect = state.hits.iter().find_map(|(rect, hit)| {
                        (*hit == action).then_some(*rect)
                    }).expect("focused overview action is reachable");
                    assert!(rect.right() <= size.0 && rect.bottom() <= size.1);
                }
                let reverse = if navigation == KeyCode::Tab { KeyCode::BackTab } else { KeyCode::Left };
                let code = if reverse == KeyCode::Left && !state.focus_is_visible(3) { KeyCode::BackTab } else { reverse };
                key(&mut state, code, &agents, &work);
                render_roster(&mut state, &agents, &[], size);
                assert_eq!(state.focus, 3);
                let code = if reverse == KeyCode::Left && !state.focus_is_visible(8) { KeyCode::BackTab } else { reverse };
                key(&mut state, code, &agents, &work);
                render_roster(&mut state, &agents, &[], size);
                assert_eq!(state.focus, 8);
                assert_eq!(state.hits.iter().filter(|(_, action)| *action == Action::Edit).count(), 1);
                key(&mut state, KeyCode::Enter, &agents, &work);
                assert_eq!(state.draft.as_ref().unwrap().id, Some(agents[1].id));
                assert!(requests.try_recv().is_err());
            }
        }
        for mouse in [false, true] {
            let (work, requests) = mpsc::channel();
            let mut state = State {
                project: Some(agents[1].project_id),
                selected: Some(agents[1].id),
                focus: 8,
                ..Default::default()
            };
            render_roster(&mut state, &agents, &[], (120, 40));
            let actions: Vec<_> = state.hits.iter().filter_map(|(rect, action)| {
                matches!(action, Action::New | Action::Details | Action::Edit | Action::Delete | Action::Close)
                    .then_some((*rect, *action))
            }).collect();
            assert_eq!(actions.iter().map(|(_, action)| *action).collect::<Vec<_>>(),
                [Action::New, Action::Details, Action::Edit, Action::Delete, Action::Close]);
            assert!(actions.windows(2).all(|pair| pair[0].0.right() <= pair[1].0.x));
            if mouse {
                let rect = actions[2].0;
                state.mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: rect.x, row: rect.y,
                    modifiers: KeyModifiers::NONE,
                }, &agents, &models(), &work);
            } else {
                key(&mut state, KeyCode::Enter, &agents, &work);
            }
            assert_eq!(state.draft.as_ref().unwrap().id, Some(agents[1].id));
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn compact_overview_keeps_scrollable_owner_row_and_all_footer_actions() {
        let mut owner = agent(2);
        owner.model = "openai-codex/gpt-6-astra".into();
        let agents = [agent(1), owner.clone()];
        let mut state = State {
            selected: Some(owner.id),
            project: Some(owner.project_id),
            capacity: Some(16),
            ..State::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
        let mut scene = super::super::graphics::Scene::default();
        scene.enabled = true;
        terminal
            .draw(|frame| state.draw(frame, &mut scene, &agents, &[], &models(), false, false, 1))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        let selected_row = state
            .hits
            .iter()
            .find_map(|(rect, action)| (*action == Action::Select(owner.id)).then_some(*rect))
            .expect("compact overview keeps the selected owner row visible");
        assert!(selected_row.right() <= 40 && selected_row.bottom() <= 16);
        assert!(rendered.contains(owner.name.as_str()));
        for (focus, action) in [
            (1, Action::New), (2, Action::Details), (8, Action::Edit),
            (3, Action::Delete), (7, Action::Close),
        ] {
            state.focus = focus;
            render_roster(&mut state, &agents, &[], (40, 16));
            assert!(
                state.hits.iter().any(|(_, hit)| *hit == action),
                "compact footer action {action:?} remains available"
            );
        }
        assert_eq!(state.selected, Some(owner.id));
    }

    #[test]
    fn unavailable_capacity_is_visible_without_fabricated_limit_actions() {
        let owner = agent(1);
        let agents = [owner];
        let mut state = State {
            project: Some(herdr_trackr::types::DEFAULT_PROJECT_ID),
            selected: Some(agents[0].id),
            ..State::default()
        };
        let rendered = render_roster(&mut state, &agents, &[], (120, 40));
        assert!(rendered.contains("Managed agents: (1/unavailable)"));
        assert!(!rendered.contains("(1/unavailable),"));
        assert!(rendered.contains("Unavailable"));
        assert!(
            state
                .hits
                .iter()
                .any(|(_, action)| matches!(action, Action::New)),
            "an unavailable limit does not fabricate a cap that blocks creation"
        );
        assert!(state.hits.iter().all(|(_, action)| !matches!(
            action,
            Action::LimitFocus(false) | Action::CapacityStep(_)
        )));
    }

    #[test]
    fn keyboard_traverses_visible_details_and_numeric_controls() {
        let (work, requests) = mpsc::channel();
        let agents = [agent(1), agent(2), agent(3)];
        let mut state = State {
            project: Some(herdr_trackr::types::DEFAULT_PROJECT_ID),
            capacity: Some(16),
            parallelism: 4,
            selected: Some(agents[0].id),
            details_open: true,
            ..State::default()
        };
        render_roster(&mut state, &agents, &[], (120, 60));
        key(&mut state, KeyCode::Down, &agents, &work);
        assert_eq!(state.selected, Some(agents[0].id));
        assert!(state.take_pick().is_none());
        key(&mut state, KeyCode::Delete, &agents, &work);
        assert!(requests.try_recv().is_err(), "a browsed row must not delete the armed or focused owner");
        key(&mut state, KeyCode::Down, &agents, &work);
        assert_eq!(state.focused_action(), Some(Action::Select(agents[2].id)));
        key(&mut state, KeyCode::Enter, &agents, &work);
        assert_eq!(state.selected, Some(agents[2].id));
        let _ = render_roster(&mut state, &agents, &[], (80, 24));
        for (focus, action) in [
            (1, Action::New),
            (2, Action::Details),
            (8, Action::Edit),
            (3, Action::Delete),
            (7, Action::Close),
            (4, Action::Playback(agents[2].id, false)),
        ] {
            key(&mut state, KeyCode::Tab, &agents, &work);
            assert_eq!(state.focus, focus);
            assert!(state.focus_is_visible(state.focus));
            assert!(state.hits.iter().any(|(_, hit)| *hit == action));
        }
        key(&mut state, KeyCode::Enter, &agents, &work);
        assert!(matches!(
            requests.try_recv(),
            Ok(Work::ManagedAgent(Request::Playback(id, false))) if id == agents[2].id
        ));
        state.receive(&Ok(Change::Saved(agents[2].clone())));
        render_roster(&mut state, &agents, &[], (120, 40));
        state.focus_action(Action::LimitFocus(false));
        key(&mut state, KeyCode::Left, &agents, &work);
        assert_eq!(state.focused_action(), Some(Action::LimitFocus(true)));
        key(&mut state, KeyCode::Enter, &agents, &work);
        assert!(requests.try_recv().is_err());
        key(&mut state, KeyCode::Char('<'), &agents, &work);
        assert!(matches!(
            requests.try_recv(),
            Ok(Work::ProjectParallelism(_, 3))
        ));
        key(&mut state, KeyCode::Char('<'), &agents, &work);
        assert!(
            requests.try_recv().is_err(),
            "pending limit writes are not duplicated"
        );
    }

    #[test]
    fn numeric_group_focus_fills_all_enabled_controls_and_retains_exact_owner() {
        let owner = agent(1);
        for part in [Action::ParallelStep(false), Action::LimitFocus(true), Action::ParallelStep(true)] {
            let mut state = State {
                project: Some(owner.project_id),
                capacity: Some(16),
                selected: Some(owner.id),
                ..Default::default()
            };
            state.focus_action(part);
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
            terminal
                .draw(|frame| {
                    state.draw(
                        frame,
                        &mut Default::default(),
                        std::slice::from_ref(&owner),
                        &[],
                        &[],
                        false,
                        false,
                        4,
                    )
                })
                .unwrap();
            for action in [
                Action::ParallelStep(false),
                Action::LimitFocus(true),
                Action::ParallelStep(true),
            ] {
                let rect = state
                    .hits
                    .iter()
                    .find_map(|(rect, target)| (*target == action).then_some(*rect))
                    .unwrap();
                assert_eq!(
                    terminal.backend().buffer()[(rect.x, rect.y)].fg,
                    view::MENU_SELECTED_BORDER,
                    "all enabled controls in one numeric group share the selected outline"
                );
                assert_eq!(
                    terminal.backend().buffer()[(rect.x + rect.width / 2, rect.y + 1)].bg,
                    super::super::menu::FOCUSED_FILL,
                    "all enabled controls in one numeric group share the selected fill"
                );
            }
            let owner_rect = state
                .hits
                .iter()
                .find_map(|(rect, target)| (*target == Action::Select(owner.id)).then_some(*rect))
                .unwrap();
            assert_ne!(
                terminal.backend().buffer()[(owner_rect.x, owner_rect.y)].fg,
                view::MENU_SELECTED_BORDER
            );
            assert_eq!(
                state.selected,
                Some(owner.id),
                "numeric focus retains the exact details/action owner"
            );
        }

        let mut state = State {
            project: Some(owner.project_id),
            capacity: Some(16),
            selected: Some(owner.id),
            focus: 5,
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| {
                state.draw(
                    frame,
                    &mut Default::default(),
                    std::slice::from_ref(&owner),
                    &[],
                    &[],
                    false,
                    false,
                    16,
                )
            })
            .unwrap();
        assert!(
            state
                .hits
                .iter()
                .all(|(_, action)| !matches!(action, Action::ParallelStep(true))),
            "the increment at its numeric limit has no actionable hit target"
        );
    }

    #[test]
    fn compact_agent_editor_reveals_each_focused_field_and_palette() {
        let (work, _) = mpsc::channel();
        for (width, height) in [(80, 24), (40, 16)] {
            let mut state = State::default();
            state.action(Action::New, &[], &models(), &work);
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            for focus in 0..3 {
                let mut scene = super::super::graphics::Scene::default();
                scene.enabled = true;
                terminal
                    .draw(|frame| {
                        state.draw(frame, &mut scene, &[], &[], &models(), false, false, 4)
                    })
                    .unwrap();
                let field = state
                    .hits
                    .iter()
                    .find_map(|(rect, action)| (*action == Action::Field(focus)).then_some(*rect))
                    .unwrap();
                assert!(
                    !field.is_empty(),
                    "the focused editor field must stay visible"
                );
                if focus == 2 {
                    for forward in [false, true] {
                        assert!(
                            state.hits.iter().any(|(rect, action)| !rect.is_empty()
                                && *action == Action::Color(forward))
                        );
                    }
                }
                key(&mut state, KeyCode::Tab, &[], &work);
            }
        }
    }

    #[test]
    fn shifted_limit_adjustment_keeps_confirmation_pending_unknown_and_bound_fences() {
        let (work, requests) = mpsc::channel();
        let id = herdr_trackr::types::DEFAULT_PROJECT_ID;
        let mut state = State {
            project: Some(id),
            parallelism: 4,
            focus: 5,
            ..Default::default()
        };
        let mut clipboard = Clipboard::Memory(String::new());
        let shift_left = KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT);
        render_roster(&mut state, &[], &[], (120, 40));
        state.key(shift_left, &[], &[], &work, &mut clipboard);
        assert!(
            matches!(requests.try_recv(), Ok(Work::ProjectParallelism(owner, 3)) if owner == id)
        );
        assert_eq!(state.parallelism, 4, "display waits for confirmation");
        state.key(shift_left, &[], &[], &work, &mut clipboard);
        assert!(requests.try_recv().is_err(), "pending write cannot repeat");
        state.receive_project(
            id,
            &Err(Failure {
                message: "Lost response".into(),
                uncertain: true,
            }),
        );
        key(&mut state, KeyCode::Char('<'), &[], &work);
        assert!(
            requests.try_recv().is_err(),
            "unknown outcome requires reconciliation"
        );
        state.projects_refreshed();
        state.sync_project(Some(&Project {
            id,
            name: "Project".into(),
            max_parallel_tasks: 1,
            max_agents: 16,
            workspace_binding: Default::default(),
        }));
        state.key(shift_left, &[], &[], &work, &mut clipboard);
        assert!(requests.try_recv().is_err(), "lower bound cannot wrap");
        state.parallelism = 16;
        state.key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            &[],
            &[],
            &work,
            &mut clipboard,
        );
        assert!(requests.try_recv().is_err(), "upper bound cannot wrap");
        state.parallelism = 4;
        state.project = None;
        key(&mut state, KeyCode::Char('>'), &[], &work);
        assert!(
            requests.try_recv().is_err(),
            "unavailable project cannot own adjustment"
        );
    }

    #[test]
    fn shifted_model_cycles_preserve_text_selection_and_plain_arrow_navigation() {
        let (work, requests) = mpsc::channel();
        let agents = [agent(1)];
        let mut state = State {
            selected: Some(agents[0].id),
            ..Default::default()
        };
        let mut clipboard = Clipboard::Memory(String::new());
        key(&mut state, KeyCode::Char('e'), &agents, &work);
        render_roster(&mut state, &agents, &[], (120, 40));
        state.key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
            &agents,
            &models(),
            &work,
            &mut clipboard,
        );
        assert_eq!(
            state
                .draft
                .as_ref()
                .unwrap()
                .name
                .selected_text()
                .as_deref(),
            Some("e")
        );
        key(&mut state, KeyCode::Down, &agents, &work);
        key(&mut state, KeyCode::Enter, &agents, &work); // Value click, not the right arrow.
        assert_eq!(
            state.draft.as_ref().unwrap().model.as_deref(),
            Some("provider/same")
        );
        state.key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            &agents,
            &models(),
            &work,
            &mut clipboard,
        );
        assert_eq!(
            state.draft.as_ref().unwrap().model.as_deref(),
            Some("provider/other")
        );
        state.key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            &agents,
            &models(),
            &work,
            &mut clipboard,
        );
        assert_eq!(
            state.draft.as_ref().unwrap().model.as_deref(),
            Some("provider/other")
        );
        key(&mut state, KeyCode::Char('<'), &agents, &work);
        assert_eq!(
            state.draft.as_ref().unwrap().model.as_deref(),
            Some("provider/same")
        );
        assert!(
            requests.try_recv().is_err(),
            "selector adjustment does not submit the draft"
        );
    }

    #[test]
    fn palette_and_hex_are_neighboring_stops_not_individual_arrow_buttons() {
        let (work, requests) = mpsc::channel();
        let mut state = State::default();
        state.action(Action::New, &[], &models(), &work);
        render_roster(&mut state, &[], &[], (120, 40));
        let area = state.focus_stops().find(|(_, action)| *action == Action::ColorFocus).unwrap().0;
        for (rect, _) in state.hits.iter().filter(|(_, action)| action.focus_stop() == Action::ColorFocus) {
            assert_eq!(rect.intersection(area), *rect);
        }
        assert_eq!(state.focus_stops().filter(|(_, a)| *a == Action::ColorFocus).count(), 1);
        state.focus_action(Action::Field(2));
        key(&mut state, KeyCode::Left, &[], &work);
        assert_eq!(state.focused_action(), Some(Action::ColorFocus));
        key(&mut state, KeyCode::Enter, &[], &work);
        assert_eq!(state.draft.as_ref().unwrap().color.text, "#89b4fa");
        key(&mut state, KeyCode::Right, &[], &work);
        assert_eq!(state.focused_action(), Some(Action::Field(2)));
        key(&mut state, KeyCode::Enter, &[], &work);
        let cursor = state.draft.as_ref().unwrap().color.cursor;
        key(&mut state, KeyCode::Left, &[], &work);
        assert_eq!(state.draft.as_ref().unwrap().color.cursor, cursor - 1);
        assert_eq!(state.focused_action(), Some(Action::Field(2)));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn owner_names_keep_their_agent_ink_on_both_sides_of_a_focus_move() {
        let (project, hierarchy) = native_fixture();
        let (work, _) = mpsc::channel();
        let mut owner = agent(1);
        owner.name = "Managed".into();
        owner.color = "#12ab34".into();
        let managed = [owner];
        let mut state = State::default();
        state.sync_project(Some(&project));
        state.sync_native(Some(&project), &hierarchy, &[]);
        let mut terminal = Terminal::new(TestBackend::new(160, 60)).unwrap();
        for focus in [Action::Select(managed[0].id), Action::SelectNative(0)] {
            state.focus_action(focus);
            terminal.draw(|frame| state.draw(frame, &mut Default::default(), &managed, &[], &models(), false, false, 1)).unwrap();
            let buffer = terminal.backend().buffer();
            for (action, first, ink) in [
                (Action::Select(managed[0].id), "M", color(&managed[0].color).unwrap()),
                (Action::SelectNative(0), "L", RosterRow::Native(&state.natives[0], 0).color()),
            ] {
                let rect = state.hits.iter().find(|(_, hit)| *hit == action).unwrap().0;
                assert!((rect.y..rect.bottom()).any(|y| (rect.x..rect.right())
                    .any(|x| buffer[(x, y)].symbol() == first && buffer[(x, y)].fg == ink)));
            }
        }
        key(&mut state, KeyCode::Enter, &managed, &work);
        assert_eq!(state.selected_native.as_ref(), Some(&state.natives[0].key));
    }

    #[test]
    fn pastel_value_adjustment_is_separate_from_hex_text_selection() {
        let (work, requests) = mpsc::channel();
        let mut state = State::default();
        let mut clipboard = Clipboard::Memory(String::new());
        state.action(Action::New, &[], &models(), &work);
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| {
                state.draw(
                    frame,
                    &mut Default::default(),
                    &[],
                    &[],
                    &models(),
                    false,
                    false,
                    1,
                )
            })
            .unwrap();
        key(&mut state, KeyCode::Tab, &[], &work);
        key(&mut state, KeyCode::Tab, &[], &work);
        state.key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            &[],
            &models(),
            &work,
            &mut clipboard,
        );
        assert_eq!(state.draft.as_ref().unwrap().color.text, "#cba6f7");
        key(&mut state, KeyCode::Char('>'), &[], &work);
        assert_eq!(state.draft.as_ref().unwrap().color.text, "#f5c2e7");
        state.action(Action::Field(2), &[], &models(), &work);
        state.key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
            &[],
            &models(),
            &work,
            &mut clipboard,
        );
        let color = &state.draft.as_ref().unwrap().color;
        assert_eq!(color.text, "#f5c2e7");
        assert_eq!(color.selected_text().as_deref(), Some("7"));
        assert!(
            requests.try_recv().is_err(),
            "editing must not save the draft"
        );
    }

    #[test]
    fn limit_guards_keep_confirmed_values_and_require_refresh_after_unknown_outcome() {
        let (work, requests) = mpsc::channel();
        let id = herdr_trackr::types::DEFAULT_PROJECT_ID;
        let mut project = Project {
            id,
            name: "Project".into(),
            max_parallel_tasks: 4,
            max_agents: 16,
            workspace_binding: Default::default(),
        };
        let mut state = State::default();
        state.sync_project(Some(&project));
        state.action(Action::ParallelStep(true), &[], &[], &work);
        assert!(matches!(
            requests.try_recv(),
            Ok(Work::ProjectParallelism(owner, 5)) if owner == id
        ));
        assert_eq!(
            state.parallelism, 4,
            "requests do not optimistically alter values"
        );
        state.receive_project(uuid::Uuid::from_u128(999), &Ok(project.clone()));
        state.action(Action::CapacityStep(true), &[], &[], &work);
        assert!(
            requests.try_recv().is_err(),
            "another project cannot clear the pending fence"
        );
        state.receive_project(
            id,
            &Err(Failure {
                message: "Lost response".into(),
                uncertain: true,
            }),
        );
        state.open();
        state.action(Action::CapacityStep(true), &[], &[], &work);
        assert!(
            requests.try_recv().is_err(),
            "reopening does not clear uncertainty"
        );
        project.max_parallel_tasks = 5;
        state.projects_refreshed();
        state.sync_project(Some(&project));
        state.action(Action::ParallelStep(true), &[], &[], &work);
        assert!(matches!(
            requests.try_recv(),
            Ok(Work::ProjectParallelism(owner, 6)) if owner == id
        ));
        let _ = render_roster(&mut state, &[], &[], (120, 40));
        project.max_parallel_tasks = 6;
        state.receive_project(id, &Ok(project));
        assert_eq!(state.parallelism, 6);
        render_roster(&mut state, &[], &[], (120, 40));
        key(&mut state, KeyCode::Char('>'), &[], &work);
        assert!(
            matches!(
                requests.try_recv(),
                Ok(Work::ProjectParallelism(owner, 7)) if owner == id
            ),
            "a pending redraw must preserve keyboard adjustment after confirmation"
        );
    }

    #[test]
    fn limit_bounds_and_roster_capacity_block_invalid_requests() {
        let (work, requests) = mpsc::channel();
        let agents = [agent(1), agent(2)];
        let mut state = State {
            project: Some(herdr_trackr::types::DEFAULT_PROJECT_ID),
            ..State::default()
        };
        for (value, forward) in [(1, false), (16, true)] {
            state.parallelism = value;
            state.action(Action::ParallelStep(forward), &agents, &[], &work);
            assert!(requests.try_recv().is_err());
        }
        for (value, forward) in [(1, false), (u16::MAX, true), (2, false)] {
            state.capacity = Some(value);
            state.action(Action::CapacityStep(forward), &agents, &[], &work);
            assert!(requests.try_recv().is_err());
        }
        state.project = None;
        state.capacity = Some(16);
        state.action(Action::CapacityStep(true), &agents, &[], &work);
        assert!(
            requests.try_recv().is_err(),
            "an unavailable project cannot own a write"
        );
    }

    #[test]
    fn errors_stay_above_actions_without_replacing_keyboard_hints() {
        for editor in [false, true] {
            let agents = [agent(1)];
            let mut state = State {
                selected: Some(agents[0].id),
                ..State::default()
            };
            let (work, _) = mpsc::channel();
            if editor {
                state.action(Action::New, &agents, &[], &work);
            }
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            terminal
                .draw(|frame| {
                    state.draw(
                        frame,
                        &mut Default::default(),
                        &agents,
                        &[],
                        &[],
                        false,
                        false,
                        1,
                    )
                })
                .unwrap();
            let before = terminal.backend().buffer().clone();
            state.error = "A distinctive failure".into();
            terminal
                .draw(|frame| {
                    state.draw(
                        frame,
                        &mut Default::default(),
                        &agents,
                        &[],
                        &[],
                        false,
                        false,
                        1,
                    )
                })
                .unwrap();
            let after = terminal.backend().buffer();
            let hints_y = state
                .button_hits
                .iter()
                .map(|rect| rect.bottom())
                .max()
                .unwrap();
            for x in after.area.x..after.area.right() {
                assert_eq!(before[(x, hints_y)], after[(x, hints_y)]);
            }
            let actions_y = state.button_hits.iter().map(|rect| rect.y).min().unwrap();
            let row_text = |y| {
                (after.area.x..after.area.right())
                    .map(|x| after[(x, y)].symbol())
                    .collect::<String>()
            };
            assert!((after.area.y..actions_y).any(|y| row_text(y).contains(&state.error)));
        }
    }

    #[test]
    fn live_evidence_distinguishes_permission_retention_and_draining_work() {
        let mut owner = agent(1);
        let mut task: Task = serde_json::from_value(json!({
            "id": uuid::Uuid::from_u128(2),
            "project_id": owner.project_id,
            "agent_id": owner.id,
            "title": "Retained paused work",
            "task_kind": "standard", "status": "doing", "execution_state": "running"
        }))
        .unwrap();
        assert_eq!(
            agent_activity(&owner, std::slice::from_ref(&task)),
            "Permitted · Unknown"
        );
        task.execution_activity = Some(TaskExecutionActivity::Paused);
        assert_eq!(
            agent_activity(&owner, std::slice::from_ref(&task)),
            "Permitted · Armed"
        );
        task.execution_activity = Some(TaskExecutionActivity::Running);
        owner.paused = true;
        assert_eq!(
            agent_activity(&owner, std::slice::from_ref(&task)),
            "Paused · Running"
        );
        task.execution_activity = Some(TaskExecutionActivity::Waiting);
        assert_eq!(
            agent_activity(&owner, std::slice::from_ref(&task)),
            "Paused"
        );
        task.execution_activity = None;
        assert_eq!(
            agent_activity(&owner, std::slice::from_ref(&task)),
            "Paused · Unknown"
        );
        owner.paused = false;
        task.execution_activity = Some(TaskExecutionActivity::Running);
        assert_eq!(
            agent_activity(&owner, std::slice::from_ref(&task)),
            "Permitted · Running"
        );
        task.project_id = uuid::Uuid::from_u128(99);
        assert_eq!(
            agent_activity(&owner, std::slice::from_ref(&task)),
            "Permitted · Idle"
        );
        task.project_id = owner.project_id;
        task.agent_id = Some(uuid::Uuid::from_u128(99));
        assert_eq!(
            agent_activity(&owner, std::slice::from_ref(&task)),
            "Permitted · Idle"
        );
        task.agent_id = Some(owner.id);
        task.status = Status::Done;
        assert_eq!(
            agent_activity(&owner, std::slice::from_ref(&task)),
            "Permitted · Idle"
        );
    }

    #[test]
    fn details_keep_the_exact_armed_owner_while_another_control_has_focus() {
        let owner = agent(1);
        let task: Task = serde_json::from_value(json!({
            "id": uuid::Uuid::from_u128(2),
            "project_id": owner.project_id, "agent_id": owner.id,
            "title": "Retained paused work",
            "task_kind": "standard", "status": "doing", "execution_state": "running",
            "execution_activity": "paused"
        }))
        .unwrap();
        let mut foreign = task.clone();
        foreign.id = uuid::Uuid::from_u128(3);
        foreign.agent_id = Some(uuid::Uuid::from_u128(9));
        foreign.title = "Wrong same-name owner".into();
        let mut state = State {
            selected: Some(owner.id),
            focus: 5,
            ..Default::default()
        };
        let agents = [owner];
        let tasks = [task, foreign];
        let mut scene = super::super::graphics::Scene::default();
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal
            .draw(|frame| {
                state.draw_details(
                    &mut scene,
                    frame,
                    Rect::new(0, 0, 100, 12),
                    &agents,
                    &tasks,
                    false,
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text = (0..12)
            .map(|y| {
                (0..100)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Retained paused work"));
        assert!(text.contains("Doing · running · Paused at boundary"));
        assert!(!text.contains("Wrong same-name owner"));
    }

    #[test]
    fn policy_band_aligns_three_controls() {
        let agents = [agent(1), agent(2), agent(3)];
        for graphics in [false, true] {
            let mut state = State {
                active: true,
                project: Some(herdr_trackr::types::DEFAULT_PROJECT_ID),
                capacity: Some(7),
                project_playback_available: true,
                focus: 5,
                ..Default::default()
            };
            let mut scene = super::super::graphics::Scene::default();
            scene.reset(graphics);
            let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
            terminal
                .draw(|frame| {
                    state.draw(frame, &mut scene, &agents, &[], &[], false, false, 1);
                })
                .unwrap();
            let rendered: Vec<String> = (0..50)
                .map(|y| {
                    (0..160)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect()
                })
                .collect();
            let row = |text: &str| {
                rendered
                    .iter()
                    .position(|line| line.contains(text))
                    .unwrap_or_else(|| panic!("missing rendered text {text:?}"))
            };
            let policy_label = row("Project concurrency:");
            assert_eq!(policy_label, row("Project agent limit:"));
            assert_eq!(policy_label, row("Managed agents:"));
            assert!(rendered[policy_label].contains("(3/7)"));
            assert!(!rendered[policy_label].contains("(3/7),"));
            let selector = state
                .hits
                .iter()
                .find_map(|(rect, action)| {
                    matches!(action, Action::LimitFocus(true)).then_some(*rect)
                })
                .expect("Project concurrency selector");
            let limit_selector = state
                .hits
                .iter()
                .find_map(|(rect, action)| {
                    matches!(action, Action::LimitFocus(false)).then_some(*rect)
                })
                .expect("Project agent limit selector");
            let pause = state
                .hits
                .iter()
                .find_map(|(rect, action)| {
                    matches!(action, Action::ProjectPlayback).then_some(*rect)
                })
                .expect("Project Play control");
            let stepper_right = state
                .hits
                .iter()
                .find_map(|(rect, action)| {
                    matches!(action, Action::ParallelStep(true)).then_some(*rect)
                })
                .expect("enabled concurrency increment");
            assert!(limit_selector.width > selector.width, "the task column is wider than the agent column");
            assert_eq!(
                pause.width,
                project_playback_label(false).width() as u16 + 2,
                "project playback occupies only its compact-left control width"
            );
            let buffer = terminal.backend().buffer();
            for rect in [selector, stepper_right] {
                if graphics {
                    let button = scene
                        .buttons
                        .iter()
                        .find(|button| button.rect == rect)
                        .expect("selected numeric control appears in the rounded scene");
                    assert_eq!(button.background, super::super::menu::FOCUSED_FILL);
                    assert_eq!(button.border, view::MENU_SELECTED_BORDER);
                } else {
                    assert_eq!(
                        buffer[(rect.x + rect.width / 2, rect.y + rect.height / 2)].bg,
                        super::super::menu::FOCUSED_FILL
                    );
                    assert_eq!(buffer[(rect.x, rect.y)].fg, view::MENU_SELECTED_BORDER);
                }
            }
            assert_eq!(pause.y, selector.y, "play button shares selector row");
            assert_eq!(pause.height, selector.height);
            assert_eq!(row("Play project"), usize::from(selector.y + 1));
            assert_eq!(
                policy_label + 1,
                usize::from(selector.y),
                "labels immediately precede the controls"
            );
        }
    }

    #[test]
    fn project_limit_none_is_visible_and_disables_its_selector() {
        let owner = agent(1);
        let mut state = State {
            project: Some(owner.project_id),
            capacity: None,
            selected: Some(owner.id),
            focus: 6,
            ..Default::default()
        };
        let rendered = render_roster(&mut state, std::slice::from_ref(&owner), &[], (120, 40));
        assert!(rendered.contains("Project agent limit:"));
        assert!(rendered.contains("Unavailable"));
        assert!(
            !state.hits.iter().any(|(_, action)| matches!(
                action,
                Action::LimitFocus(false) | Action::CapacityStep(_)
            )),
            "an absent project limit has no focusable or actionable selector"
        );
        assert_ne!(state.focus, 6);
    }

    fn native_fixture() -> (Project, HerdrHierarchy) {
        use herdr_trackr::types::{AvailableAgent, AvailableSpace, WorkspaceBinding};
        let project = Project {
            id: herdr_trackr::types::DEFAULT_PROJECT_ID,
            name: "Native workspace".into(),
            max_agents: 1,
            max_parallel_tasks: 1,
            workspace_binding: WorkspaceBinding {
                status: WorkspaceBindingStatus::Ready,
                endpoint: Some("http://native".into()),
                server_incarnation: Some("incarnation".into()),
                workspace_id: Some("workspace".into()),
                durable_id: Some(uuid::Uuid::from_u128(100)),
                ..Default::default()
            },
        };
        let hierarchy = HerdrHierarchy {
            workspaces: vec![AvailableSpace {
                id: "workspace".into(),
                name: "Native workspace".into(),
                endpoint: "http://native".into(),
                server_incarnation: "incarnation".into(),
                native_durable_id: None,
            }],
            agents: vec![
                AvailableAgent {
                    id: "native-a".into(),
                    workspace_id: "workspace".into(),
                    tab_id: "tab-a".into(),
                    pane_id: "pane-a".into(),
                    name: "Live Ada".into(),
                    managed_agent_id: None,
                    native_mutable: true,
                    context_eligible: true,
                    occupancy_id: Some(uuid::Uuid::from_u128(101)),
                    native_session_file: None,
                },
                AvailableAgent {
                    id: "native-b".into(),
                    workspace_id: "workspace".into(),
                    tab_id: "tab-b".into(),
                    pane_id: "pane-b".into(),
                    name: "Live Bex".into(),
                    managed_agent_id: None,
                    native_mutable: true,
                    context_eligible: true,
                    occupancy_id: Some(uuid::Uuid::from_u128(102)),
                    native_session_file: None,
                },
            ],
            ..Default::default()
        };
        (project, hierarchy)
    }

    fn native_task(id: u128, native_id: &str, name: &str) -> Task {
        serde_json::from_value(json!({
            "id": uuid::Uuid::from_u128(id),
            "project_id": herdr_trackr::types::DEFAULT_PROJECT_ID,
            "title": "Observed native task",
            "task_kind": "standard", "status": "done", "execution_state": "succeeded",
            "model": "provider/observed",
            "native_source": {
                "endpoint": "http://native", "workspace_durable_id": uuid::Uuid::from_u128(100),
                "occupancy_id": uuid::Uuid::from_u128(101),
                "session_id": "session", "prompt_id": format!("prompt-{id}"),
                "session_file": "/native/session.jsonl", "agent_id": native_id,
                "tab_id": "observed-tab", "agent_name": name, "activity": "offline"
            }
        }))
        .unwrap()
    }

    #[test]
    fn independently_started_agents_keep_roster_actions_but_cannot_open_context() {
        let (project, mut hierarchy) = native_fixture();
        for live in &mut hierarchy.agents { live.context_eligible = false; }
        // Even an exact historical observation and current rename/delete rights are not enrollment.
        let mut task = native_task(90, "native-a", "Live Ada");
        let source = task.native_source.as_mut().unwrap();
        source.tab_id = hierarchy.agents[0].tab_id.clone();
        source.occupancy_id = hierarchy.agents[0].occupancy_id;
        let tasks = [task];
        let mut state = State::default();
        let (work, _) = mpsc::channel();
        state.sync_project(Some(&project));
        state.sync_native(Some(&project), &hierarchy, &tasks);
        state.action(Action::SelectNative(0), &[], &[], &work);
        let rendered = render_roster(&mut state, &[], &tasks, (160, 50));
        assert!(rendered.contains("Context") && rendered.contains("Live Ada") && rendered.contains("Live Bex"));
        assert!(!state.focus_is_reachable(2, &[]) && !state.focus_is_visible(2));
        for action in [Action::Edit, Action::Delete, Action::SelectNative(0), Action::SelectNative(1)] {
            assert!(state.hits.iter().any(|(_, a)| *a == action));
        }
        key(&mut state, KeyCode::Char('C'), &[], &work);
        state.action(Action::Details, &[], &[], &work);
        assert!(state.inspector.is_none());

        // A current enrolled occupant may be anonymous/non-mutable. The other row
        // stays visible, but must neither enable owner arrows nor be visited by them.
        hierarchy.agents[0].context_eligible = true;
        hierarchy.agents[0].native_mutable = false;
        state.hierarchy_received(true);
        state.sync_native(Some(&project), &hierarchy, &tasks);
        key(&mut state, KeyCode::Char('c'), &[], &work);
        state.inspector.as_mut().unwrap().focus_owner();
        render_roster(&mut state, &[], &tasks, (180, 60));
        let exit = state.inspector.as_mut().unwrap().key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT), &mut Clipboard::Memory(String::new()));
        assert!(matches!(exit, context::Exit::Stay), "the single owner's switch arrow is disabled");

        // A stale selected key cannot authorize the next occupant of the same pane;
        // the very next input must dismiss the inspector even before another draw.
        hierarchy.agents[0].occupancy_id = Some(uuid::Uuid::from_u128(999));
        state.hierarchy_received(true);
        state.sync_native(Some(&project), &hierarchy, &tasks);
        key(&mut state, KeyCode::Char('>'), &[], &work);
        assert!(state.inspector.is_none() && !state.button_enabled(Action::Details, &[]));
        state.action(Action::SelectNative(0), &[], &[], &work);
        state.action(Action::Details, &[], &[], &work);
        assert!(state.inspector.is_some());
        hierarchy.agents[0].context_eligible = false;
        state.hierarchy_received(true);
        state.sync_native(Some(&project), &hierarchy, &tasks);
        render_roster(&mut state, &[], &tasks, (160, 50));
        assert!(state.inspector.is_none() && !state.focus_is_visible(2));

        hierarchy.agents[0].context_eligible = true;
        hierarchy.agents[0].occupancy_id = None;
        state.hierarchy_received(true);
        state.sync_native(Some(&project), &hierarchy, &tasks);
        state.action(Action::SelectNative(0), &[], &[], &work);
        assert!(!state.button_enabled(Action::Details, &[]));
    }

    #[test]
    fn context_switcher_wraps_among_scoped_managed_and_enrolled_native_rows_only() {
        let (project, mut hierarchy) = native_fixture();
        let mut user = hierarchy.agents[0].clone();
        user.id = "independent".into();
        user.occupancy_id = Some(uuid::Uuid::from_u128(103));
        user.context_eligible = false;
        hierarchy.agents.insert(1, user);
        let mut foreign = agent(2);
        foreign.project_id = uuid::Uuid::from_u128(202);
        let agents = [foreign, agent(1)];
        let mut state = State::default();
        let (work, _) = mpsc::channel();
        state.sync_project(Some(&project));
        state.sync_native(Some(&project), &hierarchy, &[]);
        state.action(Action::Select(agents[1].id), &agents, &[], &work);
        state.take_pick();
        state.action(Action::Details, &agents, &[], &work);
        for (forward, native) in [
            (true, Some("native-a")), (true, Some("native-b")), (true, None),
            (false, Some("native-b")), (false, Some("native-a")), (false, None),
        ] {
            state.context_exit(context::Exit::Step(forward), &agents);
            let owner = &state.inspector.as_ref().unwrap().owner;
            if let Some(native) = native {
                assert!(matches!(owner, context::Owner::Native(key) if key.agent_id == native));
            } else {
                assert!(matches!(owner, context::Owner::Managed(p, id) if *p == project.id && *id == agents[1].id));
            }
            assert!(state.take_pick().is_none());
        }
    }

    #[test]
    fn context_uses_only_the_selected_native_owners_public_observation() {
        let (project, hierarchy) = native_fixture();
        let (work, _) = mpsc::channel();
        let mut matching = native_task(21, "native-a", "Live Ada");
        let source = matching.native_source.as_mut().unwrap();
        source.activity = NativeTaskActivity::Idle;
        source.occupancy_id = hierarchy.agents.iter().find(|a| a.id == "native-a").unwrap().occupancy_id;
        source.tab_id = "tab-a".into();
        matching.description = Some("visible request".into());
        let mut reused = matching.clone();
        reused.native_source.as_mut().unwrap().tab_id = "different-tab".into();
        reused.description = Some("different session request".into());
        let mut previous = matching.clone();
        previous.native_source.as_mut().unwrap().occupancy_id = Some(uuid::Uuid::from_u128(777));
        previous.description = Some("previous occupant request".into());
        let mut unverified = matching.clone();
        unverified.native_source.as_mut().unwrap().occupancy_id = None;
        unverified.description = Some("unverified legacy request".into());
        let tasks = [matching, reused, previous, unverified];
        let mut state = State::default();
        state.sync_project(Some(&project));
        state.invalidate_native();
        state.sync_native(Some(&project), &hierarchy, &tasks);
        state.action(Action::SelectNative(0), &[], &[], &work);
        state.action(Action::Details, &[], &[], &work);
        key(&mut state, KeyCode::F(3), &[], &work);
        assert!(state.inspector.as_ref().unwrap().page == context::Page::Live);
        assert!(!render_roster(&mut state, &[], &tasks, (180,60)).contains("visible request"));
        state.inspector.as_mut().unwrap().page = context::Page::History;
        let page = render_roster(&mut state, &[], &tasks, (180,60));
        assert!(page.contains("visible request"));
        assert!(!page.contains("different session request"));
        assert!(!page.contains("previous occupant request"));
        assert!(!page.contains("unverified legacy request"));
    }

    #[test]
    fn changing_context_owner_replaces_the_document_without_picking_a_pane() {
        let (project, hierarchy) = native_fixture();
        let (work, _) = mpsc::channel();
        let mut state = State::default();
        let mut tasks = [native_task(91, "native-a", "Live Ada"), native_task(92, "native-b", "Live Bex")];
        for (task, owner) in tasks.iter_mut().zip(&hierarchy.agents) {
            task.description = Some(format!("Document for {}", owner.id));
            let src = task.native_source.as_mut().unwrap();
            src.activity = NativeTaskActivity::Idle;
            src.occupancy_id = owner.occupancy_id;
            src.tab_id = owner.tab_id.clone();
        }
        state.sync_project(Some(&project));
        state.invalidate_native();
        state.sync_native(Some(&project), &hierarchy, &tasks);
        state.action(Action::SelectNative(0), &[], &[], &work);
        state.take_pick();
        key(&mut state, KeyCode::Char('c'), &[], &work);
        state.inspector.as_mut().unwrap().page = context::Page::History;
        assert!(render_roster(&mut state, &[], &tasks, (180, 60)).contains("Document for native-a"));
        state.inspector.as_mut().unwrap().focus_owner();
        key(&mut state, KeyCode::Char('>'), &[], &work);
        let second = render_roster(&mut state, &[], &tasks, (180, 60));
        assert!(second.contains("Document for native-b") && !second.contains("Document for native-a"));
        assert!(state.take_pick().is_none());
        state.key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT), &[], &[], &work, &mut Clipboard::Memory(String::new()));
        let first = render_roster(&mut state, &[], &tasks, (180, 60));
        assert!(first.contains("Document for native-a") && !first.contains("Document for native-b"));
        assert!(state.take_pick().is_none());
    }

    fn render_roster(
        state: &mut State,
        agents: &[ManagedAgent],
        tasks: &[Task],
        size: (u16, u16),
    ) -> String {
        let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).unwrap();
        terminal
            .draw(|frame| {
                state.draw(
                    frame,
                    &mut Default::default(),
                    agents,
                    tasks,
                    &models(),
                    false,
                    false,
                    state.parallelism.max(1),
                )
            })
            .unwrap();
        (0..size.1)
            .map(|y| {
                let line: String = (0..size.0)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect();
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn roster_labels_refresh_without_decorating_edit_names_or_native_guards() {
        let (project, mut hierarchy) = native_fixture();
        let mut managed = [agent(1)];
        let mut tasks = [native_task(1, "native-a", "Historical name")];
        tasks[0].native_source.as_mut().unwrap().tab_id = "tab-a".into();
        let mut state = State::default();
        state.sync_project(Some(&project));
        for (name, model, expected) in [
            ("Architecture", "openai-codex/gpt-6.2-astra", "Architecture (Astra)"),
            ("Engineering", "openai-codex/gpt-6-sol", "Engineering (Sol)"),
            ("Engineering", "openai-codex/gpt-6-luna", "Engineering (Luna)"),
            ("Engineering", "openai-codex/gpt-6.1-terra", "Engineering (Terra)"),
            ("Quality", "provider/custom", "Quality (provider/custom)"),
            ("Quality", "", "Quality"),
        ] {
            managed[0].name = name.into();
            managed[0].model = model.into();
            hierarchy.agents[0].name = name.into();
            tasks[0].model = (!model.is_empty()).then(|| model.to_owned());
            state.invalidate_native();
            state.sync_native(Some(&project), &hierarchy, &tasks);
            let rendered = render_roster(&mut state, &managed, &tasks, (160, 60));
            assert!(rendered.matches(expected).count() >= 2);
            assert_eq!(state.natives[0].name, name);
            assert_eq!(state.natives[0].model, model);
            assert_eq!(managed[0].name, name);
            let (work, requests) = mpsc::channel();
            state.reflect_owner(&super::super::KanbanAgent::Managed(managed[0].id));
            state.action(Action::Edit, &managed, &models(), &work);
            assert_eq!(state.draft.as_ref().unwrap().name.text, name);
            state.action(Action::Cancel, &managed, &models(), &work);
            state.reflect_owner(&super::super::KanbanAgent::Native("native-a".into()));
            state.action(Action::Edit, &managed, &models(), &work);
            assert_eq!(state.draft.as_ref().unwrap().name.text, name);
            state.draft.as_mut().unwrap().name = Input::new("Renamed");
            state.action(Action::Save, &managed, &models(), &work);
            let Work::NativeAgent(_, NativeRequest::Edit(_, body)) = requests.try_recv().unwrap() else {
                panic!("native rename expected");
            };
            assert_eq!(body.expected_name, name);
            assert_eq!(body.name, "Renamed");
            state.receive_native(&Ok(hierarchy.clone()));
        }
    }

    #[test]
    fn native_only_roster_renders_names_and_keeps_creation_available_at_managed_capacity() {
        let (project, hierarchy) = native_fixture();
        let (work, requests) = mpsc::channel();
        for size in [(120, 40), (60, 40), (80, 24)] {
            let mut state = State::default();
            state.sync_project(Some(&project));
            state.sync_native(Some(&project), &hierarchy, &[]);
            let rendered = render_roster(&mut state, &[], &[], size);
            assert!(rendered.contains("Live Ada"));
            key(&mut state, KeyCode::PageDown, &[], &work);
            let next = render_roster(&mut state, &[], &[], size);
            assert!(
                next.contains("Live Bex"),
                "native rows remain reachable when the body scrolls"
            );
            assert!(!rendered.contains("No agents yet"));
            assert!(
                state
                    .hits
                    .iter()
                    .any(|(_, action)| matches!(action, Action::New))
            );
            assert!(
                !state
                    .hits
                    .iter()
                    .any(|(_, action)| matches!(action, Action::Playback(_, _)))
            );
            key(&mut state, KeyCode::Char('n'), &[], &work);
            assert!(
                state.draft.is_some(),
                "native observations do not consume managed capacity"
            );
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn native_roster_history_only_enriches_current_inventory() {
        let (project, hierarchy) = native_fixture();
        let mut tasks = vec![
            native_task(1, "native-c", "Historical Cora"),
            native_task(2, "native-a", "Old Ada"),
            native_task(3, "native-d", "Historical Dara"),
            native_task(4, "native-a", "Latest Ada"),
        ];
        for index in [1, 3] {
            tasks[index].native_source.as_mut().unwrap().tab_id = "tab-a".into();
        }
        tasks[3].model = Some("provider/latest".into());
        tasks[3].native_source.as_mut().unwrap().activity = NativeTaskActivity::Idle;
        let before = serde_json::to_value(&tasks).unwrap();
        let mut state = State::default();
        state.sync_project(Some(&project));
        state.sync_native(Some(&project), &hierarchy, &tasks);
        assert_eq!(
            state
                .natives
                .iter()
                .map(|row| row.key.agent_id.as_str())
                .collect::<Vec<_>>(),
            vec!["native-a", "native-b"]
        );
        assert_eq!(state.natives[0].name, "Live Ada");
        assert_eq!(state.natives[0].model, "provider/latest");
        assert_eq!(state.natives[0].activity, Some(NativeTaskActivity::Idle));
        let rendered = render_roster(&mut state, &[], &tasks, (160, 60));
        assert!(rendered.contains("Live Ada"));
        assert!(rendered.contains("Live Bex"));
        assert!(!rendered.contains("Historical"));
        state.hierarchy_received(false);
        state.sync_native(Some(&project), &hierarchy, &tasks);
        assert!(
            state.natives.is_empty(),
            "unavailable hierarchy cannot become history-only inventory"
        );
        assert_eq!(
            serde_json::to_value(&tasks).unwrap(),
            before,
            "inventory must not erase or tombstone history"
        );
    }

    #[test]
    fn native_roster_fences_current_scope_and_observation_enrichment() {
        let (project, mut hierarchy) = native_fixture();
        let mut foreign_workspace = hierarchy.agents[0].clone();
        foreign_workspace.id = "foreign".into();
        foreign_workspace.workspace_id = "other-workspace".into();
        hierarchy.agents.push(foreign_workspace);
        let mut observation = native_task(1, "native-a", "Old Ada");
        observation.native_source.as_mut().unwrap().tab_id = "tab-a".into();
        for invalid in 0..8 {
            let mut task = observation.clone();
            match invalid {
                0 => task.project_id = uuid::Uuid::from_u128(999),
                1 => task.native_source.as_mut().unwrap().endpoint = "http://other".into(),
                2 => {
                    task.native_source.as_mut().unwrap().workspace_durable_id =
                        uuid::Uuid::from_u128(999)
                }
                3 => task.native_source.as_mut().unwrap().tab_id = "reused-tab".into(),
                4 => task.native_source.as_mut().unwrap().agent_deleted = true,
                5 => task.native_source.as_mut().unwrap().occupancy_id = Some(uuid::Uuid::from_u128(999)),
                6 => task.native_source.as_mut().unwrap().occupancy_id = None,
                _ => {}
            }
            let (rows, _) = native_agents(Some(&project), &hierarchy, &[task]);
            assert_eq!(
                rows.iter()
                    .map(|row| row.key.agent_id.as_str())
                    .collect::<Vec<_>>(),
                vec!["native-a", "native-b"]
            );
            assert_eq!(
                rows[0].activity.is_some(),
                invalid == 7,
                "only exact scoped history may enrich a live row"
            );
        }
        for invalid in 0..4 {
            let mut scoped = project.clone();
            match invalid {
                0 => scoped.workspace_binding.endpoint = Some("http://other-server".into()),
                1 => scoped.workspace_binding.server_incarnation = Some("old-incarnation".into()),
                2 => scoped.workspace_binding.workspace_id = Some("other-workspace".into()),
                _ => scoped.workspace_binding.status = WorkspaceBindingStatus::Disconnected,
            }
            assert!(
                native_agents(
                    Some(&scoped),
                    &hierarchy,
                    std::slice::from_ref(&observation),
                ).0
                .is_empty()
            );
        }
    }

    #[test]
    fn native_roster_excludes_owned_idle_agent_without_task_evidence() {
        let (project, mut hierarchy) = native_fixture();
        hierarchy.agents[0].name = "Owned idle agent".into();
        hierarchy.agents[0].managed_agent_id = Some(uuid::Uuid::from_u128(1));
        let mut state = State::default();
        state.sync_project(Some(&project));
        state.sync_native(Some(&project), &hierarchy, &[]);
        let rendered = render_roster(&mut state, &[], &[], (160, 60));
        assert!(!rendered.contains("Owned idle agent"));
        assert!(rendered.contains("Live Bex"));
    }

    #[test]
    fn completed_owner_followups_hide_only_exact_live_native_runtime() {
        use herdr_trackr::types::TaskAgentBinding;
        let (project, mut hierarchy) = native_fixture();
        hierarchy.agents[0].pane_id = "native-a".into();
        hierarchy.agents[1].name = "Live Ada".into();
        let managed = [agent(1)];
        let mut owned = native_task(1, "unused", "unused");
        owned.native_source = None;
        owned.agent_id = Some(managed[0].id);
        owned.agent_binding = Some(TaskAgentBinding {
            agent_id: "native-a".into(),
            tab_id: "tab-a".into(),
            name: "Live Ada".into(),
            model: "provider/owned".into(),
        });
        let mut followup = native_task(2, "native-a", "Live Ada");
        followup.native_source.as_mut().unwrap().tab_id = "tab-a".into();
        let tasks = [owned, followup];
        let mut state = State::default();
        state.sync_project(Some(&project));
        // A previous task used exactly this pane/tab/name, but no current owner
        // was attested. The operator must still see both native occupants.
        state.sync_native(Some(&project), &hierarchy, &tasks);
        assert_eq!(state.natives.len(), 2);
        hierarchy.agents[0].managed_agent_id = Some(managed[0].id);
        state.invalidate_native();
        state.sync_native(Some(&project), &hierarchy, &tasks);
        assert_eq!(
            state
                .natives
                .iter()
                .map(|row| row.key.agent_id.as_str())
                .collect::<Vec<_>>(),
            vec!["native-b"]
        );

        // Reused pane IDs with different tabs remain task history, not inventory.
        let mut history = tasks[1].clone();
        history.native_source.as_mut().unwrap().tab_id = "old-tab".into();
        history.native_source.as_mut().unwrap().agent_name = "Historical owner".into();
        let with_history = [tasks[0].clone(), tasks[1].clone(), history];
        state.invalidate_native();
        state.sync_native(Some(&project), &hierarchy, &with_history);
        assert_eq!(state.natives.len(), 1);
        assert_eq!(state.natives[0].key.agent_id, "native-b");

        // Missing runtime evidence never removes a durable managed roster owner.
        state.hierarchy_received(false);
        state.sync_native(Some(&project), &hierarchy, &tasks);
        assert!(state.natives.is_empty());
        assert_eq!(roster_rows(&managed, &state.natives).count(), 1);
        assert!(render_roster(&mut state, &managed, &tasks, (160, 60)).contains(&managed[0].name));
    }

    #[test]
    fn native_name_edit_keeps_exact_identity_and_rejects_changed_sources() {
        let (project, mut hierarchy) = native_fixture();
        let managed = [agent(1)];
        let (work, requests) = mpsc::channel();
        let mut state = State::default();
        state.sync_project(Some(&project));
        state.sync_native(Some(&project), &hierarchy, &[]);
        render_roster(&mut state, &managed, &[], (160, 60));
        key(&mut state, KeyCode::Down, &managed, &work);
        assert!(state.take_pick().is_none());
        key(&mut state, KeyCode::Enter, &managed, &work);
        let identity = state.selected_native.clone().unwrap();
        for focus in [2, 8] {
            key(&mut state, KeyCode::Tab, &managed, &work);
            render_roster(&mut state, &managed, &[], (160, 60));
            assert_eq!(state.focus, focus);
        }
        key(&mut state, KeyCode::Enter, &managed, &work);
        state.draft.as_mut().unwrap().name = Input::new("  Native renamed  ");
        render_roster(&mut state, &managed, &[], (160, 60));
        key(&mut state, KeyCode::Tab, &managed, &work);
        key(&mut state, KeyCode::Enter, &managed, &work);
        let Work::NativeAgent(project_id, NativeRequest::Edit(id, body)) =
            requests.try_recv().unwrap()
        else {
            panic!("native rename expected");
        };
        assert_eq!(project_id, project.id);
        assert_eq!(id, "native-a");
        assert_eq!(body.workspace_id, "workspace");
        assert_eq!(body.tab_id, "tab-a");
        assert_eq!(body.expected_name, "Live Ada");
        assert_eq!(body.name, "  Native renamed  ");
        hierarchy.agents[0].name = body.name;
        state.receive_native(&Ok(hierarchy.clone()));
        state.hierarchy_received(true);
        state.sync_native(Some(&project), &hierarchy, &[]);
        assert_eq!(state.selected_native.as_ref(), Some(&identity));
        for change in 0..7 {
            let mut fresh = hierarchy.clone();
            let mut current_project = project.clone();
            key(&mut state, KeyCode::Char('e'), &managed, &work);
            assert!(state.draft.is_some());
            match change {
                0 => fresh.agents[0].name = "Changed elsewhere".into(),
                1 => fresh.agents[0].tab_id = "replacement-tab".into(),
                2 => fresh.agents[0].native_mutable = false,
                3 => {
                    fresh.agents.remove(0);
                }
                4 => {
                    current_project.workspace_binding.server_incarnation =
                        Some("replacement".into())
                }
                5 => fresh.agents[0].occupancy_id = Some(uuid::Uuid::new_v4()),
                _ => current_project.id = uuid::Uuid::from_u128(999),
            };
            state.sync_project(Some(&current_project));
            state.invalidate_native();
            state.sync_native(Some(&current_project), &fresh, &[]);
            if change == 5 {
                state.reflect_owner(&super::super::KanbanAgent::Native("native-a".into()));
                assert_eq!(state.selected_native.as_ref(), Some(&identity));
                assert!(state.mutable_native().is_none());
                assert!(state.deletable_native().is_none());
            }
            state.action(Action::Save, &managed, &models(), &work);
            assert!(requests.try_recv().is_err());
            state.action(Action::Cancel, &managed, &models(), &work);
            state.sync_project(Some(&project));
            state.invalidate_native();
            state.sync_native(Some(&project), &hierarchy, &[]);
        }
        // Disappearance invalidates selection; history cannot recreate a mutation target.
        hierarchy.agents.clear();
        state.invalidate_native();
        state.sync_native(Some(&project), &hierarchy, &[native_task(10, "native-a", "Old")]);
        state.action(Action::SelectNative(0), &managed, &models(), &work);
        for code in [KeyCode::Char('e'), KeyCode::Char(' ')] {
            key(&mut state, code, &managed, &work);
        }
        assert!(state.draft.is_none());
        assert!(state.selected(&managed).is_none());
        key(&mut state, KeyCode::Delete, &managed, &work);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn native_mouse_edit_delete_and_unknown_outcomes_keep_exact_target() {
        let (project, mut hierarchy) = native_fixture();
        let managed = [agent(1)];
        let (work, requests) = mpsc::channel();
        let mut state = State::default();
        state.sync_project(Some(&project));
        state.sync_native(Some(&project), &hierarchy, &[]);
        render_roster(&mut state, &managed, &[], (160, 60));
        let click = |rect: Rect| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        };
        let hit = |state: &State, target: Action| {
            state
                .hits
                .iter()
                .find_map(|(rect, action)| (*action == target).then_some(*rect))
                .unwrap()
        };
        state.mouse(
            click(hit(&state, Action::SelectNative(1))),
            &managed,
            &models(),
            &work,
        );
        render_roster(&mut state, &managed, &[], (160, 60));
        state.mouse(click(hit(&state, Action::Edit)), &managed, &models(), &work);
        assert_eq!(
            state.draft.as_ref().unwrap().native.as_ref().unwrap().key,
            state.selected_native.clone().unwrap()
        );
        render_roster(&mut state, &managed, &[], (160, 60));
        assert!(state.hits.iter().all(|(_, action)| !matches!(
            action,
            Action::Model(_) | Action::Color(_) | Action::Field(1 | 2)
        )));
        key(&mut state, KeyCode::Esc, &managed, &work);
        // A shared worker may not be renamed, but its exact owner can be deleted.
        hierarchy.agents[1].native_mutable = false;
        state.invalidate_native();
        state.sync_native(Some(&project), &hierarchy, &[]);
        render_roster(&mut state, &managed, &[], (160, 60));
        state.mouse(
            click(hit(&state, Action::Delete)),
            &managed,
            &models(),
            &work,
        );
        let Work::NativeAgent(project_id, NativeRequest::Delete(id, target, _)) =
            requests.try_recv().unwrap()
        else {
            panic!("native delete expected");
        };
        assert_eq!(project_id, project.id);
        assert_eq!(id, "native-b");
        assert_eq!(target.workspace_id, "workspace");
        assert_eq!(target.tab_id, "tab-b");
        assert_eq!(target.expected_name, "Live Bex");
        state.receive_native(&Err(Failure {
            message: "Disconnected".into(),
            uncertain: true,
        }));
        key(&mut state, KeyCode::Enter, &managed, &work);
        key(&mut state, KeyCode::Delete, &managed, &work);
        assert!(requests.try_recv().is_err(), "unknown outcome requires hierarchy readback");
        let mut fresh = hierarchy.clone();
        fresh.agents.pop();
        state.hierarchy_received(true);
        state.sync_native(Some(&project), &fresh, &[]);
        state.refreshed();
        key(&mut state, KeyCode::Delete, &managed, &work);
        key(&mut state, KeyCode::Char(' '), &managed, &work);
        assert!(
            requests.try_recv().is_err(),
            "removed selection never retargets a managed agent"
        );
        let mut reused = hierarchy;
        reused.agents[1].tab_id = "different-tab".into();
        state.hierarchy_received(true);
        state.sync_native(Some(&project), &reused, &[]);
        key(&mut state, KeyCode::Delete, &managed, &work);
        assert!(requests.try_recv().is_err(), "a reused ID in another tab is a different owner");
    }
}
