mod completion;
mod composer;
mod connection;
mod form;
mod graphics;
mod graph_lanes;
mod input;
mod inspector;
mod interventions;
mod keycaps;
mod menu;
mod menu_layout;
mod models;
mod network;
mod project_files;
mod project_goals;
mod resize;
#[cfg(feature = "private-review")]
#[allow(dead_code, reason = "Used by the separate trace-helper executable")]
pub mod review;
mod focus;
mod roster;
mod scrollbar;
mod todos;
mod usage_display;
mod view;

use std::{
    collections::{HashMap, HashSet},
    cell::OnceCell,
    io::{self, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{Receiver, Sender},
    time::{Duration, Instant},
};

use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use herdr_trackr::types::{
    AgenticLoopPattern, CreateProject, ExecutionState, HerdrHierarchy, Project, ProjectChanges,
    ProjectEditorCapability, ProjectList, ProjectNativeSource, ProjectSourceKind,
    QueueState, ReorderTasks, Status, Task, TaskKind, TaskTypePreferences,
    UsagePolicy, UserMode,
};
use ratatui::{Terminal, backend::CrosstermBackend};

use self::{
    form::{Field, Form, GoalsBase},
    models::Model,
    network::{Update, Work},
    view::{Geometry, Target},
};

const MENU_REPAINT_MS: u64 = 70;
const TAB_MOTION_DURATION: Duration = Duration::from_millis(140);
const TAB_FRAME_INTERVAL: Duration = Duration::from_millis(16);
const DAG_ZOOM_GESTURE_TIMEOUT_MS: u64 = 250;
const DAG_ZOOM_WHEEL_UNITS: u16 = 50;
const DAG_ZOOM_WHEEL_THRESHOLD: u16 = 100;
const DAG_ZOOM_WHEEL_INITIAL_CREDIT: u16 = DAG_ZOOM_WHEEL_THRESHOLD - DAG_ZOOM_WHEEL_UNITS;
const INPUT_BATCH_LIMIT: usize = 64;

const NATIVE_READ_ONLY: &str = "Trackr observes this Herdr task but cannot run it. Edits, status changes and reordering do not control the native agent. Duplicate creates a managed task in To do from the saved prompt. Connect creates copies for replay. Delete removes only the Trackr observation.";

fn failed_terminal_task(task: &Task) -> bool {
    task.status == Status::Done && task.execution_state == ExecutionState::Failed
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum KanbanAgent {
    Managed(uuid::Uuid),
    Native(String),
    Unassigned,
}

enum CurrentOwner<'a> {
    Managed(&'a herdr_trackr::types::ManagedAgent),
    Native(&'a str),
}

impl CurrentOwner<'_> {
    fn selection(self) -> KanbanAgent {
        match self {
            Self::Managed(agent) => KanbanAgent::Managed(agent.id),
            Self::Native(id) => KanbanAgent::Native(id.to_owned()),
        }
    }
}

/// Display-only ordinals in canonical task-list order, never task identities.
fn owner_task_numbers<'a>(tasks: &[Task], owner: impl Fn(&Task) -> Option<CurrentOwner<'a>>) -> Vec<usize> {
    let mut counts = HashMap::new();
    tasks.iter().map(|task| {
        let key = match owner(task) {
            Some(CurrentOwner::Managed(agent)) => (Some(agent.id), ""),
            Some(CurrentOwner::Native(pane)) => (None, pane),
            None => (None, ""),
        };
        let count = counts.entry(key).or_insert(0);
        *count += 1;
        *count
    }).collect()
}

struct TaskOwners<'a> {
    project: Option<&'a Project>,
    managed_agents: &'a [herdr_trackr::types::ManagedAgent],
    hierarchy: &'a HerdrHierarchy,
    hierarchy_available: bool,
}

impl<'a> TaskOwners<'a> {
    fn current_owner(&self, task: &Task) -> Option<CurrentOwner<'a>> {
        let project = self.project.filter(|project| project.id == task.project_id)?;
        if task.agent_id.is_some() || task.assigned_agent.is_some() {
            let id = task.agent_id.or_else(|| task.assigned_agent.as_ref().map(|agent| agent.id))?;
            if task.native_source.is_some() || task.assigned_agent.as_ref()
                .is_some_and(|agent| agent.id != id || agent.project_id != task.project_id)
            {
                return None;
            }
            return self.managed_agents.iter()
                .find(|agent| agent.id == id && agent.project_id == task.project_id)
                .map(CurrentOwner::Managed);
        }
        let source = task.native_source.as_ref();
        let (pane, tab) = if let Some(source) = source {
            (source.agent_id.as_str(), source.tab_id.as_str())
        } else {
            let runtime = task.agent_binding.as_ref()?;
            (runtime.agent_id.as_str(), runtime.tab_id.as_str())
        };
        if !self.hierarchy_available {
            return None;
        }
        let binding = &project.workspace_binding;
        if source.is_some_and(|s| s.agent_deleted
            || binding.endpoint.as_deref() != Some(s.endpoint.as_str())
            || binding.durable_id != Some(s.workspace_durable_id)) {
            return None;
        }
        let workspace = focus::workspace(project, self.hierarchy)?;
        let live = self.hierarchy.agents.iter().find(|agent| {
            workspace == agent.workspace_id
                && agent.id == pane && agent.pane_id == pane && agent.tab_id == tab
                && !source.is_some_and(|s| s.occupancy_id.is_some() && s.occupancy_id != agent.occupancy_id)
        })?;
        match roster::live_display_agent(project, self.hierarchy, self.managed_agents, live) {
            Some(agent) => Some(CurrentOwner::Managed(agent)),
            None if live.managed_agent_id.is_none() => Some(CurrentOwner::Native(&live.id)),
            None => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum DashboardView {
    #[default]
    Kanban,
    Dag,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProjectActivity {
    Running,
    Paused,
    UsageHeld,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProjectAction {
    Menu { id: uuid::Uuid, selected: usize },
    Rename { id: uuid::Uuid },
    Delete { id: uuid::Uuid },
    Goals { id: uuid::Uuid, session: uuid::Uuid },
}

struct ProjectDraft {
    project_id: Option<uuid::Uuid>,
    name: input::Input,
    operation_id: uuid::Uuid,
    submitted: Option<serde_json::Value>,
    uncertain: bool,
}

impl Default for ProjectDraft {
    fn default() -> Self {
        Self {
            project_id: None,
            name: input::Input::default(),
            operation_id: uuid::Uuid::new_v4(),
            submitted: None,
            uncertain: false,
        }
    }
}

struct ProjectCreation {
    request: CreateProject,
    previous_project: Option<uuid::Uuid>,
    pending: bool,
    uncertain: bool,
}

#[derive(Clone)]
struct ProjectNavigation {
    dashboard_view: DashboardView,
    kanban_agent: Option<KanbanAgent>,
    selected_task_id: Option<uuid::Uuid>,
    dag_selected: usize,
    dag_zoom: u8,
    dag_horizontal: bool,
    dag_pan_x: i32,
    dag_pan_y: i32,
    selected: [usize; 3],
    offsets: [usize; 3],
    column: usize,
    detail_scroll: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum DagCameraRequest {
    #[default]
    None,
    RevealSelected,
    CenterSelected,
    CenterLane,
    PreserveViewport {
        offset_x: f64,
        offset_y: f64,
    },
    ZoomAt {
        screen_x: u16,
        screen_y: u16,
        old_zoom: u8,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DagDrag {
    start_x: i32,
    start_y: i32,
    start_pan_x: i32,
    start_pan_y: i32,
    panning: bool,
}

#[derive(Clone, Debug)]
struct TaskDrag {
    source: uuid::Uuid,
    target: Option<uuid::Uuid>,
    before_target: bool,
    source_status: Status,
    source_lane: Option<KanbanAgent>,
    expected_agent_id: Option<uuid::Uuid>,
    clicked_todo: Option<(usize, Option<usize>)>,
    layout_stamp: Option<std::sync::Arc<()>>,
    destination_status: Option<Status>,
    task_ids: Vec<uuid::Uuid>,
    expected_version: u64,
    project_id: Option<uuid::Uuid>,
    start: (u16, u16),
    pointer: (u16, u16),
    grab: (f64, f64),
    moved: bool,
}

fn insertion_order(
    tasks: &[Task],
    source: uuid::Uuid,
    target: uuid::Uuid,
    before_target: bool,
) -> Option<Vec<uuid::Uuid>> {
    let mut managed: Vec<_> = tasks
        .iter()
        .filter(|task| task.native_source.is_none())
        .map(|task| task.id)
        .collect();
    let from = managed.iter().position(|id| *id == source)?;
    let to = managed.iter().position(|id| *id == target)?;
    let to = to - usize::from(before_target && from < to);
    if from == to {
        return None;
    }
    let source = managed.remove(from);
    managed.insert(to, source);
    let mut managed = managed.into_iter();
    Some(
        tasks
            .iter()
            .map(|task| {
                if task.native_source.is_some() {
                    task.id
                } else {
                    managed.next().unwrap()
                }
            })
            .collect(),
    )
}

/// Move only ordinary IDs past the pointer-selected neighbor. Observation
/// slots stay fixed, including when a native row interleaves the two lanes.
fn place_in_lane(ids: &mut [uuid::Uuid], tasks: &[Task], from: usize, slot: Option<(usize, bool)>) {
    let Some((to, before)) = slot else { return }; // Empty lane: keep global position.
    let mut current = from;
    let shift = |index: usize| {
        if tasks[index].native_source.is_none() {
            ids.swap(current, index);
            current = index;
        }
    };
    if from < to {
        (from + 1..to + usize::from(!before)).for_each(shift);
    } else if from > to {
        (to + usize::from(!before)..from).rev().for_each(shift);
    }
}

#[derive(Clone, Copy, Debug)]
struct DagZoomWheel {
    direction: i8,
    progress: u16,
    updated_at: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputBatch {
    DagWheel(MouseEvent),
    TabWheel(MouseEvent),
    DagPan(KeyModifiers),
    LaneDrag,
    Motion,
}

impl InputBatch {
    fn for_event(app: &App, event: &Event) -> Option<Self> {
        if app.todos.active {
            return None;
        }
        if matches!(event, Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved)
            && app.dag_drag.is_none()
            && app.task_drag.is_none()
            && app.dragging_input.is_none()
            && !app.inspector.resizing()
        {
            return Some(Self::Motion);
        }
        if let Event::Mouse(mouse) = event
            && mouse.kind == MouseEventKind::Drag(MouseButton::Left)
            && app.dag_drag.is_some()
            && app.task_drag.is_none()
            && app.dragging_input.is_none()
            && app.dashboard_view == DashboardView::Dag
            && app.form.is_none()
            && app.deleting.is_none()
            && app.project_action.is_none()
            && app.project_files.dialog.is_none()
            && !app.connections.modal()
            && !app.interventions.modal()
        {
            // Process every point to preserve threshold history, but draw only
            // the final camera in a contiguous blank-board drag batch.
            return Some(Self::DagPan(mouse.modifiers));
        }
        if app.form.is_some()
            || app.roster.active
            || app.deleting.is_some()
            || app.project_action.is_some()
            || app.project_files.dialog.is_some()
            || app.connections.modal()
            || app.dag_drag.is_some()
            || app.task_drag.is_some()
            || app.dragging_input.is_some()
            || app.inspector.resizing()
        {
            return None;
        }
        // A captured lane follows absolute coordinates: intermediate positions
        // have no effect on selection, the destination, or the drop transaction.
        if app.graph_lanes.captured() && !app.interventions.modal()
            && matches!(event, Event::Mouse(mouse) if mouse.kind == MouseEventKind::Drag(MouseButton::Left) && mouse.modifiers.is_empty())
        {
            return Some(Self::LaneDrag);
        }
        match event {
            Event::Mouse(mouse)
                if view::contains(app.geometry.project_tabs, mouse.column, mouse.row)
                    && matches!(
                        mouse.kind,
                        MouseEventKind::ScrollUp
                            | MouseEventKind::ScrollDown
                            | MouseEventKind::ScrollLeft
                            | MouseEventKind::ScrollRight
                    )
                    && !app.interventions.modal() =>
            {
                Some(Self::TabWheel(*mouse))
            }
            Event::Mouse(mouse)
                if app.dashboard_view == DashboardView::Dag
                    && app.connections.scene.enabled
                    && matches!(
                        mouse.kind,
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    )
                    && !mouse.modifiers.contains(KeyModifiers::SHIFT)
                    && view::contains(app.geometry.dag, mouse.column, mouse.row)
                    && !view::contains(app.geometry.details, mouse.column, mouse.row)
                    && !app.interventions.modal() =>
            {
                Some(Self::DagWheel(*mouse))
            }
            _ => None,
        }
    }
}

// Keep only the latest contiguous hover or captured lane position before drawing.
// Other event kinds remain ordering barriers. Wheel pointer changes and reversals
// still resolve the preceding camera before using fresh hit geometry.
fn process_event_batch(
    app: &mut App,
    first: Event,
    limit: usize,
    mut next_queued: impl FnMut() -> io::Result<Option<Event>>,
) -> io::Result<(bool, Option<Event>)> {
    let batch = InputBatch::for_event(app, &first);
    if matches!(batch, Some(InputBatch::Motion | InputBatch::LaneDrag)) {
        let mut latest = first;
        let mut pending = None;
        for _ in 1..limit.max(1) {
            let Some(next) = next_queued()? else {
                break;
            };
            if InputBatch::for_event(app, &next) != batch {
                pending = Some(next);
                break;
            }
            latest = next;
        }
        if let Event::Mouse(mouse) = latest {
            app.mouse(mouse);
        }
        return Ok((false, pending));
    }
    let mut event = first;
    for processed in 0..limit.max(1) {
        match event {
            Event::Key(key) if app.key(key) => return Ok((true, None)),
            Event::Mouse(mouse) => app.mouse(mouse),
            Event::Paste(text) => app.paste(&text),
            Event::Resize(_, _) => app.resize(),
            Event::FocusLost => {
                app.graph_lanes.release_pointer();
                app.cancel_board_capture();
                app.clear_button_press();
                app.cancel_inspector_resize();
                app.cancel_input_resizes();
            }
            _ => {}
        }
        if batch.is_none() || processed + 1 >= limit {
            break;
        }
        let Some(next) = next_queued()? else {
            break;
        };
        if InputBatch::for_event(app, &next) != batch {
            return Ok((false, Some(next)));
        }
        event = next;
    }
    Ok((false, None))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HeaderControl {
    Save,
    Load,
    Presence(UserMode),
    View(DashboardView),
    Project(uuid::Uuid),
    CreateProject,
    Window(herdr_trackr::window_control::WindowAction),
}

impl HeaderControl {
    fn for_target(target: &Target) -> Option<Self> {
        Some(match target {
            Target::ProjectSave => Self::Save,
            Target::ProjectLoad => Self::Load,
            Target::UserPresence(mode) => Self::Presence(*mode),
            Target::KanbanTab => Self::View(DashboardView::Kanban),
            Target::DagTab => Self::View(DashboardView::Dag),
            _ => return None,
        })
    }

}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ToolbarHover {
    New,
    Connect,
    Edit,
    Duplicate,
    Delete,
    Agents,
    ListMaker,
    Decisions,
    Refresh,
    Play,
    Owner(i8),
    Header(HeaderControl),
    Rotate,
    Cleanup,
    Checklist(uuid::Uuid),
    Condition(uuid::Uuid),
    Todo(uuid::Uuid, usize, Option<usize>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DashboardStop {
    Toolbar(ToolbarHover),
    Card(usize, usize),
    GraphCard(usize),
    Dock(usize),
    Lane(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MenuHover {
    Dashboard(DashboardView),
    DagDirection,
    CleanCompleted,
    UserPresence(UserMode),
    Project(usize),
    ProjectCreate,
    ProjectRename,
    ProjectDelete,
    ProjectGoals,
    ProjectConfirmDelete,
    ProjectCancel,
    ProjectSave,
    ProjectLoad,
    Window(herdr_trackr::window_control::WindowAction),
    Checklist(usize),
    Toolbar(ToolbarHover),
    TaskKind(TaskKind),
    Selector(Field),
    Arrow(Field, bool),
    Save,
    Cancel,
    ConfirmDelete,
    CancelDelete,
}

struct SystemClipboard {
    owner: Option<Child>,
}

impl Drop for SystemClipboard {
    fn drop(&mut self) {
        if let Some(mut owner) = self.owner.take() {
            let _ = owner.kill();
            let _ = owner.wait();
        }
    }
}

enum Clipboard {
    System(SystemClipboard),
    #[cfg(test)]
    Memory(String),
}

impl Clipboard {
    fn copy(&mut self, text: &str) -> Result<(), String> {
        let system = match self {
            Self::System(system) => system,
            #[cfg(test)]
            Self::Memory(value) => {
                *value = text.to_owned();
                return Ok(());
            }
        };
        if let Some(mut owner) = system.owner.take() {
            let _ = owner.kill();
            let _ = owner.wait();
        }
        let mut child = Command::new("wl-copy")
            .args(["--foreground", "--type", "text/plain;charset=utf-8"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "Could not access the system clipboard.".to_owned())?;
        child
            .stdin
            .take()
            .ok_or_else(|| "Could not access the system clipboard.".to_owned())?
            .write_all(text.as_bytes())
            .map_err(|_| "Could not copy to the system clipboard.".to_owned())?;
        match child
            .try_wait()
            .map_err(|_| "Could not copy to the system clipboard.".to_owned())?
        {
            Some(status) if !status.success() => {
                Err("Could not copy to the system clipboard.".into())
            }
            _ => {
                system.owner = Some(child);
                Ok(())
            }
        }
    }

    fn paste(&mut self) -> Result<String, String> {
        #[cfg(test)]
        if let Self::Memory(value) = self {
            return Ok(value.clone());
        }
        let output = Command::new("wl-paste")
            .arg("--no-newline")
            .output()
            .map_err(|_| "Could not access the system clipboard.".to_owned())?;
        if !output.status.success() {
            return Err("Could not paste from the system clipboard.".into());
        }
        String::from_utf8(output.stdout)
            .map_err(|_| "The clipboard does not contain UTF-8 text.".to_owned())
    }
}

#[derive(Default)]
struct ProjectTabScroll {
    offset: usize,
    half_cell: bool,
    maximum: usize,
    selected: Option<uuid::Uuid>,
    capacity: u16,
    motion: Option<ProjectTabMotion>,
    last_paint: Option<Instant>,
    reduced_motion: bool,
}

struct ProjectTabMotion {
    from: f64,
    started: Instant,
    duration: Duration,
}

impl ProjectTabScroll {
    fn position_at(&self, now: Instant) -> f64 {
        let Some(motion) = &self.motion else {
            return self.offset as f64;
        };
        let progress = (now.saturating_duration_since(motion.started).as_secs_f64()
            / motion.duration.as_secs_f64())
        .min(1.0);
        let remaining = 1.0 - progress;
        motion.from + (self.offset as f64 - motion.from) * (1.0 - remaining.powi(3))
    }

    fn animate_from(&mut self, from: f64, now: Instant, enabled: bool) {
        let distance = (self.offset as f64 - from).abs();
        self.motion =
            (enabled && !self.reduced_motion && distance > 0.000_001).then(|| ProjectTabMotion {
                from,
                started: now,
                duration: TAB_MOTION_DURATION.mul_f64(distance.min(1.0)),
            });
    }

    fn wheel(&mut self, forward: bool, now: Instant, enabled: bool) {
        let from = self.position_at(now);
        let old_target = self.offset;
        let credit = self.offset.saturating_mul(2) + usize::from(self.half_cell);
        let credit = if forward {
            credit.saturating_add(3).min(self.maximum.saturating_mul(2))
        } else {
            credit.saturating_sub(3)
        };
        self.offset = credit / 2;
        self.half_cell = credit % 2 != 0;
        if self.offset != old_target {
            self.animate_from(from, now, enabled);
        }
    }

    fn paint_position(&mut self, now: Instant) -> f64 {
        if self
            .motion
            .as_ref()
            .is_some_and(|motion| now.saturating_duration_since(motion.started) >= motion.duration)
        {
            self.motion = None;
        }
        self.last_paint = Some(now);
        self.position_at(now)
    }

    fn frame_wait(&self, now: Instant) -> Option<Duration> {
        self.motion.as_ref().map(|_| {
            self.last_paint.map_or(Duration::ZERO, |painted| {
                TAB_FRAME_INTERVAL.saturating_sub(now.saturating_duration_since(painted))
            })
        })
    }
}

struct AfkDeletionGhost {
    event: herdr_trackr::types::AfkTaskDeletion,
    started: Instant,
}

pub struct App {
    tasks: Vec<Task>,
    task_numbers: OnceCell<Vec<usize>>,
    managed_agents: Vec<herdr_trackr::types::ManagedAgent>,
    roster: roster::State,
    afk_deletions: Vec<AfkDeletionGhost>,
    seen_afk_deletions: HashMap<uuid::Uuid, Instant>,
    ordering_version: u64,
    duplicate_selection: Option<uuid::Uuid>,
    drop_selection: Option<uuid::Uuid>,
    drag_snapshot_stale: bool,
    task_drag: Option<TaskDrag>,
    task_drag_scene: graphics::Scene,
    dag_labels_scene: graphics::Scene,
    project_tabs_scene: graphics::Scene,
    project_tab_scroll: ProjectTabScroll,
    header_scene: graphics::Scene,
    kanban_control_scene: graphics::Scene,
    cell_metrics: Option<graphics::Metrics>,
    form_scene: graphics::Scene,
    popup_scene: graphics::Scene,
    suppress_task_release: bool,
    default_model: Option<String>,
    hierarchy: HerdrHierarchy,
    focus_sync: focus::Sync,
    orchestrate_usage_policy: UsagePolicy,
    orchestrate_preferences: TaskTypePreferences,
    models: Vec<Model>,
    models_loading: bool,
    model_error: String,
    dashboard_view: DashboardView,
    kanban_agent: Option<KanbanAgent>,
    todos: todos::State,
    native_todos: todos::Projection,
    task_graph: view::TaskGraphCache,
    connections: connection::State,
    dag_selected: usize,
    selection_hidden: bool,
    hovered_task_id: Option<uuid::Uuid>,
    dag_zoom: u8,
    dag_horizontal: bool,
    dag_pan_x: i32,
    dag_pan_y: i32,
    dag_camera_request: DagCameraRequest,
    dag_zoom_wheel: Option<DagZoomWheel>,
    dag_drag: Option<DagDrag>,
    graph_lanes: graph_lanes::State,
    selected: [usize; 3],
    offsets: [usize; 3],
    column: usize,
    detail_scroll: u16,
    inspector: inspector::State,
    interventions: interventions::State,
    usage_display: usage_display::State,
    form: Option<Form>,
    deleting: Option<String>,
    menu_focus: usize,
    dragging_input: Option<Field>,
    queue: QueueState,
    projects: Vec<Project>,
    project_id: Option<uuid::Uuid>,
    project_request: u64,
    project_loading: bool,
    project_activity: HashMap<uuid::Uuid, ProjectActivity>,
    project_navigation: HashMap<uuid::Uuid, ProjectNavigation>,
    project_connections: HashMap<uuid::Uuid, connection::State>,
    project_action: Option<ProjectAction>,
    project_context_origin: Option<(u16, u16)>,
    project_files: project_files::State,
    project_goals: project_goals::Editor,
    project_draft: ProjectDraft,
    project_drafts: HashMap<uuid::Uuid, ProjectDraft>,
    project_creation: Option<ProjectCreation>,
    project_source: Option<Result<ProjectNativeSource, String>>,
    catalog_request: u64,
    project_forms: HashMap<uuid::Uuid, Form>,
    project_activity_pending: bool,
    project_membership_pending: bool,
    project_watch_revision: Option<uuid::Uuid>,
    project_watch_selection: Option<uuid::Uuid>,
    project_watch_error: Option<String>,
    busy: bool,
    cleanup_pending: Option<(uuid::Uuid, u64)>,
    screenshot_busy: bool,
    forward_screenshot: network::ScreenshotForwarder,
    playback_ready: bool,
    refresh_pending: bool,
    hierarchy_pending: bool,
    message: String,
    geometry: Geometry,
    started: Instant,
    menu_hovered: Option<MenuHover>,
    hover_pointer: Option<ratatui::layout::Position>,
    pressed_button: Option<MenuHover>,
    toolbar_selected: Option<ToolbarHover>,
    menu_repaint: Instant,
    transition_started: [Option<Instant>; 3],
    last_poll: Instant,
    work: Sender<Work>,
    updates: Receiver<Update>,
    update_sender: Sender<Update>,
    clipboard: Clipboard,
}

impl App {
    fn screenshot_action(&mut self, action: u8) {
        use herdr_trackr::window_control::ScreenshotHotkeyAction::{Clear, Prompt, Take};
        let action = match action {
            0 => Take,
            1 => Prompt,
            2 => Clear,
            _ => return,
        };
        let local = self.screenshot_fallback(action);
        let reserve = matches!(local, network::LocalScreenshot::Ready(_));
        if self.work.send(Work::Screenshot(action, local, self.forward_screenshot)).is_err() {
            self.message = "Could not send the screenshot action. The API worker stopped. Restart the dashboard.".into();
        } else if reserve {
            self.screenshot_busy = true;
            self.message = "Sending screenshot action…".into();
        }
    }

    fn screenshot_fallback(
        &self,
        action: herdr_trackr::window_control::ScreenshotHotkeyAction,
    ) -> network::LocalScreenshot {
        use herdr_trackr::screenshots::{ScreenshotOwner, ScreenshotPrompt};
        use herdr_trackr::window_control::ScreenshotHotkeyAction;
        use network::LocalScreenshot::{Ready, Suppressed, Unavailable};
        // Freeze local eligibility and identity at the input event. The ordered
        // worker still tries the helper first, even when local is busy.
        if self.busy || self.screenshot_busy {
            return Suppressed;
        }
        if action != ScreenshotHotkeyAction::Prompt {
            return Ready(None);
        }
        let Some(project_id) = self.project_id.filter(|_| self.confirmed_project_selected()) else {
            return Unavailable("Select a ready project and choose an agent in the header before sending screenshots.");
        };
        let owner = match self.kanban_agent.as_ref() {
            Some(KanbanAgent::Managed(id)) => ScreenshotOwner::Managed { id: *id },
            Some(KanbanAgent::Native(pane_id)) => {
                let Some(agent) = self.hierarchy.agents.iter().find(|agent| {
                    agent.pane_id == *pane_id
                        && Some(agent.workspace_id.as_str()) == self.live_workspace_id()
                }) else {
                    return Unavailable("The agent selected in the header is unavailable. Screenshots remain Armed.");
                };
                ScreenshotOwner::Native {
                    pane_id: agent.pane_id.clone(),
                    workspace_id: agent.workspace_id.clone(),
                    tab_id: agent.tab_id.clone(),
                    expected_name: agent.name.clone(),
                }
            }
            _ => return Unavailable("Choose an agent in the main header before sending screenshots."),
        };
        Ready(Some(ScreenshotPrompt { project_id, owner }))
    }

    fn accept_afk_deletions(&mut self, events: Vec<herdr_trackr::types::AfkTaskDeletion>) {
        self.seen_afk_deletions
            .retain(|_, seen| seen.elapsed() < Duration::from_secs(31));
        for event in events {
            if self.seen_afk_deletions.contains_key(&event.task.id) {
                continue;
            }
            let started = Instant::now();
            self.seen_afk_deletions.insert(event.task.id, started);
            self.afk_deletions.push(AfkDeletionGhost { event, started });
        }
    }

    fn new(api: String) -> anyhow::Result<Self> {
        let roster = roster::State::for_context_reader(&api);
        let (work, update_sender, updates) = network::worker(api)?;
        work.send(Work::WindowCapability)?;
        Ok(Self {
            tasks: vec![],
            task_numbers: OnceCell::new(),
            managed_agents: Vec::new(),
            roster,
            afk_deletions: Vec::new(),
            seen_afk_deletions: HashMap::new(),
            ordering_version: 0,
            duplicate_selection: None,
            drop_selection: None,
            drag_snapshot_stale: false,
            task_drag: None,
            task_drag_scene: graphics::Scene::default(),
            dag_labels_scene: graphics::Scene::default(),
            project_tabs_scene: graphics::Scene::default(),
            project_tab_scroll: ProjectTabScroll::default(),
            header_scene: graphics::Scene::default(),
            kanban_control_scene: graphics::Scene::default(),
            cell_metrics: None,
            form_scene: graphics::Scene::default(),
            popup_scene: graphics::Scene::default(),
            suppress_task_release: false,
            default_model: None,
            hierarchy: HerdrHierarchy::default(),
            focus_sync: focus::Sync::default(),
            orchestrate_usage_policy: UsagePolicy::default(),
            orchestrate_preferences: TaskTypePreferences::default(),
            models: vec![],
            models_loading: false,
            model_error: String::new(),
            dashboard_view: DashboardView::default(),
            kanban_agent: None,
            todos: todos::State::default(),
            native_todos: todos::Projection::default(),
            task_graph: view::TaskGraphCache::default(),
            connections: connection::State::default(),
            dag_selected: 0,
            selection_hidden: false,
            hovered_task_id: None,
            dag_zoom: view::DAG_DEFAULT_ZOOM,
            dag_horizontal: false,
            dag_pan_x: 0,
            dag_pan_y: 0,
            dag_camera_request: DagCameraRequest::None,
            dag_zoom_wheel: None,
            dag_drag: None,
            graph_lanes: Default::default(),
            selected: [0; 3],
            offsets: [0; 3],
            column: 0,
            detail_scroll: 0,
            inspector: inspector::State::default(),
            interventions: interventions::State::default(),
            usage_display: usage_display::State::default(),
            form: None,
            deleting: None,
            menu_focus: 0,
            dragging_input: None,
            queue: QueueState::default(),
            projects: Vec::new(),
            project_id: None,
            project_request: 0,
            project_loading: false,
            project_activity: HashMap::new(),
            project_navigation: HashMap::new(),
            project_connections: HashMap::new(),
            project_action: None,
            project_context_origin: None,
            project_files: project_files::State::default(),
            project_goals: Default::default(),
            project_draft: ProjectDraft::default(),
            project_drafts: HashMap::new(),
            project_creation: None,
            project_source: None,
            catalog_request: 0,
            project_forms: HashMap::new(),
            project_activity_pending: false,
            project_membership_pending: false,
            project_watch_revision: None,
            project_watch_selection: None,
            project_watch_error: None,
            busy: true,
            cleanup_pending: None,
            screenshot_busy: false,
            forward_screenshot: herdr_trackr::window_control::forward_trace_helper_screenshot_hotkey,
            playback_ready: false,
            refresh_pending: false,
            hierarchy_pending: false,
            message: "Loading projects…".into(),
            geometry: Geometry::default(),
            started: Instant::now(),
            menu_hovered: None,
            hover_pointer: None,
            pressed_button: None,
            toolbar_selected: None,
            menu_repaint: Instant::now(),
            transition_started: [None; 3],
            last_poll: Instant::now(),
            work,
            updates,
            update_sender,
            clipboard: Clipboard::System(SystemClipboard { owner: None }),
        })
    }

    fn live_workspace_id(&self) -> Option<&str> {
        let project = self.projects.iter().find(|project| {
            Some(project.id) == self.project_id && !self.provisional_project(project.id)
        })?;
        focus::workspace(project, &self.hierarchy)
    }

    fn live_agent_managed_agent(
        &self,
        live: &herdr_trackr::types::AvailableAgent,
    ) -> Option<&herdr_trackr::types::ManagedAgent> {
        let project = self.projects.iter().find(|project| {
            Some(project.id) == self.project_id && !self.provisional_project(project.id)
        })?;
        roster::live_display_agent(
            project,
            &self.hierarchy,
            &self.managed_agents,
            live,
        )
    }

    fn task_owners(&self) -> TaskOwners<'_> {
        TaskOwners {
            project: self.projects.iter().find(|project| {
                Some(project.id) == self.project_id && !self.provisional_project(project.id)
            }),
            managed_agents: &self.managed_agents,
            hierarchy: &self.hierarchy,
            hierarchy_available: self.roster.hierarchy_available(),
        }
    }

    fn current_owner(&self, task: &Task) -> Option<CurrentOwner<'_>> {
        self.task_owners().current_owner(task)
    }

    fn task_numbers(&self) -> &[usize] {
        self.task_numbers.get_or_init(|| {
            let owners = self.task_owners();
            owner_task_numbers(&self.tasks, |task| owners.current_owner(task))
        })
    }

    fn task_number(&self, index: usize) -> usize {
        self.task_numbers()[index]
    }

    fn task_display_agent(&self, task: &Task) -> Option<&herdr_trackr::types::ManagedAgent> {
        match self.current_owner(task) {
            Some(CurrentOwner::Managed(agent)) => Some(agent),
            _ => None,
        }
    }

    fn kanban_matches(&self, task: &Task) -> bool {
        match (self.kanban_agent.as_ref(), self.current_owner(task)) {
            (Some(KanbanAgent::Managed(id)), Some(CurrentOwner::Managed(agent))) => *id == agent.id,
            (Some(KanbanAgent::Native(id)), Some(CurrentOwner::Native(pane))) => id == pane,
            (None | Some(KanbanAgent::Unassigned), None) => true,
            _ => false,
        }
    }

    fn reconcile_kanban_agent(&mut self) {
        if self.kanban_agent.is_none() && self.tasks.iter().any(|task| self.kanban_matches(task)) {
            return;
        }
        let choices = view::kanban_agent_choices(self);
        if choices.iter().any(|choice| choice.agent == self.kanban_agent) {
            return;
        }
        let agent = choices.into_iter().find_map(|choice| choice.agent);
        if self.kanban_agent != agent {
            self.kanban_agent = agent;
            self.selected = [0; 3];
            self.offsets = [0; 3];
            self.geometry = Geometry::default();
            self.connections.arrow_hits.clear();
            if self.dashboard_view == DashboardView::Dag {
                self.queue_dag_camera(DagCameraRequest::CenterLane);
            }
        }
    }

    fn sync_task_owner(&mut self, id: uuid::Uuid) {
        let Some(task) = self.tasks.iter().find(|task| task.id == id) else {
            return;
        };
        if self.kanban_matches(task) {
            return;
        }
        let agent = self.current_owner(task).map(CurrentOwner::selection);
        if self.kanban_agent != agent {
            self.kanban_agent = agent;
            self.selected = [0; 3];
            self.offsets = [0; 3];
            if self.dashboard_view == DashboardView::Kanban {
                self.geometry = Geometry::default();
                self.connections.arrow_hits.clear();
            }
        }
    }

    fn sync_selected_owner(&mut self) {
        if let Some(id) = self.selected_task().map(|task| task.id) {
            self.sync_task_owner(id);
        }
    }

    fn set_kanban_agent(&mut self, agent: Option<KanbanAgent>) {
        let selected = self.selected_task().map(|task| task.id);
        self.cancel_task_drag();
        self.connections.clear_selection();
        if self.kanban_agent != agent {
            self.selected = [0; 3];
            self.offsets = [0; 3];
        }
        self.kanban_agent = agent;
        let matching = |task: &&Task| self.kanban_matches(task);
        let target = selected
            .filter(|id| {
                self.tasks
                    .iter()
                    .filter(matching)
                    .any(|task| task.id == *id)
            })
            .or_else(|| self.tasks.iter().find(matching).map(|task| task.id));
        if let Some(id) = target {
            self.select_task_in_view(id, self.dashboard_view);
        } else {
            self.hide_board_selection();
        }
        self.queue_dag_camera(DagCameraRequest::CenterLane);
        self.detail_scroll = 0;
        self.inspector.reset_content();
        self.hovered_task_id = None;
        self.toolbar_selected = None;
        self.set_menu_hover(None);
        // Discard pre-navigation hit targets before accepting another pointer action.
        self.geometry = Geometry::default();
        self.connections.arrow_hits.clear();
        self.connections.clear_pointer_hover();
    }

    fn cycle_agent(&mut self, backward: bool) {
        if !self.confirmed_project_selected() {
            return;
        }
        let choices = view::kanban_agent_choices(self);
        if choices.is_empty() {
            self.message = "Open Agents to add an agent.".into();
            return;
        }
        let current = choices
            .iter()
            .position(|choice| choice.agent == self.kanban_agent);
        let index = match (current, backward) {
            (Some(index), true) => (index + choices.len() - 1) % choices.len(),
            (Some(index), false) => (index + 1) % choices.len(),
            (None, true) => choices.len() - 1,
            (None, false) => 0,
        };
        let next = choices.into_iter().nth(index).expect("agent choice");
        let focus = self
            .toolbar_selected
            .filter(|control| matches!(control, ToolbarHover::Owner(_)));
        self.message = next.label;
        if let Some(owner) = next.agent {
            self.pick_owner(owner);
        }
        self.toolbar_selected = focus;
    }

    fn reveal_task(&mut self, id: uuid::Uuid) {
        self.select_task_in_view(id, self.dashboard_view);
    }

    fn selected_task(&self) -> Option<&Task> {
        if self.selection_hidden || self.connections.selected.is_some() {
            return None;
        }
        if self.dashboard_view == DashboardView::Dag {
            return self.tasks.get(self.dag_selected);
        }
        let status = [Status::Todo, Status::Doing, Status::Done][self.column];
        self.tasks
            .iter()
            .filter(|task| task.status == status && self.kanban_matches(task))
            .nth(self.selected[self.column])
    }

    fn activate_board_selection(&mut self) {
        self.graph_lanes.clear();
        self.connections.clear_selection();
        self.selection_hidden = false;
        self.sync_selected_owner();
    }

    fn hide_board_selection(&mut self) {
        self.graph_lanes.clear();
        self.selection_hidden = true;
        self.hovered_task_id = None;
        self.toolbar_selected = None;
    }

    fn native_task(&self, id: uuid::Uuid) -> bool {
        self.tasks
            .iter()
            .any(|task| task.id == id && task.native_source.is_some())
    }

    fn explain_native_read_only(&mut self) {
        self.message = NATIVE_READ_ONLY.into();
    }

    fn reject_native_selection(&mut self) -> bool {
        if self.connections.selected.is_none()
            && self
                .selected_task()
                .is_some_and(|task| task.native_source.is_some())
        {
            self.explain_native_read_only();
            true
        } else {
            false
        }
    }

    fn playback_blocked_reason(&self, playing: bool) -> Option<&'static str> {
        if playing {
            return None;
        }
        let task = self.tasks.iter().find(|task| {
            self.queue.active_task_ids.contains(&task.id)
                && task.native_source.is_none()
                && task.status != Status::Done
                && matches!(
                    task.task_kind,
                    TaskKind::AskUser | TaskKind::PromptUserToCompleteTask
                )
        })?;
        match task.task_kind {
            TaskKind::PromptUserToCompleteTask => {
                Some("Complete the pending Prompt User to Complete Task before pressing Play.")
            }
            TaskKind::AskUser
                if self
                    .queue
                    .ask_user_prompt
                    .as_ref()
                    .is_some_and(|prompt| !prompt.questions.is_empty()) =>
            {
                Some("Answer the pending Ask User questions before pressing Play.")
            }
            _ => None,
        }
    }

    fn toolbar_available(&self, control: ToolbarHover) -> bool {
        if control == ToolbarHover::Cleanup {
            return self.cleanup_available();
        }
        if control == ToolbarHover::Rotate {
            return self.dashboard_view == DashboardView::Dag && !self.connections.picking;
        }
        if let ToolbarHover::Header(header) = control {
            return match header {
                HeaderControl::Project(id) => self.projects.iter().any(|p| p.id == id),
                HeaderControl::CreateProject => !self.busy && !self.project_creation.as_ref().is_some_and(|c| c.pending),
                HeaderControl::Window(_) => self.project_files.window_available,
                _ if self.connections.picking => false,
                HeaderControl::View(_) => true,
                HeaderControl::Save => !self.busy && self.confirmed_project_selected(),
                HeaderControl::Load | HeaderControl::Presence(_) => !self.busy,
            };
        }
        if let ToolbarHover::Checklist(id) | ToolbarHover::Condition(id) | ToolbarHover::Todo(id, ..) = control {
            return !self.connections.picking && self.tasks.iter().any(|task| task.id == id);
        }
        if control == ToolbarHover::Decisions {
            return self.interventions.has_pending();
        }
        if !self.confirmed_project_selected() && control != ToolbarHover::Refresh {
            return false;
        }
        if control == ToolbarHover::Connect {
            return self.connections.picking || (!self.busy && self.toolbar_presented(control));
        }
        if self.busy || self.connections.picking {
            return false;
        }
        if control == ToolbarHover::Play && self.project_loading {
            return false;
        }
        self.toolbar_presented(control)
    }

    // Request ownership gates dispatch, not the colors of otherwise usable controls.
    fn toolbar_presented(&self, control: ToolbarHover) -> bool {
        if matches!(control, ToolbarHover::Owner(_)) {
            return self.confirmed_project_selected()
                && !view::kanban_agent_choices(self).is_empty();
        }
        if control == ToolbarHover::Decisions {
            return self.interventions.has_pending();
        }
        if self.project_id.is_none() && control != ToolbarHover::Refresh {
            return false;
        }
        if !self.confirmed_project_selected()
            && !self.project_creation_pending()
            && control != ToolbarHover::Refresh
        {
            return false;
        }
        if control == ToolbarHover::Connect {
            return true;
        }
        if self.connections.picking
            || control == ToolbarHover::Play
                && self
                    .playback_blocked_reason(self.queue.playing)
                    .is_some()
        {
            return false;
        }
        if matches!(control, ToolbarHover::Edit | ToolbarHover::Delete)
            && self.connections.selected_record().is_some()
        {
            return true;
        }
        match control {
            ToolbarHover::Edit => self.selected_task().is_some_and(|task| {
                task.native_source.is_none() && task.execution_state != ExecutionState::Running
            }),
            ToolbarHover::Delete => self.selected_task().is_some(),
            ToolbarHover::Duplicate => self.selected_task().is_some(),
            ToolbarHover::Play => {
                self.playback_ready || self.project_loading || self.project_creation_pending()
            }
            _ => true,
        }
    }

    fn task_id_for_target(&self, target: &Target) -> Option<uuid::Uuid> {
        match target {
            Target::Task(column, row) => {
                let status = [Status::Todo, Status::Doing, Status::Done]
                    .get(*column)
                    .copied()?;
                self.tasks
                    .iter()
                    .filter(|task| task.status == status && self.kanban_matches(task))
                    .nth(*row)
                    .map(|task| task.id)
            }
            Target::DagTask(index)
            | Target::DagCondition(index)
            | Target::ChecklistToggle(index)
            | Target::ChecklistBody(index)
            | Target::TodoChild { task: index, .. } => self.tasks.get(*index).map(|task| task.id),
            _ => None,
        }
    }

    fn task_hover_placement(&self, id: uuid::Uuid) -> Option<(u8, usize, usize, usize)> {
        if self.dashboard_view == DashboardView::Dag {
            return self
                .tasks
                .iter()
                .position(|task| task.id == id)
                .map(|index| (1, 0, index, self.tasks.len()));
        }

        let hovered = self.tasks.iter().find(|task| task.id == id)?;
        let status = hovered.status;
        let column = match status {
            Status::Todo => 0,
            Status::Doing => 1,
            Status::Done => 2,
        };
        let task_count = self
            .tasks
            .iter()
            .filter(|task| task.status == status && self.kanban_matches(task))
            .count();
        let selected = self.selected[column].min(task_count.saturating_sub(1));
        let mut effective_offset = self.offsets[column];
        if selected < effective_offset {
            effective_offset = selected;
        }
        let task_area = self.geometry.kanban_tasks[column];
        let visible = usize::from(task_area.height);
        if visible == 0 {
            return None;
        }

        let row_height = |task: &Task| {
            view::kanban_row_height(
                task,
                &self.native_todos,
                task_area,
            )
        };
        let mut selected_span = self
            .tasks
            .iter()
            .filter(|task| task.status == status && self.kanban_matches(task))
            .enumerate()
            .filter(|(row, _)| *row >= effective_offset && *row <= selected)
            .map(|(_, task)| row_height(task))
            .sum::<usize>();
        for task in self
            .tasks
            .iter()
            .filter(|task| task.status == status && self.kanban_matches(task))
            .skip(effective_offset)
            .take(selected.saturating_sub(effective_offset))
        {
            if selected_span <= visible {
                break;
            }
            selected_span -= row_height(task);
            effective_offset += 1;
        }

        let mut top = 0;
        for task in self
            .tasks
            .iter()
            .filter(|task| task.status == status && self.kanban_matches(task))
            .skip(effective_offset)
        {
            let height = row_height(task);
            if task.id == id {
                if top >= visible {
                    return None;
                }
                return Some((0, column, top, height.min(visible - top)));
            }
            top += height;
            if top >= visible {
                return None;
            }
        }
        None
    }

    fn reconcile_task_interaction(
        &mut self,
        previous_hover_placement: Option<(u8, usize, usize, usize)>,
    ) {
        let Some(hovered_id) = self.hovered_task_id else {
            return;
        };
        if previous_hover_placement.is_none()
            || self.task_hover_placement(hovered_id) != previous_hover_placement
        {
            self.hovered_task_id = None;
        }
    }

    fn select_task_in_view(&mut self, id: uuid::Uuid, view: DashboardView) {
        self.graph_lanes.clear();
        if !self.tasks.iter().any(|task| task.id == id) {
            return;
        }
        self.sync_task_owner(id);
        self.connections.clear_selection();
        self.selection_hidden = false;
        match view {
            DashboardView::Kanban => {
                let Some(task) = self.tasks.iter().find(|task| task.id == id) else {
                    return;
                };
                let status = task.status;
                let column = match status {
                    Status::Todo => 0,
                    Status::Doing => 1,
                    Status::Done => 2,
                };
                let Some(selected) = self
                    .tasks
                    .iter()
                    .filter(|task| task.status == status && self.kanban_matches(task))
                    .position(|task| task.id == id)
                else {
                    return;
                };
                self.column = column;
                self.selected[column] = selected;
            }
            DashboardView::Dag => {
                if let Some(selected) = self.tasks.iter().position(|task| task.id == id) {
                    self.dag_selected = selected;
                }
            }
        }
    }

    fn toggle_checklist(&mut self, index: usize, reveal_selected: bool) {
        let Some(task) = self.tasks.get(index) else {
            return;
        };
        if !self
            .native_todos
            .checklist(task)
            .is_some_and(view::checklist_has_phases)
        {
            return;
        }
        let camera = (self.dashboard_view == DashboardView::Dag && !reveal_selected)
            .then(|| view::preserve_dag_viewport(self));
        self.native_todos.toggle(task);
        self.set_menu_hover(None);
        self.hovered_task_id = None;
        self.task_drag = None;
        self.dag_drag = None;
        if let Some(camera) = camera {
            self.queue_dag_camera(camera);
        } else if reveal_selected && self.dashboard_view == DashboardView::Dag {
            self.queue_dag_camera(DagCameraRequest::RevealSelected);
        }
    }

    fn set_dashboard_view(&mut self, view: DashboardView) {
        if self.connections.picking {
            return;
        }
        if self.dashboard_view != view {
            self.graph_lanes.clear();
            self.cancel_task_drag();
            let selected = self.selected_task().map(|task| task.id);
            self.dashboard_view = view;
            if let Some(id) = selected {
                self.select_task_in_view(id, view);
            }
            self.detail_scroll = 0;
            self.hovered_task_id = None;
            self.dag_drag = None;
            self.dag_zoom_wheel = None;
            self.geometry = Geometry::default();
            self.connections.arrow_hits.clear();
            self.connections.clear_pointer_hover();
        }
        self.toolbar_selected = None;
        self.set_menu_hover(None);
    }

    fn cleanup_available(&self) -> bool {
        self.confirmed_project_selected()
            && !self.project_loading
            && !self.busy
            && self.cleanup_pending.is_none()
            && !self.connections.picking
            && self.task_drag.is_none()
    }

    fn clean_completed(&mut self) {
        let Some(project) = self.project_id.filter(|_| self.cleanup_available()) else {
            return;
        };
        self.busy = true;
        self.set_menu_hover(None);
        self.message = "Deleting Done tasks for all owners in this project…".into();
        self.send(Work::CleanCompleted(project, self.project_request));
        if self.busy {
            self.cleanup_pending = Some((project, self.project_request));
        }
    }

    fn toggle_dag_direction(&mut self) {
        if self.dashboard_view != DashboardView::Dag
            || self.connections.picking
        {
            return;
        }
        self.cancel_task_drag();
        self.dag_drag = None;
        self.dag_horizontal = !self.dag_horizontal;
        self.set_menu_hover(None);
        self.queue_dag_camera(
            if self.selected_task().is_none() && self.kanban_agent.is_some() {
                DagCameraRequest::CenterLane
            } else {
                DagCameraRequest::CenterSelected
            },
        );
        self.message = if self.dag_horizontal {
            "Graph: left to right · Select Rotate or press G for top to bottom."
        } else {
            "Graph: top to bottom · Select Rotate or press G for left to right."
        }
        .into();
    }
    fn capture_project_navigation(&mut self) {
        if let Some(id) = self.project_id.filter(|id| !self.provisional_project(*id)) {
            self.project_navigation.insert(
                id,
                ProjectNavigation {
                    dashboard_view: self.dashboard_view,
                    kanban_agent: self.kanban_agent.clone(),
                    selected_task_id: self.selected_task().map(|task| task.id),
                    dag_selected: self.dag_selected,
                    dag_zoom: self.dag_zoom,
                    dag_horizontal: self.dag_horizontal,
                    dag_pan_x: self.dag_pan_x,
                    dag_pan_y: self.dag_pan_y,
                    selected: self.selected,
                    offsets: self.offsets,
                    column: self.column,
                    detail_scroll: self.detail_scroll,
                },
            );
            self.connections.release_expanded_routes();
            self.project_connections
                .insert(id, std::mem::take(&mut self.connections));
            if let Some(form) = self.form.take() {
                self.project_forms.insert(id, form);
            }
        }
    }

    fn restore_project_navigation(&mut self, id: uuid::Uuid) {
        if let Some(state) = self.project_navigation.get(&id).cloned() {
            self.dashboard_view = state.dashboard_view;
            self.kanban_agent = state.kanban_agent;
            self.dag_selected = state.dag_selected;
            self.dag_zoom = state.dag_zoom;
            self.dag_horizontal = state.dag_horizontal;
            self.dag_pan_x = state.dag_pan_x;
            self.dag_pan_y = state.dag_pan_y;
            self.selected = state.selected;
            self.offsets = state.offsets;
            self.column = state.column;
            self.detail_scroll = state.detail_scroll;
            if state.selected_task_id.is_none() && self.kanban_agent.is_some() {
                self.hide_board_selection();
            }
        }
        // A focus transition within the same live Herdr inventory can retain
        // that inventory; never display another source's hierarchy on arrival.
        if !self.projects.iter().find(|p| p.id == id)
            .is_some_and(|p| focus::workspace(p, &self.hierarchy).is_some())
        {
            self.hierarchy = HerdrHierarchy::default();
            self.roster.hierarchy_received(false);
        }
        self.connections = self.project_connections.remove(&id).unwrap_or_default();
        self.connections.catalog(&self.models, &self.hierarchy);
        self.form = self.project_forms.remove(&id);
        if let Some(form) = &mut self.form {
            form.merge_hierarchy(self.hierarchy.clone());
        }
        self.inherit_project_context();
        self.invalidate_project_reads();
        if !self.confirmed_project_selected() {
            return;
        }
        self.project_loading = true;
        self.refresh_catalog();
        self.refresh_pending = true;
        self.send(Work::LoadBoard);
        self.connections.advance_save(&self.work);
    }

    fn invalidate_project_reads(&mut self) {
        self.project_request = self.project_request.wrapping_add(1);
        self.refresh_pending = false;
        let scope = self.project_id.filter(|id| !self.provisional_project(*id));
        if scope.is_none() {
            self.hierarchy = HerdrHierarchy::default();
            self.roster.hierarchy_received(false);
        }
        self.send(Work::ProjectScope(scope, self.project_request));
    }

    fn reset_project_board(&mut self) {
        self.interventions.reset_goals_review();
        self.graph_lanes.clear();
        self.supersede_focus();
        self.project_source = None;
        self.models.clear();
        self.model_error.clear();
        self.models_loading = false;
        self.hierarchy_pending = false;
        let usage = self.queue.usage.clone();
        let maintenance = self.queue.maintenance.clone();
        self.tasks.clear();
        self.task_numbers.take();
        self.managed_agents.clear();
        self.roster.reset_selection();
        self.kanban_agent = None;
        self.ordering_version = 0;
        if self.duplicate_selection.is_some() || self.drop_selection.is_some() {
            // The write has already completed; only the previous board's
            // reconciliation read was holding its controls.
            self.busy = false;
        }
        self.duplicate_selection = None;
        self.drop_selection = None;
        self.drag_snapshot_stale = false;
        self.cancel_task_drag();
        self.default_model = None;
        self.todos.active = false;
        self.native_todos = todos::Projection::default();
        self.task_graph = view::TaskGraphCache::default();
        self.connections = connection::State::default();
        self.dag_selected = 0;
        self.dag_horizontal = false;
        self.selection_hidden = false;
        self.hovered_task_id = None;
        self.dag_camera_request = DagCameraRequest::None;
        self.dag_zoom_wheel = None;
        self.dag_drag = None;
        self.selected = [0; 3];
        self.offsets = [0; 3];
        self.column = 0;
        self.detail_scroll = 0;
        self.inspector.reset_content();
        self.form = None;
        self.deleting = None;
        self.dragging_input = None;
        self.project_action = None;
        self.queue = QueueState {
            usage,
            maintenance,
            ..QueueState::default()
        };
        self.transition_started = [None; 3];
        self.refresh_pending = false;
        self.project_loading = false;
        self.set_menu_hover(None);
        self.toolbar_selected = None;
    }

    fn derived_project_activity(
        queue: &QueueState,
        generations: &serde_json::Value,
        decisions: &serde_json::Value,
    ) -> ProjectActivity {
        let generation_running = generations["generations"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["status"].as_str() == Some("running"))
        });
        let decision_running = decisions["decisions"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["status"].as_str() == Some("evaluating"))
        });
        if queue.playing || generation_running || decision_running {
            if queue.usage.paused {
                ProjectActivity::UsageHeld
            } else {
                ProjectActivity::Running
            }
        } else {
            ProjectActivity::Paused
        }
    }

    fn refresh_project_membership(&mut self) {
        if self.project_membership_pending {
            return;
        }
        self.project_membership_pending = true;
        self.send(Work::RefreshProjects);
    }

    fn receive_project_membership(&mut self, mut listing: ProjectList, follow_selection: bool) {
        if let Some(creation) = &self.project_creation {
            let operation_id = creation.request.operation_id;
            if let Some(project) = listing
                .projects
                .iter()
                .find(|project| {
                    project
                        .workspace_binding
                        .operation
                        .as_ref()
                        .is_some_and(|operation| {
                            operation.operation_id == operation_id
                                && matches!(operation.state.as_str(), "completed" | "failed")
                        })
                })
                .cloned()
            {
                self.receive_project_creation(operation_id, Ok(project));
            }
        }
        if let Some(provisional) = self
            .projects
            .iter()
            .find(|project| self.provisional_project(project.id))
        {
            listing.projects.retain(|project| {
                project
                    .workspace_binding
                    .operation
                    .as_ref()
                    .is_none_or(|operation| operation.operation_id != provisional.id)
            });
            listing.projects.push(provisional.clone());
        }
        let local = self.project_id.filter(|id| listing.projects.iter().any(|project| project.id == *id));
        let selected = if follow_selection {
            listing.selected_project_id.or(local)
        } else {
            local.or(listing.selected_project_id)
        };
        let changed_space = self.project_id != selected;
        let rebound = !changed_space && selected.is_some_and(|id| {
            self.projects.iter().find(|p| p.id == id).zip(listing.projects.iter().find(|p| p.id == id))
                .is_some_and(|(old, new)| !focus::same_source(old, new))
        });
        if changed_space {
            self.capture_project_navigation();
            // A background catalog update can remove the active tab while
            // goals are being edited. Keep that draft bound to its original UUID.
            let goals = self.project_action.filter(|action| matches!(action, ProjectAction::Goals { .. }));
            self.reset_project_board();
            self.project_action = goals;
        } else if self.projects.len() != listing.projects.len()
            || !self.projects.iter().zip(&listing.projects).all(|(old, new)| focus::same_source(old, new))
        {
            self.invalidate_focus_source();
        }
        self.projects = listing.projects;
        self.roster.projects_refreshed();
        self.project_id = selected;
        if changed_space {
            if let Some(id) = selected {
                self.restore_project_navigation(id);
            } else {
                self.invalidate_project_reads();
            }
            self.refresh();
        } else if rebound && self.confirmed_project_selected() {
            self.project_source = None;
            self.models.clear();
            self.roster.set_model_catalog(Default::default(), &self.models);
            self.hierarchy = HerdrHierarchy::default();
            self.hierarchy_unavailable();
            self.connections.catalog(&self.models, &self.hierarchy);
            self.hierarchy_pending = false;
            self.refresh_catalog();
            self.refresh();
        }
        self.inherit_project_context();
        self.refresh_project_activity();
    }

    fn receive_project_changes(&mut self, result: Result<ProjectChanges, String>) -> bool {
        let initial = self.project_watch_revision.is_none() && self.project_watch_error.is_none();
        if initial {
            self.busy = false;
            self.playback_ready = true;
        }
        match result {
            Ok(changes) => {
                if self.project_watch_revision == Some(changes.revision)
                    && self.project_watch_error == changes.error
                {
                    return false;
                }
                self.project_watch_revision = Some(changes.revision);
                let recovering = self.project_watch_error.is_some();
                self.project_watch_error = changes.error;
                if let Some(error) = &self.project_watch_error {
                    // A source failure is not evidence that workspaces vanished.
                    self.message = format!("Workspace source unavailable: {error}");
                } else {
                    // A new persisted selection can originate in another Herdr pane.
                    // Never replace an open editor or a pending project operation.
                    let selection = changes.listing.selected_project_id;
                    let follow = !initial && selection != self.project_watch_selection
                        && self.form.is_none() && !self.roster.active && !self.connections.modal()
                        && self.project_creation.is_none() && self.project_action.is_none()
                        && self.task_drag.is_none() && !self.todos.active && !self.project_files.history_open();
                    self.project_watch_selection = selection;
                    self.receive_project_membership(changes.listing, follow);
                    if initial || recovering {
                        self.message = self
                            .projects
                            .iter()
                            .find(|project| Some(project.id) == self.project_id)
                            .map_or_else(
                                || "No live workspaces. Press + to create one.".into(),
                                Self::project_summary,
                            );
                    }
                }
                true
            }
            Err(error) => {
                if self.project_watch_error.as_ref() == Some(&error) {
                    return false;
                }
                self.message = format!("Workspace updates unavailable: {error}");
                self.project_watch_error = Some(error);
                true
            }
        }
    }

    fn refresh_project_activity(&mut self) {
        if self.project_activity_pending {
            return;
        }
        self.project_activity_pending = true;
        let serial = self.interventions.next_refresh();
        let projects = self
            .projects
            .iter()
            .filter(|project| !self.provisional_project(project.id))
            .cloned()
            .collect();
        self.send(Work::ProjectActivity(serial, projects));
    }

    fn select_project(&mut self, index: usize) {
        let Some(project) = self.projects.get(index) else {
            return;
        };
        if self.project_id == Some(project.id) {
            self.project_action = None;
            return;
        }
        let id = project.id;
        let name = project.name.clone();
        self.capture_project_navigation();
        self.reset_project_board();
        self.project_id = Some(id);
        self.restore_project_navigation(id);
        if self.provisional_project(id) {
            self.message = Self::project_summary(&self.projects[index]);
        } else {
            self.message = format!("Loading {name}…");
            self.send(Work::SelectProject(id));
            self.refresh();
        }
    }

    fn switch_project(&mut self, forward: bool) {
        if self.projects.len() < 2 {
            return;
        }
        let current = self
            .project_id
            .and_then(|id| self.projects.iter().position(|project| project.id == id))
            .unwrap_or(0);
        let next = if forward {
            (current + 1) % self.projects.len()
        } else {
            (current + self.projects.len() - 1) % self.projects.len()
        };
        self.select_project(next);
    }

    fn refresh_catalog(&mut self) {
        self.catalog_request = self.catalog_request.wrapping_add(1);
        self.models_loading = true;
        self.send(Work::ProjectCatalog(self.catalog_request));
    }

    fn native_source_summary(&self) -> String {
        let info = match &self.project_source {
            Some(Ok(info)) => info,
            Some(Err(error)) => return format!("Native source unavailable: {error}"),
            None => return if self.confirmed_project_selected() {
                "Native source: waiting for the server…"
            } else {
                "No confirmed workspace selected."
            }.into(),
        };
        let source = match info.source {
            ProjectSourceKind::Single => "Single",
            ProjectSourceKind::Legacy => "Legacy",
            ProjectSourceKind::PrivateEditor => "Editable",
        };
        let editor = match (&info.source, &info.editor) {
            (ProjectSourceKind::Legacy, _) | (_, ProjectEditorCapability::NotInstrumented) =>
                "not instrumented",
            (_, ProjectEditorCapability::RequiresLiveAttestation) =>
                "requires a verified live connection to the exact owner",
        };
        format!("Native source: {source} · Context editor: {editor}")
    }

    fn single_source(&self) -> bool {
        matches!(&self.project_source, Some(Ok(info)) if info.source == ProjectSourceKind::Single
            && !info.private_creation_enabled)
    }

    fn create_next_project(&mut self) {
        if self.busy
            || self
                .project_creation
                .as_ref()
                .is_some_and(|creation| creation.pending)
        {
            return;
        }
        if self.project_creation.is_none() {
            let operation_id = uuid::Uuid::new_v4();
            self.project_creation = Some(ProjectCreation {
                request: CreateProject {
                    name: None,
                    operation_id,
                },
                previous_project: self.project_id,
                pending: false,
                uncertain: false,
            });
            self.projects.push(Project {
                max_agents: 16,
                id: operation_id,
                name: String::new(),
                max_parallel_tasks: 1,
                workspace_binding: herdr_trackr::types::WorkspaceBinding {
                    status: herdr_trackr::types::WorkspaceBindingStatus::Uncertain,
                    ..Default::default()
                },
            });
            self.select_project(self.projects.len() - 1);
        }
        let creation = self.project_creation.as_mut().unwrap();
        creation.pending = true;
        let request = creation.request.clone();
        let operation_id = request.operation_id;
        self.message = if creation.uncertain {
            "Retrying the same workspace request…".into()
        } else {
            "Creating workspace…".into()
        };
        self.project_action = None;
        self.set_menu_hover(None);
        if self
            .work
            .send(Work::CreateProject(request))
            .is_err()
        {
            self.receive_project_creation(
                operation_id,
                Err(network::Failure {
                    message: "The API worker stopped. Restart the dashboard.".into(),
                    uncertain: false,
                }),
            );
        }
    }

    fn receive_project_creation(
        &mut self,
        operation_id: uuid::Uuid,
        result: Result<Project, network::Failure>,
    ) {
        let Some(creation) = self
            .project_creation
            .as_mut()
            .filter(|creation| creation.request.operation_id == operation_id)
        else {
            return;
        };
        creation.pending = false;
        let previous = creation.previous_project;
        let selected_provisional = self.project_id == Some(operation_id);
        let failure = match result {
            Ok(project) => {
                let operation = project
                    .workspace_binding
                    .operation
                    .as_ref()
                    .filter(|operation| {
                        operation.operation_id == operation_id && operation.kind == "create"
                    });
                match operation.map(|operation| operation.state.as_str()) {
                    Some("completed") => {
                        self.projects.retain(|existing| {
                            existing.id != operation_id && existing.id != project.id
                        });
                        self.project_activity
                            .entry(project.id)
                            .or_insert(ProjectActivity::Paused);
                        self.projects.push(project);
                        if selected_provisional {
                            self.select_project(self.projects.len() - 1);
                        }
                        self.project_creation = None;
                        return;
                    }
                    Some("failed") => network::Failure {
                        message: operation
                            .and_then(|operation| operation.error.clone())
                            .or(project.workspace_binding.error)
                            .unwrap_or_else(|| "Herdr could not create the workspace.".into()),
                        uncertain: false,
                    },
                    _ => network::Failure {
                        message: "Herdr has not confirmed the new workspace.".into(),
                        uncertain: true,
                    },
                }
            }
            Err(failure) => {
                // A rejected replay cannot disprove an earlier lost commit.
                network::Failure {
                    uncertain: creation.uncertain || failure.uncertain,
                    ..failure
                }
            }
        };
        let outcome = if failure.uncertain {
            self.project_creation.as_mut().unwrap().uncertain = true;
            if let Some(project) = self
                .projects
                .iter_mut()
                .find(|project| project.id == operation_id)
            {
                project.name = "Workspace creation unresolved".into();
                project.workspace_binding.error = Some(failure.message.clone());
            }
            "The workspace may already exist. Select + or press Alt+N to retry the same request."
        } else {
            self.projects.retain(|project| project.id != operation_id);
            if selected_provisional {
                self.capture_project_navigation();
                self.reset_project_board();
                self.project_id = None;
                if let Some(index) = previous
                    .and_then(|id| self.projects.iter().position(|project| project.id == id))
                    .or_else(|| (!self.projects.is_empty()).then_some(0))
                {
                    self.select_project(index);
                } else {
                    self.invalidate_project_reads();
                }
            }
            self.project_creation = None;
            "Select + or press Alt+N to start a new request."
        };
        self.message = format!(
            "{} {} {outcome}",
            if failure.uncertain {
                "Workspace creation was not confirmed."
            } else {
                "Could not create the workspace."
            },
            failure.message
        );
        self.project_files.feedback = Some((self.message.clone(), Instant::now()));
        self.inspector.open_raised(
            "Workspace Creation",
            Some(graphics::IconKind::New),
            self.message.clone(),
        );
        self.refresh_project_membership();
    }

    fn provisional_project(&self, id: uuid::Uuid) -> bool {
        self.project_creation
            .as_ref()
            .is_some_and(|creation| creation.request.operation_id == id)
    }

    fn confirmed_project_selected(&self) -> bool {
        self.project_id
            .is_some_and(|id| !self.provisional_project(id))
    }

    fn project_creation_pending(&self) -> bool {
        self.project_creation.as_ref().is_some_and(|creation| {
            self.project_id == Some(creation.request.operation_id)
                && creation.pending
                && !creation.uncertain
        })
    }

    fn project_rename_draft(
        &mut self,
        id: uuid::Uuid,
        operation_id: uuid::Uuid,
    ) -> Option<&mut ProjectDraft> {
        let draft = if self.project_draft.project_id == Some(id) {
            Some(&mut self.project_draft)
        } else {
            self.project_drafts.get_mut(&id)
        };
        draft.filter(|draft| draft.operation_id == operation_id && draft.submitted.is_some())
    }

    fn receive_project_rename(
        &mut self,
        id: uuid::Uuid,
        operation_id: uuid::Uuid,
        result: Result<Project, network::Failure>,
    ) {
        if self.project_rename_draft(id, operation_id).is_none() {
            return;
        }
        self.busy = false;
        let mut completed = false;
        let mut refresh = false;
        match result {
            Ok(project) => {
                let state = project
                    .workspace_binding
                    .operation
                    .as_ref()
                    .filter(|operation| project.id == id && operation.operation_id == operation_id)
                    .map(|operation| operation.state.as_str());
                let draft = self.project_rename_draft(id, operation_id).unwrap();
                match state {
                    Some("completed") => completed = true,
                    Some("failed") => {
                        draft.uncertain = false;
                        draft.submitted = None;
                        draft.operation_id = uuid::Uuid::new_v4();
                    }
                    _ => {
                        draft.uncertain = true;
                        refresh = true;
                    }
                }
                if matches!(state, Some("completed" | "failed")) {
                    self.message = Self::project_summary(&project);
                    if let Some(existing) =
                        self.projects.iter_mut().find(|existing| existing.id == id)
                    {
                        *existing = project;
                    }
                    self.inherit_project_context();
                } else {
                    self.message = "Rename not confirmed. Reopen Rename Workspace and select Save to retry the same request.".into();
                }
            }
            Err(failure) => {
                let draft = self.project_rename_draft(id, operation_id).unwrap();
                draft.uncertain |= failure.uncertain;
                self.message = if draft.uncertain {
                    format!(
                        "{} Rename not confirmed. Reopen Rename Workspace and select Save to retry the same request.",
                        failure.message
                    )
                } else {
                    draft.submitted = None;
                    draft.operation_id = uuid::Uuid::new_v4();
                    failure.message
                };
                refresh = true;
            }
        }
        if completed {
            if self.project_draft.project_id == Some(id) {
                self.project_draft = ProjectDraft::default();
            }
            self.project_drafts.remove(&id);
            if self.project_action == Some(ProjectAction::Rename { id }) {
                self.project_action = None;
            }
        }
        if refresh {
            self.refresh_project_membership();
        }
    }

    fn inherit_project_context(&mut self) {
        let project = self
            .projects
            .iter()
            .find(|project| Some(project.id) == self.project_id);
        if let Some(form) = &mut self.form {
            form.inherit_project(project);
        }
        self.connections.inherit_project(project);
    }

    fn project_binding_status(project: &Project) -> &'static str {
        use herdr_trackr::types::WorkspaceBindingStatus;
        match &project.workspace_binding.status {
            WorkspaceBindingStatus::Unbound => "unbound",
            WorkspaceBindingStatus::Ready => "ready",
            WorkspaceBindingStatus::Disconnected => "disconnected",
            WorkspaceBindingStatus::Missing => "missing",
            WorkspaceBindingStatus::Conflict => "conflict",
            WorkspaceBindingStatus::Uncertain => "uncertain",
            WorkspaceBindingStatus::ReconnectRequired => "reconnection required",
        }
    }

    fn project_summary(project: &Project) -> String {
        let status = Self::project_binding_status(project);
        match &project.workspace_binding.error {
            Some(error) => format!("{} · {status} · {error}", project.name),
            None => format!("{} · {status}", project.name),
        }
    }

    fn open_project_menu(&mut self, index: usize, origin: Option<(u16, u16)>) {
        if self.busy || self.form.is_some() || self.deleting.is_some() {
            return;
        }
        if let Some(project) = self
            .projects
            .get(index)
            .filter(|project| !self.provisional_project(project.id))
        {
            self.project_context_origin = origin;
            self.project_action = Some(ProjectAction::Menu {
                id: project.id,
                selected: 0,
            });
            self.graph_lanes.clear();
            self.set_menu_hover(None);
        }
    }

    fn begin_project_rename(&mut self, id: uuid::Uuid) {
        if !matches!(self.project_action, Some(ProjectAction::Menu { .. })) {
            self.project_context_origin = None;
        }
        if self.provisional_project(id) {
            return;
        }
        let Some(name) = self
            .projects
            .iter()
            .find(|project| project.id == id)
            .map(|project| project.name.clone())
        else {
            self.project_action = None;
            return;
        };
        if self.project_draft.project_id != Some(id) {
            let next = self
                .project_drafts
                .remove(&id)
                .unwrap_or_else(|| ProjectDraft {
                    project_id: Some(id),
                    name: input::Input::new(name),
                    ..ProjectDraft::default()
                });
            let previous = std::mem::replace(&mut self.project_draft, next);
            if let Some(owner) = previous.project_id {
                self.project_drafts.insert(owner, previous);
            }
        }
        self.project_action = Some(ProjectAction::Rename { id });
        self.menu_focus = usize::from(self.project_draft.submitted.is_some());
        self.message.clear();
        self.set_menu_hover(None);
    }

    fn begin_project_delete(&mut self, id: uuid::Uuid) {
        if !matches!(self.project_action, Some(ProjectAction::Menu { .. })) {
            self.project_context_origin = None;
        }
        if self.project_creation.is_some() {
            self.message =
                "Wait for the workspace creation request to finish before deleting a workspace.".into();
            return;
        }
        if self.projects.iter().any(|project| project.id == id) {
            self.project_action = Some(ProjectAction::Delete { id });
            self.menu_focus = 0;
            self.set_menu_hover(None);
        }
    }

    fn submit_project_rename(&mut self, id: uuid::Uuid) {
        if self.busy || self.provisional_project(id) || self.project_draft.project_id != Some(id) {
            return;
        }
        let name = self.project_draft.name.text.trim().to_owned();
        if name.is_empty() {
            self.message = "Enter a workspace name.".into();
            return;
        }
        if self.project_draft.submitted.is_none()
            && self
                .projects
                .iter()
                .find(|project| project.id == id)
                .is_some_and(|project| project.name == name)
        {
            self.project_action = None;
            return;
        }
        self.busy = true;
        self.message = format!("Renaming workspace to {name}…");
        let body = if let Some(body) = &self.project_draft.submitted {
            body.clone()
        } else {
            let Some(project) = self.projects.iter().find(|project| project.id == id) else {
                self.busy = false;
                self.message = "This project is no longer available.".into();
                return;
            };
            let body = serde_json::json!({
                "name": name,
                "expected_binding_revision": project.workspace_binding.revision,
                "operation_id": self.project_draft.operation_id,
            });
            self.project_draft.submitted = Some(body.clone());
            body
        };
        self.send(Work::RenameProject(
            id,
            self.project_draft.operation_id,
            body,
        ));
    }

    fn confirm_project_delete(&mut self, id: uuid::Uuid) {
        if self.busy || self.project_creation.is_some() {
            return;
        }
        let Some(name) = self
            .projects
            .iter()
            .find(|project| project.id == id)
            .map(|project| project.name.clone())
        else {
            self.project_action = None;
            return;
        };
        self.busy = true;
        self.message = format!("Deleting {name} and its workspace… History will be kept.");
        self.send(Work::DeleteProject(id));
    }

    fn project_action_key(&mut self, key: KeyEvent) {
        let Some(action) = self.project_action else {
            return;
        };
        if let ProjectAction::Goals { id, session } = action {
            self.project_goals_key(id, session, key);
            return;
        }
        if key.code == KeyCode::Esc {
            self.project_action = None;
            self.set_menu_hover(None);
            return;
        }
        if self.busy {
            return;
        }
        if let ProjectAction::Rename { id } = action {
            let editable = self.project_draft.submitted.is_none();
            match view::name_key(key, &self.geometry.hits, &mut self.menu_focus, &mut self.project_draft.name, editable) {
                view::NameAction::Save => self.submit_project_rename(id),
                view::NameAction::Cancel => self.project_action = None,
                view::NameAction::None => {}
            }
            return;
        }
        let focus = match action {
            ProjectAction::Menu { selected, .. } => selected,
            _ => self.menu_focus,
        };
        let stops = self.geometry.hits.iter().filter_map(|hit| {
            let index = match (action, &hit.target) {
                (ProjectAction::Menu { .. }, Target::ProjectRename) => 0,
                (ProjectAction::Menu { .. }, Target::ProjectDelete) if self.project_creation.is_none() => 1,
                (ProjectAction::Menu { .. }, Target::ProjectGoals) => 2,
                (ProjectAction::Delete { .. }, Target::ProjectConfirmDelete) if self.project_creation.is_none() => 0,
                (ProjectAction::Delete { .. }, Target::ProjectCancel) => 1,
                _ => return None,
            };
            Some((index, hit.rect))
        });
        if key.modifiers.is_empty()
            && (matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right)
                || matches!(action, ProjectAction::Menu { .. }) && matches!(key.code, KeyCode::Home | KeyCode::End))
        {
            if let Some(next) = view::dialog_destination(stops, focus, key.code) {
                if let ProjectAction::Menu { id, .. } = action {
                    self.project_action = Some(ProjectAction::Menu { id, selected: next });
                } else {
                    self.menu_focus = next;
                }
            }
            return;
        }
        if key.code == KeyCode::Enter && view::dialog_destination(stops, focus, key.code).is_none() {
            return;
        }
        match action {
            ProjectAction::Menu { id, selected } => match key.code {
                KeyCode::Char('r' | 'R') => self.begin_project_rename(id),
                KeyCode::Delete | KeyCode::Char('d' | 'D') => self.begin_project_delete(id),
                KeyCode::Char('g' | 'G') => self.begin_project_goals(id),
                KeyCode::Enter if selected == 2 => self.begin_project_goals(id),
                KeyCode::Enter if selected == 1 => self.begin_project_delete(id),
                KeyCode::Enter => self.begin_project_rename(id),
                _ => {}
            },
            ProjectAction::Rename { .. } | ProjectAction::Goals { .. } => unreachable!(),
            ProjectAction::Delete { id } => match key.code {
                KeyCode::Enter if self.menu_focus == 0 => self.confirm_project_delete(id),
                KeyCode::Char('y' | 'Y') => self.confirm_project_delete(id),
                KeyCode::Enter | KeyCode::Char('n' | 'N') => {
                    self.project_action = None;
                    self.set_menu_hover(None);
                }
                _ => {}
            },
        }
    }

    fn send(&mut self, work: Work) {
        if let Work::SetStatus(id, Status::Doing) = &work
            && self.tasks.iter().any(|task| {
                task.id == *id && task.native_source.is_none() && !task.trigger_mode.fifo_entry()
            })
        {
            self.busy = false;
            self.drag_snapshot_stale = false;
            self.message = "Connection-only entry requires a resolved, selected Connection. Neither FIFO nor a move to Doing can start this task. Goal recovery does not select a new Connection.".into();
            return;
        }
        // Recheck identities at dispatch, including stale drafts and drag snapshots.
        let native_mutation = match &work {
            Work::SetStatus(id, _) => self.native_task(*id),
            Work::Save(form) => form
                .task_id
                .as_deref()
                .and_then(|id| uuid::Uuid::parse_str(id).ok())
                .is_some_and(|id| self.native_task(id)),
            Work::Reorder(order) => {
                let ids: HashSet<_> = order.task_ids.iter().copied().collect();
                order.lane_move.as_ref().is_some_and(|movement| self.native_task(movement.task_id))
                    || order.task_ids.len() != self.tasks.len()
                    || ids.len() != order.task_ids.len()
                    || self.tasks.iter().enumerate().any(|(index, task)| {
                        if task.native_source.is_some() {
                            order.task_ids[index] != task.id
                        } else {
                            !ids.contains(&task.id)
                        }
                    })
            }
            _ => false,
        };
        if native_mutation {
            self.busy = false;
            self.explain_native_read_only();
            if let Some(form) = self.form.as_mut() {
                form.error = NATIVE_READ_ONLY.into();
            }
            return;
        }
        if self.work.send(work).is_err() {
            self.busy = false;
            self.message = "The API worker stopped. Restart the dashboard.".into();
            if let Some(form) = self.form.as_mut() {
                form.error = self.message.clone();
            }
        }
    }

    fn refresh(&mut self) {
        if self.confirmed_project_selected() {
            self.todos.refresh(&self.work);
            self.connections.refresh(&self.work);
            self.refresh_project_activity();
            if !self.refresh_pending {
                self.refresh_pending = true;
                self.send(Work::Refresh);
            }
            if !self.hierarchy_pending {
                self.hierarchy_pending = true;
                self.send(Work::Hierarchy { epoch: self.focus_sync.epoch, single_source: self.single_source() });
            }
        }
        self.last_poll = Instant::now();
    }
    fn record_transition(&mut self, from: Status, to: Status) {
        let column = match (from, to) {
            (Status::Todo, Status::Doing) => Some(0),
            (Status::Doing, Status::Done) => Some(2),
            _ => None,
        };
        if let Some(column) = column {
            self.transition_started[column] = Some(Instant::now());
        }
    }

    fn set_queue(&mut self, queue: QueueState) {
        if queue.user_presence.mode == UserMode::Afk
            && self.queue.user_presence.mode != UserMode::Afk
        {
            self.interventions.dismiss();
        }
        self.queue = queue;
    }
    // Only the settled ordinary graph is eligible for equal-read suppression.
    // Editors, write settlement and scope/availability transitions still draw.
    fn settled_graph(&self) -> bool {
        self.dashboard_view == DashboardView::Dag
            && !self.project_loading
            && !self.busy
            && self.duplicate_selection.is_none()
            && self.drop_selection.is_none()
            && !self.drag_snapshot_stale
            && !self.focus_sync.awaiting_board
            && self.form.is_none()
            && self.deleting.is_none()
            && self.project_action.is_none()
            && self.project_files.dialog.is_none()
            && !self.roster.active
            && !self.inspector.modal()
            && !self.interventions.modal()
            && !self.connections.modal()
            && !self.connections.picking
            && !self.todos.active
    }

    fn receive(&mut self) -> bool {
        let mut changed = false;
        while let Ok(update) = self.updates.try_recv() {
            let update = match update {
                Update::ProjectNativeSource(id, serial, _) | Update::Models(id, serial, _)
                    if self.project_id != Some(id) || self.catalog_request != serial => continue,
                Update::Cleaned(id, epoch, _) if self.cleanup_pending != Some((id, epoch)) => {
                    continue;
                }
                Update::Cleaned(id, epoch, _) if self.project_id != Some(id) || self.project_request != epoch => {
                    self.cleanup_pending = None;
                    self.busy = false;
                    if self.project_id == Some(id) {
                        // A return visit owns a different board. Re-read, never replay.
                        self.invalidate_project_reads();
                        self.refresh();
                    }
                    changed = true;
                    continue;
                }
                Update::ProjectChanges(result) => {
                    changed |= self.receive_project_changes(result);
                    continue;
                }
                Update::ProjectRead(id, request, update)
                    if self.project_id == Some(id) && self.project_request == request =>
                {
                    *update
                }
                Update::ProjectRead(_, _, _) => continue,
                Update::ProjectSelected(id, request, result) => {
                    if self.project_id == Some(id) && self.project_request == request {
                        if let Err(error) = result {
                            self.message = format!("Could not remember the selected project: {error}");
                            changed = true;
                        }
                    }
                    continue;
                }
                Update::Scoped(id, update) if self.project_id == Some(id) => *update,
                Update::Scoped(id, update) => {
                    // Finish the original project's guarded request without changing
                    // the visible board or allowing a draft to be submitted twice.
                    if update.changes_board() {
                        self.busy = false;
                        changed = true;
                    }
                    match *update {
                        Update::Saved(mut form, result) => match result {
                            Ok(_) => {
                                self.project_forms.remove(&id);
                            }
                            Err(error) => {
                                form.error = error;
                                self.project_forms.insert(id, *form);
                            }
                        },
                        Update::ListGenerated(mut form, result)
                            if self.project_forms.get(&id).is_some_and(|open| open.same_orchestration(&form)) => match result {
                            Ok(_) => {
                                self.project_forms.remove(&id);
                            }
                            Err(error) => {
                                form.error = error;
                                self.project_forms.insert(id, *form);
                            }
                        },
                        Update::Connection(response) => {
                            if let Some(connections) = self.project_connections.get_mut(&id) {
                                connections.receive(response);
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                update => update,
            };
            let full_inventory = matches!(&update, Update::SingleSourceHierarchy(..));
            let update = match update {
                Update::SingleSourceHierarchy(epoch, result) if self.single_source() => Update::Hierarchy(epoch, result),
                Update::SingleSourceHierarchy(..) => {
                    self.hierarchy_pending = false;
                    continue;
                }
                other => other,
            };
            let board_changed = update.changes_board()
                || matches!(&update, Update::Postponed(response) if self.project_id == Some(response.project_id));
            if board_changed {
                // A concurrently loading snapshot may predate this completed write.
                self.invalidate_project_reads();
            }
            let settled = self.settled_graph();
            let visual_change = match &update {
                Update::Snapshot(Ok(list), Ok(queue)) if settled => {
                    list.tasks != self.tasks
                        || list.managed_agents != self.managed_agents
                        || list.default_model != self.default_model
                        || list.ordering_version != self.ordering_version
                        || queue != &self.queue
                        || list.afk_deletions.iter().any(|event| {
                            self.seen_afk_deletions.get(&event.task.id)
                                .is_none_or(|seen| seen.elapsed() >= Duration::from_secs(31))
                        })
                }
                Update::Hierarchy(epoch, Ok(hierarchy)) if settled => {
                    *epoch == self.focus_sync.epoch
                        && (!self.roster.hierarchy_available() || hierarchy != &self.hierarchy)
                }
                Update::Connection(response) if settled => !self.connections.unchanged_listing(response),
                Update::NativeTodos(_) | Update::ProjectActivity(..) | Update::GoalsReview(..) if settled => false,
                Update::Screenshot { release, message } => *release || message.is_some(),
                _ => true,
            };
            changed |= visual_change;
            if visual_change {
                self.task_numbers.take();
            }
            match update {
                Update::Scoped(_, _)
                | Update::ProjectRead(_, _, _)
                | Update::ProjectSelected(_, _, _) => {
                    unreachable!("scoped updates are unwrapped before handling")
                }
                Update::ProjectSaved(result) => {
                    self.busy = false;
                    self.message = match result {
                        Ok(saved) => format!("Saved {} as {}", saved.project_name, saved.filename),
                        Err(error) => format!("Project save not confirmed: {error} Check Load before saving again."),
                    };
                    self.project_files.feedback = Some((self.message.clone(), Instant::now()));
                }
                Update::ProjectSaves(request, result) => {
                    self.receive_project_saves(request, result)
                }
                Update::ProjectFilePicked(request, result) => {
                    self.receive_project_picker(request, result)
                }
                Update::ProjectLoaded(result) => self.receive_project_load(result),
                Update::WindowCapability(available) => {
                    self.project_files.window_available = available
                }
                Update::Screenshot { release, message } => {
                    if release {
                        self.screenshot_busy = false;
                    }
                    if let Some(message) = message {
                        self.message = message;
                    }
                }
                Update::ProjectHistory(request, result) => {
                    self.receive_project_history(request, result)
                }
                Update::Window(result) => {
                    if let Err(error) = result {
                        self.message = format!("Window action failed: {error}");
                        self.project_files.feedback = Some((self.message.clone(), Instant::now()));
                    }
                }
                Update::ProjectChanges(_) => {
                    unreachable!("workspace changes handled before dispatch")
                }
                Update::ProjectMembership(result) => {
                    self.project_membership_pending = false;
                    self.receive_project_changes(result);
                }
                Update::ProjectCreated(operation_id, result) => {
                    self.receive_project_creation(operation_id, result);
                }
                Update::ProjectRenamed(id, operation_id, result) => {
                    self.receive_project_rename(id, operation_id, result);
                }
                Update::ProjectGoals(id, session, result) => self.receive_project_goals(id, session, result),
                Update::CompletionCheck(id, session, result) => {
                    if self.project_action == Some(ProjectAction::Goals { id, session }) {
                        self.project_goals.completion.receive(id, result);
                    } else {
                        let form = if self.project_id == Some(id) { self.form.as_mut() } else { self.project_forms.get_mut(&id) };
                        if let Some(goals) = form.and_then(|f| f.goals.as_mut())
                            && goals.project_id == id && goals.session == session {
                            goals.completion.receive(id, result);
                        }
                    }
                }
                Update::GoalsReview(id, result) => {
                    if self.project_id == Some(id)
                        && let Some(project) = self.projects.iter().find(|project| project.id == id) {
                        match result {
                            Ok(review) => changed |= self.interventions.review_goals(project, review),
                            Err(error) => {
                                let message = format!("Could not review workspace goals: {}", error.message);
                                changed |= self.message != message;
                                self.message = message;
                            }
                        }
                    }
                }
                Update::OrchestrateGoals(id, session, result) => {
                    let open = if self.project_id == Some(id) {
                        self.form.as_mut()
                    } else {
                        self.project_forms.get_mut(&id)
                    };
                    let Some(form) = open else { continue };
                    let Some(goals) = &mut form.goals else { continue };
                    if goals.project_id != id || goals.session != session || goals.base != GoalsBase::Loading {
                        continue;
                    }
                    match result {
                        Ok(saved) => {
                            goals.input = input::Input::new(saved.goals);
                            goals.input.place_text_position(0, None);
                            goals.base = GoalsBase::Ready(saved.revision);
                            form.error.clear();
                        }
                        Err(error) => {
                            goals.base = GoalsBase::Reopen;
                            form.error = format!("Could not load workspace goals: {} Reopen Orchestrate to retry.", error.message);
                        }
                    }
                }
                Update::ProjectDeleted(id, result) => {
                    self.busy = false;
                    match result {
                        Ok(listing) => {
                            let selected = self
                                .project_id
                                .filter(|current| {
                                    *current != id
                                        && listing
                                            .projects
                                            .iter()
                                            .any(|project| project.id == *current)
                                })
                                .or(listing.selected_project_id);
                            let changed_space = self.project_id != selected;
                            if changed_space {
                                self.capture_project_navigation();
                                self.reset_project_board();
                            }
                            self.project_navigation.remove(&id);
                            self.graph_lanes.orders.remove(&id);
                            self.project_connections.remove(&id);
                            self.project_forms.remove(&id);
                            self.project_drafts.remove(&id);
                            self.project_activity.remove(&id);
                            self.projects = listing.projects;
                            self.project_id = selected;
                            self.project_action = None;
                            if self.project_draft.project_id == Some(id) {
                                self.project_draft = ProjectDraft::default();
                            }
                            if changed_space {
                                if let Some(selected) = selected {
                                    self.restore_project_navigation(selected);
                                } else {
                                    self.invalidate_project_reads();
                                }
                                self.refresh();
                            }
                            self.message = self
                                .projects
                                .iter()
                                .find(|project| Some(project.id) == selected)
                                .map_or_else(
                                    || "Project deleted.".into(),
                                    |project| {
                                        format!(
                                            "Project deleted. Now showing {}.",
                                            project.name
                                        )
                                    },
                                );
                            self.refresh_project_activity();
                        }
                        Err(error) => self.message = error,
                    }
                }
                Update::ProjectActivity(serial, mut activity) => {
                    self.project_activity_pending = false;
                    if let Ok(snapshots) = &mut activity.snapshots {
                        for snapshot in snapshots {
                            snapshot.number_tasks(&self.hierarchy, self.roster.hierarchy_available());
                        }
                    }
                    match activity.questions {
                        Ok(questions) => {
                            changed |= !questions.is_empty() || self.interventions.has_pending();
                            self.interventions.refresh(
                                serial,
                                &questions,
                                activity.snapshots.as_deref().unwrap_or(&[]),
                            );
                        }
                        Err(error) => {
                            changed = true;
                            self.message = format!("Could not refresh Shared Questions: {error}")
                        }
                    }
                    match activity.snapshots {
                        Ok(mut states) => {
                            states.retain(|snapshot| {
                                self.projects
                                    .iter()
                                    .any(|project| project.id == snapshot.project.id)
                            });
                            for snapshot in states {
                                let interventions::ActivitySnapshot {
                                    project,
                                    queue,
                                    generations,
                                    decisions,
                                    ..
                                } = snapshot;
                                let next = if self.interventions.project_pending(Some(project.id)) {
                                    ProjectActivity::Paused
                                } else {
                                    Self::derived_project_activity(&queue, &generations, &decisions)
                                };
                                changed |= self.project_activity.insert(project.id, next) != Some(next);
                            }
                        }
                        Err(error) => {
                            changed = true;
                            self.message = format!("Could not refresh project status: {error}")
                        }
                    }
                }
                Update::GoalAttempts(request, result) => {
                    changed |= self.inspector.receive_goal_attempts(request, result);
                }
                Update::Todo(response) => self.todos.receive(response, &self.work),
                Update::NativeTodos(result) => {
                    changed |= result.is_err() || !self.native_todos.loaded || self.native_todos.error.is_some();
                    if let Err(error) = &result {
                        self.message =
                            format!("Native Todo read failed; the displayed list may be out of date: {error}");
                    } else if self.native_todos.error.is_some()
                        && self.message.starts_with("Native Todo read failed;")
                    {
                        self.message = "Native Todos refreshed.".into();
                    }
                    let previous_revision = self.native_todos.revision;
                    self.native_todos.receive(result);
                    self.native_todos.reconcile(&self.tasks);
                    if self.native_todos.revision != previous_revision {
                        if self.dashboard_view == DashboardView::Dag {
                            self.cancel_task_drag();
                        }
                        changed = true;
                        self.hovered_task_id = None;
                    }
                }
                Update::Connection(response) => {
                    if !visual_change {
                        self.connections.settle_listing();
                        continue;
                    }
                    let saved = matches!(response.purpose, connection::Purpose::Save)
                        && response.result.is_ok();
                    self.connections.receive(response);
                    self.connections.advance_save(&self.work);
                    if self.connections.selected.is_some() {
                        self.hide_board_selection();
                    }
                    if saved {
                        self.refresh();
                    }
                }
                Update::ProjectParallelism(id, result) | Update::ProjectAgentLimit(id, result) => {
                    if let Ok(project) = &result {
                        if project.id == id {
                            if let Some(current) =
                                self.projects.iter_mut().find(|current| current.id == id)
                            {
                                *current = project.clone();
                            }
                        }
                    }
                    self.roster.receive_project(id, &result);
                    if self.project_id == Some(id) {
                        self.invalidate_project_reads();
                        self.refresh();
                    }
                }
                Update::ManagedAgent(result) => {
                    if let Err(error) = &result { self.message.clone_from(&error.message); }
                    self.roster.receive(&result);
                    if let Ok(change) = result {
                        match change {
                            roster::Change::Saved(agent) => {
                                for task in &mut self.tasks {
                                    if task.agent_id == Some(agent.id) {
                                        task.assigned_agent = Some(agent.clone());
                                    }
                                }
                                if let Some(current) = self
                                    .managed_agents
                                    .iter_mut()
                                    .find(|current| current.id == agent.id)
                                {
                                    *current = agent;
                                } else {
                                    self.managed_agents.push(agent);
                                }
                            }
                            roster::Change::Deleted(id) => {
                                let selected = self.selected_task().map(|task| task.id);
                                self.managed_agents.retain(|agent| agent.id != id);
                                self.roster.invalidate_native();
                                self.reconcile_inventory_selection(selected);
                            }
                        }
                        if let Some(form) = &mut self.form {
                            form.merge_managed_agents(&self.managed_agents);
                        }
                    }
                    self.refresh();
                }
                Update::NativeAgent(result, readback) => {
                    if let Err(error) = &result { self.message.clone_from(&error.message); }
                    self.roster.receive_native(&result);
                    let hierarchy = match result {
                        Ok(hierarchy) => Some(hierarchy),
                        Err(_) => readback,
                    };
                    if let Some(hierarchy) = hierarchy {
                        self.accept_hierarchy(hierarchy, false);
                    } else {
                        self.hierarchy_unavailable();
                    }
                    self.refresh();
                }
                Update::Snapshot(tasks, queue) => {
                    if !visual_change {
                        self.refresh_pending = false;
                        self.roster.refreshed();
                        continue;
                    }
                    let snapshot_complete = tasks.is_ok() && queue.is_ok();
                    self.project_loading = !snapshot_complete;
                    let dashboard_selected = self
                        .drop_selection
                        .or(self.duplicate_selection)
                        .or_else(|| self.selected_task().map(|task| task.id))
                        .or_else(|| {
                            self.tasks
                                .is_empty()
                                .then(|| {
                                    self.project_id
                                        .and_then(|id| self.project_navigation.get(&id))
                                        .and_then(|state| state.selected_task_id)
                                })
                                .flatten()
                        });
                    self.refresh_pending = false;
                    match tasks {
                        Ok(list) => {
                            self.accept_afk_deletions(list.afk_deletions);
                            if self.task_drag.as_ref().is_some_and(|drag| {
                                drag.expected_version != list.ordering_version
                                    || (self.dashboard_view == DashboardView::Dag
                                        && self.managed_agents != list.managed_agents)
                                    || !drag
                                        .task_ids
                                        .iter()
                                        .copied()
                                        .eq(list.tasks.iter().map(|task| task.id))
                                    || self.tasks.iter().zip(&list.tasks).any(|(old, new)| {
                                        old.status != new.status
                                            || old.agent_id != new.agent_id
                                            || (self.dashboard_view == DashboardView::Dag && (
                                                old.task_kind != new.task_kind || old.task_config != new.task_config
                                                || old.title != new.title || old.native_source != new.native_source
                                            ))
                                            || view::task_lane(old) != view::task_lane(new)
                                    })
                            }) {
                                self.cancel_task_drag();
                                self.message = "Drag cancelled because the task order changed.".into();
                            }
                            self.ordering_version = list.ordering_version;
                            self.default_model = list.default_model;
                            self.managed_agents = list.managed_agents;
                            self.roster.refreshed();
                            self.roster.invalidate_native();
                            if let Some(form) = &mut self.form {
                                form.merge_managed_agents(&self.managed_agents);
                                form.merge_prerequisites(&list.tasks);
                            }
                            let hover_placement = self
                                .hovered_task_id
                                .and_then(|id| self.task_hover_placement(id));
                            let transitions = list
                                .tasks
                                .iter()
                                .filter_map(|task| {
                                    self.tasks
                                        .iter()
                                        .find(|current| current.id == task.id)
                                        .map(|current| (current.status, task.status))
                                })
                                .collect::<Vec<_>>();
                            for (from, to) in transitions {
                                self.record_transition(from, to);
                            }
                            let dag_selected =
                                self.tasks.get(self.dag_selected).map(|task| task.id);
                            let geometry_changed = !self
                                .tasks
                                .iter()
                                .map(|task| (task.id, task.status, view::task_lane(task)))
                                .eq(list
                                    .tasks
                                    .iter()
                                    .map(|task| (task.id, task.status, view::task_lane(task))));
                            for (column, status) in [Status::Todo, Status::Doing, Status::Done]
                                .into_iter()
                                .enumerate()
                            {
                                let selected = self
                                    .tasks
                                    .iter()
                                    .filter(|task| {
                                        task.status == status && self.kanban_matches(task)
                                    })
                                    .nth(self.selected[column])
                                    .map(|task| task.id);
                                let mut count: usize = 0;
                                let mut retained = None;
                                for task in list.tasks.iter().filter(|task| {
                                    task.status == status && self.kanban_matches(task)
                                }) {
                                    if Some(task.id) == selected {
                                        retained = Some(count);
                                    }
                                    count += 1;
                                }
                                self.selected[column] = retained
                                    .unwrap_or(self.selected[column].min(count.saturating_sub(1)));
                            }
                            self.dag_selected = dag_selected
                                .and_then(|id| list.tasks.iter().position(|task| task.id == id))
                                .unwrap_or(
                                    self.dag_selected.min(list.tasks.len().saturating_sub(1)),
                                );
                            if self.dashboard_view == DashboardView::Dag
                                && self.tasks.iter().zip(&list.tasks).any(|(old, new)| {
                                    (self.native_todos.checklist(old).is_some()
                                        || self.native_todos.checklist(new).is_some())
                                        && (old.status != new.status
                                            || old.task_config != new.task_config
                                            || old.native_source != new.native_source)
                                })
                            {
                                self.hovered_task_id = None;
                            }
                            self.tasks = list.tasks;
                            self.native_todos.reconcile(&self.tasks);
                            if let Some(id) = self.duplicate_selection.or(dashboard_selected) {
                                if self.tasks.iter().any(|task| task.id == id) {
                                    self.select_task_in_view(id, self.dashboard_view);
                                } else {
                                    self.hide_board_selection();
                                    if self.dashboard_view == DashboardView::Dag {
                                        self.queue_dag_camera(DagCameraRequest::CenterLane);
                                    }
                                }
                            } else {
                                self.reconcile_kanban_agent();
                                if !self.selection_hidden {
                                    if let Some(id) = self
                                        .tasks
                                        .iter()
                                        .find(|task| self.kanban_matches(task))
                                        .map(|task| task.id)
                                    {
                                        self.select_task_in_view(id, self.dashboard_view);
                                    } else {
                                        self.hide_board_selection();
                                    }
                                }
                            }
                            self.reconcile_kanban_agent();
                            if self.duplicate_selection.take().is_some() {
                                self.busy = false;
                            }
                            self.reconcile_task_interaction(hover_placement);
                            if geometry_changed {
                                self.geometry = Geometry::default();
                                self.connections.arrow_hits.clear();
                            }
                        }
                        Err(error) => {
                            if self.duplicate_selection.is_some() {
                                self.busy = false;
                            }
                            self.message = format!("Board refresh failed: {error}");
                        }
                    }
                    match queue {
                        Ok(queue) => self.set_queue(queue),
                        Err(error) => self.message = format!("Queue refresh failed: {error}"),
                    }
                    if self.drop_selection.is_some() {
                        self.busy = false;
                        if snapshot_complete {
                            self.drop_selection = None;
                            self.drag_snapshot_stale = false;
                        }
                    }
                    if snapshot_complete && self.focus_sync.awaiting_board {
                        self.follow_herdr_focus();
                    }
                }
                Update::SingleSourceHierarchy(..) => unreachable!("single-source reads checked before dispatch"),
                Update::AgentFocused(epoch, result) => self.receive_focus_reply(epoch, result),
                Update::Hierarchy(epoch, result) => {
                    self.hierarchy_pending = false;
                    if epoch != self.focus_sync.epoch {
                        if let Ok(hierarchy) = result {
                            self.remember_superseded_focus(epoch, &hierarchy);
                        }
                        continue;
                    }
                    self.focus_sync.latest_response = epoch;
                    // An initial scoped poll can omit the pane focused in a
                    // different workspace. Only a full inventory can tell us
                    // that the old external focus has actually disappeared.
                    let observe = full_inventory || result.as_ref().is_ok_and(|h| h.focused_agent_id.is_some());
                    match result {
                        Ok(hierarchy) if visual_change => self.accept_hierarchy(hierarchy, observe),
                        Ok(_) => {
                            // Focus can settle against an identical inventory without reselecting the task.
                            if observe { changed |= self.follow_herdr_focus(); }
                        }
                        Err(error) => {
                            self.hierarchy_unavailable();
                            let message = format!("Hierarchy unavailable: {error}");
                            if let Some(form) =
                                self.form.as_mut().filter(|form| form.error.is_empty())
                            {
                                form.error = message.clone();
                            }
                            self.message = message;
                        }
                    }
                }
                Update::Playback(result) => {
                    let failed = result.is_err();
                    self.busy = false;
                    match result {
                        Ok(queue) => {
                            self.playback_ready = true;
                            self.message = if queue.playing {
                                "Playing"
                            } else {
                                "Paused. Active work may finish; no new work will start."
                            }
                            .into();
                            self.set_queue(queue);
                        }
                        Err(error) => {
                            self.message = if self.playback_ready {
                                format!("Playback change not confirmed: {error}")
                            } else {
                                format!(
                                    "Startup pause not confirmed: {error} Press R to retry before playing."
                                )
                            }
                        }
                    }
                    if self.roster.active {
                        self.roster
                            .feedback(if failed { &self.message } else { "" });
                    }
                }
                Update::UserPresence(result) => {
                    self.busy = false;
                    match result {
                        Ok(presence) => {
                            let mode = presence.mode;
                            if mode == UserMode::Afk {
                                self.interventions.dismiss();
                            }
                            self.queue.user_presence = presence;
                            self.message = match mode {
                                UserMode::Afk => "AFK in all projects. Trackr deletes active and newly started Ask User and Prompt User to Complete Task entries. Human checkpoints wait.",
                                UserMode::Active => {
                                    "Active: you can receive questions and tasks again."
                                }
                            }
                            .into();
                        }
                        Err(error) => self.message = format!("User mode: {error}"),
                    }
                    self.refresh();
                    self.refresh_project_activity();
                }
                Update::Saved(mut form, result) => {
                    self.busy = false;
                    match result {
                        Ok(task) => {
                            self.activate_board_selection();
                            self.form = None;
                            self.set_menu_hover(None);
                            if form.task_id.is_none() && task.model.is_some() {
                                self.default_model = task
                                    .model
                                    .as_deref()
                                    .map(herdr_trackr::model_catalog::preferred_default)
                                    .map(str::to_owned);
                            }
                            self.column = match task.status {
                                Status::Todo => 0,
                                Status::Doing => 1,
                                Status::Done => 2,
                            };
                            if let Some(previous) = self
                                .tasks
                                .iter()
                                .find(|old| old.id == task.id)
                                .map(|old| old.status)
                            {
                                self.record_transition(previous, task.status);
                            }
                            if let Some(index) = self.tasks.iter().position(|old| old.id == task.id)
                            {
                                self.tasks[index] = task.clone();
                            } else {
                                self.tasks.push(task.clone());
                            }
                            self.select_task_in_view(task.id, DashboardView::Kanban);
                            self.dag_selected = self
                                .tasks
                                .iter()
                                .position(|item| item.id == task.id)
                                .unwrap_or(0);
                            self.reconcile_task_interaction(None);
                            self.message = match &task.agent_binding {
                                Some(binding) => format!(
                                    "Task saved and assigned to {}. Press Play to start the queue.",
                                    herdr_trackr::model_catalog::agent_display_label(&binding.name, &binding.model)
                                ),
                                None => "Task saved. No new agent was created.".into(),
                            };
                            self.reveal_task(task.id);
                            if form.task_id.is_some() {
                                self.project_loading = true;
                            }
                            self.refresh();
                        }
                        Err(error) => {
                            form.error = error;
                            if form.model.is_none() {
                                form.model = self.default_model.clone().or_else(|| {
                                    self.models.first().map(|model| model.selector.clone())
                                });
                            }
                            form.follow_focus = true;
                            self.form = Some(*form);
                        }
                    }
                }
                Update::ListGenerated(mut form, result) => {
                    self.busy = false;
                    let same_form = self.form.as_ref().is_some_and(|open| open.same_orchestration(&form));
                    match result {
                        Ok(list) => {
                            self.default_model = list.default_model;
                            let count = list.tasks.len();
                            let first = list.tasks.first().map(|task| task.id);
                            for task in list.tasks {
                                if let Some(index) =
                                    self.tasks.iter().position(|old| old.id == task.id)
                                {
                                    self.tasks[index] = task;
                                } else {
                                    self.tasks.push(task);
                                }
                            }
                            if same_form {
                                self.form = None;
                                self.set_menu_hover(None);
                            }
                            self.queue.playing = false;
                            self.column = 0;
                            if let Some(first) = first {
                                self.select_task_in_view(first, DashboardView::Kanban);
                                self.dag_selected = self
                                    .tasks
                                    .iter()
                                    .position(|task| task.id == first)
                                    .unwrap_or(0);
                            }
                            self.reconcile_task_interaction(None);
                            self.message =
                                format!("Created {count} To-do items. Playback remains paused.");
                            if let Some(first) = first {
                                self.reveal_task(first);
                            }
                            self.refresh();
                        }
                        Err(error) if same_form => {
                            form.error = error;
                            if form.model.is_none() {
                                form.model = self.default_model.clone().or_else(|| {
                                    self.models.first().map(|model| model.selector.clone())
                                });
                            }
                            form.follow_focus = true;
                            self.form = Some(*form);
                        }
                        Err(error) => self.message = error,
                    }
                }
                Update::Duplicated(result) => {
                    match result {
                        Ok(task) => {
                            self.duplicate_selection = Some(task.id);
                            self.message = "Task duplicated.".into();
                        }
                        Err(error) => {
                            self.busy = false;
                            self.message = error;
                        }
                    }
                    self.refresh();
                }
                Update::Reordered(moved, result) => {
                    self.busy = false;
                    match result {
                        Ok(list) => {
                            let selected = moved.or_else(|| self.selected_task().map(|task| task.id));
                            self.ordering_version = list.ordering_version;
                            self.default_model = list.default_model;
                            self.managed_agents = list.managed_agents;
                            self.accept_afk_deletions(list.afk_deletions);
                            self.tasks = list.tasks;
                            self.native_todos.reconcile(&self.tasks);
                            if let Some(id) = selected {
                                self.select_task_in_view(id, self.dashboard_view);
                            }
                            self.reconcile_task_interaction(None);
                            self.geometry = Geometry::default();
                            self.connections.arrow_hits.clear();
                            self.message = if moved.is_some() {
                                "Task owner and order saved."
                            } else {
                                "Task order saved."
                            }.into();
                        }
                        Err(error) => {
                            self.drop_selection = moved.or_else(|| self.selected_task().map(|task| task.id));
                            self.drag_snapshot_stale = self.drop_selection.is_some();
                            self.busy = self.drag_snapshot_stale;
                            self.message = if error.uncertain {
                                format!("Task move outcome unknown: {} Refreshing the board without retrying.", error.message)
                            } else {
                                format!("Task move rejected: {}", error.message)
                            };
                            self.refresh_pending = false;
                            self.refresh();
                        }
                    }
                }
                Update::StatusChanged(id, result) => {
                    self.drop_selection = Some(id);
                    self.drag_snapshot_stale = true;
                    self.message = match result {
                        Ok(herdr_trackr::types::TaskStatusResult::Deleted { deleted }) => {
                            self.drop_selection = None;
                            self.busy = false;
                            self.accept_afk_deletions(vec![deleted]);
                            "Task deleted because AFK mode was on.".into()
                        }
                        Ok(herdr_trackr::types::TaskStatusResult::Task(_)) => {
                            "Task status saved. Refreshing task order and queue…".into()
                        }
                        Err(error) => error,
                    };
                    // A poll queued before the write cannot reconcile its effects.
                    self.refresh_pending = false;
                    self.refresh();
                }
                Update::Intervention(response) => {
                    let feedback = response.result.as_ref().err().map(|failure| {
                        if failure.uncertain {
                            format!(
                                "{} Response not confirmed. Refresh and check the question before trying again.",
                                failure.message
                            )
                        } else {
                            failure.message.clone()
                        }
                    });
                    if self.interventions.receive(response) {
                        self.message = feedback.unwrap_or_else(|| {
                            "Refreshing question status…".into()
                        });
                        self.project_activity_pending = false;
                        self.refresh_pending = false;
                        self.refresh();
                    }
                }
                Update::Postponed(response) => {
                    if self.interventions.receive_postponed(&response) {
                        self.message = match response.result {
                            Ok(queue) => {
                                let message = if queue.playing {
                                    "The queue is still playing. You can keep editing your draft."
                                } else {
                                    "Queue paused. Your draft is still here."
                                };
                                if self.project_id == Some(response.project_id) {
                                    self.queue = queue;
                                }
                                message.into()
                            }
                            Err(failure) => failure.message,
                        };
                        self.project_activity_pending = false;
                        self.refresh_pending = false;
                        self.refresh();
                    }
                }
                Update::Cleaned(_, _, result) => {
                    self.cleanup_pending = None;
                    self.busy = false;
                    match result {
                        Ok(receipt) => {
                            let count = receipt.deleted_ids.len();
                            if count > 0 {
                                let selected = self.selected_task().map(|task| task.id);
                                let removed: HashSet<_> = receipt.deleted_ids.into_iter().collect();
                                self.tasks.retain(|task| !removed.contains(&task.id));
                                if let Some(id) = selected {
                                    if removed.contains(&id) {
                                        self.hide_board_selection();
                                    } else {
                                        self.select_task_in_view(id, self.dashboard_view);
                                    }
                                }
                                self.native_todos.reconcile(&self.tasks);
                                self.reconcile_task_interaction(None);
                                self.geometry = Geometry::default();
                                self.connections.arrow_hits.clear();
                            }
                            self.message = format!("Clean-up complete. Done tasks removed: {count}. Herdr history is unchanged.");
                            self.project_loading = true;
                            self.refresh();
                        }
                        Err(failure) => {
                            self.message = if failure.uncertain {
                                self.project_loading = true;
                                self.refresh();
                                format!("Clean-up not confirmed: {} Trackr did not retry. Refresh and check the board.", failure.message)
                            } else {
                                format!("Clean-up rejected: {}", failure.message)
                            };
                            self.inspector.open_raised("Clean-Up", Some(graphics::IconKind::Broom), self.message.clone());
                        }
                    }
                }
                Update::Deleted(id, result) => {
                    self.busy = false;
                    self.deleting = None;
                    self.set_menu_hover(None);
                    match result {
                        Ok(()) => {
                            let selected = self.selected_task().map(|task| task.id);
                            let dag_selected =
                                self.tasks.get(self.dag_selected).map(|task| task.id);
                            self.tasks.retain(|task| task.id.to_string() != id);
                            self.dag_selected = dag_selected
                                .and_then(|selected| {
                                    self.tasks.iter().position(|task| task.id == selected)
                                })
                                .unwrap_or(
                                    self.dag_selected.min(self.tasks.len().saturating_sub(1)),
                                );
                            if let Some(selected) = selected {
                                if self.tasks.iter().any(|task| task.id == selected) {
                                    self.select_task_in_view(selected, self.dashboard_view);
                                } else {
                                    self.hide_board_selection();
                                }
                            }
                            self.reconcile_task_interaction(None);
                            self.detail_scroll = 0;
                            self.message = "Task deleted.".into();
                            self.project_loading = true;
                            self.refresh();
                        }
                        Err(error) => self.message = error,
                    }
                }
                Update::ProjectNativeSource(_, _, result) => self.project_source = Some(result),
                Update::Models(_, _, result) => {
                    self.models_loading = false;
                    if !self.model_error.is_empty() && self.message == self.model_error {
                        self.message.clear();
                    }
                    match result {
                        Ok(models::Catalog { models, roster_order }) => {
                            self.model_error = if models.is_empty() {
                                "No models available. Check your OMP sign-in and refresh the board."
                                    .into()
                            } else {
                                String::new()
                            };
                            self.models = models;
                            self.roster.set_model_catalog(roster_order, &self.models);
                            self.connections.catalog(&self.models, &self.hierarchy);
                            if let Some(form) = self.form.as_mut() {
                                if form.model.is_none() {
                                    form.model = self.default_model.clone().or_else(|| {
                                        self.models.first().map(|model| model.selector.clone())
                                    });
                                }
                                if form.loop_pattern == AgenticLoopPattern::EscalationFallback
                                    && form.fallback_model.is_none()
                                {
                                    form.fallback_model =
                                        self.models.first().map(|model| model.selector.clone());
                                }
                            }
                        }
                        Err(error) => self.model_error = error,
                    }
                    if !self.model_error.is_empty() {
                        self.message = self.model_error.clone();
                    }
                }
            }
            // An update can consult a label before completing its task/owner mutation.
            if visual_change {
                self.task_numbers.take();
            }
            if board_changed {
                self.refresh();
            }
        }
        if let Some(id) = self.connections.intervention_requested.take() {
            self.cancel_task_drag();
            if !self.interventions.open_decision(&id, self.project_id) {
                self.message = "This decision is not on the pending list. Refreshing… Reopen Decisions to see current requests.".into();
                self.refresh_project_activity();
            }
            changed = true;
        }
        changed
    }

    fn reconcile_inventory_selection(&mut self, selected: Option<uuid::Uuid>) {
        if let Some(id) = selected {
            self.select_task_in_view(id, self.dashboard_view);
        }
        self.reconcile_kanban_agent();
    }

    fn sync_roster_inventory(&mut self) {
        let project = self.projects.iter().find(|project| {
            Some(project.id) == self.project_id && !self.provisional_project(project.id)
        });
        self.roster.sync_project(project);
        self.roster.sync_native(project, &self.hierarchy, &self.tasks);
        if let Some(project) = project && matches!(&self.project_source, Some(Ok(source))
            if source.source == ProjectSourceKind::Legacy && source.editor == ProjectEditorCapability::NotInstrumented) {
            self.roster.show_legacy_context(project.id);
        }
    }

    fn hierarchy_unavailable(&mut self) {
        self.task_numbers.take();
        let selected = self.selected_task().map(|task| task.id);
        self.roster.hierarchy_received(false);
        if let Some(form) = &mut self.form {
            form.merge_hierarchy(HerdrHierarchy::default());
        }
        self.reconcile_inventory_selection(selected);
    }

    fn assignment_hierarchy(&self) -> HerdrHierarchy {
        if self.roster.hierarchy_available() { self.hierarchy.clone() } else { HerdrHierarchy::default() }
    }

    fn accept_hierarchy(&mut self, hierarchy: HerdrHierarchy, follow_focus: bool) {
        self.task_numbers.take();
        let selected = self.selected_task().map(|task| task.id);
        self.roster.hierarchy_received(true);
        if let Some(form) = self.form.as_mut() {
            form.merge_hierarchy(hierarchy.clone());
        }
        self.hierarchy = hierarchy;
        self.connections.catalog(&self.models, &self.hierarchy);
        self.inherit_project_context();
        self.reconcile_inventory_selection(selected);
        if follow_focus {
            self.follow_herdr_focus();
        }
    }

    fn set_menu_hover(&mut self, hovered: Option<MenuHover>) {
        if self.menu_hovered != hovered {
            self.menu_hovered = hovered;
            self.menu_repaint = Instant::now();
        }
    }

    fn dashboard_stops(&self) -> impl Iterator<Item = (ratatui::layout::Rect, DashboardStop)> + Clone + '_ {
        use DashboardStop::*;
        self.geometry.hits.iter().enumerate().filter_map(move |(i, hit)| {
            if self.connections.picking && !matches!(&hit.target, Target::Dock(_) | Target::Task(..) |
                Target::DagTask(_) | Target::Connect | Target::Project(_) | Target::ProjectCreate | Target::KanbanAgentFocus) {
                return None;
            }
            let mut rect = hit.rect;
            let stop = match &hit.target {
                Target::Dock(inspector::Action::Resize) => return None,
                Target::Dock(inspector::Action::Edit) if !self.toolbar_available(ToolbarHover::Edit) => return None,
                Target::Dock(_) => Dock(i),
                Target::Task(c, r) => Card(*c, *r),
                Target::DagTask(i) => GraphCard(*i),
                Target::KanbanAgentFocus => {
                    rect = self.geometry.owner_control;
                    if self.busy { return None; }
                    Toolbar(ToolbarHover::Owner(0))
                }
                Target::KanbanAgent | Target::KanbanAgentPrev => return None,
                target => {
                    let control = match target {
                        Target::Project(i) => ToolbarHover::Header(HeaderControl::Project(self.projects.get(*i)?.id)),
                        Target::ProjectCreate => ToolbarHover::Header(HeaderControl::CreateProject),
                        Target::Window(action) => ToolbarHover::Header(HeaderControl::Window(*action)),
                        Target::DagDirection => ToolbarHover::Rotate,
                        Target::CleanCompleted => ToolbarHover::Cleanup,
                        Target::ChecklistToggle(i) => ToolbarHover::Checklist(self.tasks.get(*i)?.id),
                        Target::DagCondition(i) => ToolbarHover::Condition(self.tasks.get(*i)?.id),
                        Target::TodoChild { task, phase, item } => ToolbarHover::Todo(self.tasks.get(*task)?.id, *phase, *item),
                        _ => HeaderControl::for_target(target).map(ToolbarHover::Header)
                            .or_else(|| view::toolbar_control(target))?,
                    };
                    // Indexed board rows/projects were just resolved against the active snapshot.
                    if !matches!(control, ToolbarHover::Header(HeaderControl::Project(_)) |
                        ToolbarHover::Checklist(_) | ToolbarHover::Condition(_) | ToolbarHover::Todo(..))
                        && !self.toolbar_available(control) { return None; }
                    Toolbar(control)
                }
            };
            (!rect.is_empty()).then_some((rect, stop))
        }).chain(self.geometry.dag_context_headers.iter().enumerate()
            .filter(move |(_, (rect, _))| !rect.is_empty() && !self.connections.picking && !self.busy && !self.project_loading && !self.roster.editing_or_saving())
            .map(|(i, (rect, _))| (*rect, Lane(i))))
    }

    fn dashboard_focused(&self, stop: DashboardStop) -> bool {
        match stop {
            DashboardStop::Dock(i) => self.inspector.focused && match &self.geometry.hits[i].target {
                Target::Dock(action) => self.inspector.focused_control()
                    .map_or(*action == inspector::Action::Tab(self.inspector.tab), |focused| focused == action),
                _ => false,
            },
            DashboardStop::Lane(i) => self.graph_lanes.selected_owner(&self.geometry.dag_context_headers[i].1),
            DashboardStop::Toolbar(control) => self.toolbar_selected == Some(control) && !self.inspector.focused,
            DashboardStop::Card(c, r) => !self.inspector.focused && self.toolbar_selected.is_none()
                && !self.selection_hidden && self.column == c && self.selected[c] == r,
            DashboardStop::GraphCard(i) => !self.inspector.focused && self.toolbar_selected.is_none()
                && !self.selection_hidden && self.dag_selected == i,
        }
    }

    /// Preserve task canvas selection/scrolling until its edge; there the
    /// adjacent controls are reachable without changing the view or pressing F4.
    fn dashboard_navigation_owns(&self, key: KeyCode) -> bool {
        if self.toolbar_selected.is_some() || self.inspector.focused || self.selection_hidden {
            return true;
        }
        if self.dashboard_view == DashboardView::Dag {
            return match key {
                KeyCode::Left | KeyCode::Up => self.dag_selected == 0,
                _ => self.dag_selected + 1 >= self.tasks.len(),
            };
        }
        match key {
            KeyCode::Left => self.column == 0,
            KeyCode::Right => self.column == 2,
            KeyCode::Up => self.selected[self.column] == 0,
            KeyCode::Down => {
                let status = [Status::Todo, Status::Doing, Status::Done][self.column];
                self.tasks.iter().filter(|t| t.status == status && self.kanban_matches(t))
                    .nth(self.selected[self.column] + 1).is_none()
            }
            _ => false,
        }
    }

    fn dashboard_step(&mut self, key: KeyCode) {
        let next = {
            let stops = self.dashboard_stops();
            if matches!(key, KeyCode::Tab | KeyCode::BackTab) {
                let active = stops.clone().position(|(_, stop)| self.dashboard_focused(stop));
                let count = stops.clone().count();
                active.and_then(|i| stops.clone().nth(if key == KeyCode::Tab {
                    (i + 1) % count
                } else {
                    (i + count - 1) % count
                })).map(|(_, stop)| stop)
            } else {
                let current = stops.clone().find(|(_, stop)| self.dashboard_focused(*stop));
                // A FIFO move can select a card outside the last painted viewport.
                // Until it is revealed, the viewport itself is not that card's
                // position. Using it as the origin can jump to an unrelated card.
                let canvas = self.toolbar_selected.is_none() && !self.inspector.focused && !self.selection_hidden;
                if current.is_none() && canvas && self.dashboard_view == DashboardView::Dag
                    && self.dag_selected < self.tasks.len() {
                    drop(stops);
                    self.queue_dag_camera(DagCameraRequest::RevealSelected);
                    return;
                }
                // Empty columns (and graph backgrounds without visible cards)
                // are origins, not synthetic buttons.
                let origin = current.map(|(rect, _)| rect).or_else(|| {
                    (self.toolbar_selected.is_none() && !self.inspector.focused).then_some(
                        if self.dashboard_view == DashboardView::Kanban { self.geometry.columns[self.column] }
                        else { self.geometry.dag }
                    ).filter(|r| !r.is_empty())
                });
                let others = stops.filter(|(_, stop)| current.is_none_or(|(_, active)| active != *stop)
                    && !(canvas && matches!(stop, DashboardStop::Card(..) | DashboardStop::GraphCard(_))));
                let rects = origin.into_iter().chain(others.clone().map(|(r, _)| r));
                view::directional_index(rects, origin.map(|_| 0), key)
                    .and_then(|i| i.checked_sub(usize::from(origin.is_some())))
                    .and_then(|i| others.clone().nth(i)).map(|(_, stop)| stop)
            }
        };
        if let Some(stop) = next {
            self.land_dashboard_focus(stop);
        }
    }

    fn land_dashboard_focus(&mut self, stop: DashboardStop) {
        self.toolbar_selected = None;
        self.inspector.focused = false;
        self.connections.route_focus = false;
        match stop {
            DashboardStop::Toolbar(control) => self.focus_toolbar(control),
            DashboardStop::Dock(i) => {
                self.graph_lanes.clear();
                if let Target::Dock(action) = &self.geometry.hits[i].target {
                    self.inspector.focus_control(action.clone());
                }
            }
            DashboardStop::Lane(i) => {
                self.hide_board_selection();
                self.graph_lanes.set_keyboard_lane(&self.geometry.dag_context_headers[i].1);
            }
            DashboardStop::Card(c, r) => {
                let previous_hover = self.hovered_task_id.and_then(|id| self.task_hover_placement(id));
                self.column = c;
                self.selected[c] = r;
                self.activate_board_selection();
                self.detail_scroll = 0;
                self.reconcile_task_interaction(previous_hover);
            }
            DashboardStop::GraphCard(i) => {
                if let Some(task) = self.tasks.get(i) {
                    self.select_task_in_view(task.id, DashboardView::Dag);
                    self.detail_scroll = 0;
                    self.queue_dag_camera(DagCameraRequest::RevealSelected);
                }
            }
        }
    }

    fn focus_toolbar(&mut self, control: ToolbarHover) {
        self.graph_lanes.clear();
        self.inspector.focused = false;
        self.toolbar_selected = Some(match control {
            ToolbarHover::Owner(_) => ToolbarHover::Owner(0),
            control => control,
        });
        self.connections.route_focus = false;
    }

    fn dispatch_toolbar(&mut self, selected: ToolbarHover) {
        if selected == ToolbarHover::Edit && self.reject_native_selection() {
            return;
        }
        if !self.toolbar_available(selected) {
            return;
        }
        if selected == ToolbarHover::Agents {
            self.cancel_task_drag();
            self.roster.open();
            self.reflect_header_in_roster();
            self.refresh();
            self.set_menu_hover(None);
            return;
        }
        if selected == ToolbarHover::Decisions {
            self.cancel_task_drag();
            self.interventions.open();
            self.set_menu_hover(None);
            return;
        }
        if selected == ToolbarHover::Connect {
            self.connection_toggle();
            return;
        }
        if selected == ToolbarHover::Edit && self.connections.selected_record().is_some() {
            self.connection_edit();
            return;
        }
        if selected == ToolbarHover::Delete && self.connections.selected_record().is_some() {
            self.connections.action(
                connection::Action::Delete,
                &self.work,
                &self.models,
                &self.hierarchy,
            );
            return;
        }
        match selected {
            ToolbarHover::New => self.open(false),
            ToolbarHover::Connect => self.connection_toggle(),
            ToolbarHover::Edit => self.open(true),
            ToolbarHover::Duplicate => self.duplicate(),
            ToolbarHover::Delete => self.request_delete(),
            ToolbarHover::ListMaker => self.orchestrate(),
            ToolbarHover::Decisions => self.interventions.open(),
            ToolbarHover::Agents => self.roster.open(),
            ToolbarHover::Refresh => self.manual_refresh(),
            ToolbarHover::Play => self.play(),
            ToolbarHover::Owner(0) => {} // The center only takes focus; use a branch to change owners.
            ToolbarHover::Owner(component) => self.cycle_agent(component < 0),
            ToolbarHover::Rotate => self.toggle_dag_direction(),
            ToolbarHover::Cleanup => self.clean_completed(),
            ToolbarHover::Checklist(id) => {
                if let Some(index) = self.tasks.iter().position(|t| t.id == id) {
                    self.toggle_checklist(index, false);
                }
            }
            ToolbarHover::Condition(id) | ToolbarHover::Todo(id, ..) => {
                self.select_task_in_view(id, self.dashboard_view);
                self.native_todos.focus = match selected {
                    ToolbarHover::Todo(_, phase, item) => Some((id, phase, item)),
                    _ => None,
                };
                self.inspector.show_details();
            }
            ToolbarHover::Header(header) => match header {
                HeaderControl::Project(id) => {
                    if let Some(index) = self.projects.iter().position(|project| project.id == id) {
                        self.select_project(index);
                        self.focus_toolbar(selected);
                    }
                }
                HeaderControl::CreateProject => self.create_next_project(),
                HeaderControl::Window(action) => self.send(Work::Window(action)),
                HeaderControl::Save => self.save_project(),
                HeaderControl::Load => self.open_project_files(),
                HeaderControl::Presence(mode) if self.queue.user_presence.mode != mode => {
                    self.busy = true;
                    self.message = "Updating user availability…".into();
                    self.send(Work::UserPresence(mode));
                }
                HeaderControl::Presence(_) => {}
                HeaderControl::View(view) => {
                    self.set_dashboard_view(view);
                    self.focus_toolbar(selected);
                }
            },
        }
    }

    fn open(&mut self, edit: bool) {
        self.open_kind(edit, TaskKind::Standard);
    }

    fn open_kind(&mut self, edit: bool, task_kind: TaskKind) {
        if edit && self.reject_native_selection() {
            return;
        }
        if self.busy || !self.confirmed_project_selected() {
            return;
        }
        if !edit && self.project_loading {
            self.message =
                "Loading the workspace’s default models. Refresh before creating a task.".into();
            return;
        }
        if !edit
            && matches!(task_kind, TaskKind::Standard | TaskKind::AgenticLoop)
            && let Some(KanbanAgent::Managed(id)) = self.kanban_agent
            && !self.managed_agents.iter().any(|agent| agent.id == id)
        {
            self.message =
                "The selected agent is unavailable. Choose another agent before creating a task."
                    .into();
            return;
        }
        let task = if edit { self.selected_task() } else { None };
        if edit && task.is_none() {
            return;
        }
        if task.is_some_and(|task| task.execution_state == ExecutionState::Running) {
            self.message =
                "You cannot edit a running task. Wait for it to finish or delete it.".into();
            return;
        }
        let mut form = Form::new(
            task_kind,
            task,
            self.default_model.as_deref(),
            self.assignment_hierarchy(),
            &self.models,
        );
        form.merge_managed_agents(&self.managed_agents);
        if !edit {
            if let Some(KanbanAgent::Managed(id)) = self.kanban_agent {
                form.select_managed_agent(id);
            }
        }
        form.merge_prerequisites(&self.tasks);
        form.inherit_project(
            self.projects
                .iter()
                .find(|project| Some(project.id) == self.project_id),
        );
        self.form = Some(form);
        self.hovered_task_id = None;
        self.set_menu_hover(None);
        self.refresh();
    }

    fn orchestrate(&mut self) {
        if self.busy || !self.confirmed_project_selected() {
            return;
        }
        if self.project_loading {
            self.message = "Loading the workspace’s default models. Refresh before using Orchestrate.".into();
            return;
        }
        let id = self.project_id.expect("confirmed workspace");
        let session = uuid::Uuid::new_v4();
        let mut form = Form::new_orchestrate(
            id,
            session,
            self.default_model.as_deref(),
            self.assignment_hierarchy(),
            &self.models,
            self.orchestrate_usage_policy,
            self.orchestrate_preferences,
        );
        form.inherit_project(
            self.projects
                .iter()
                .find(|project| Some(project.id) == self.project_id),
        );
        if self.work.send(Work::ReadOrchestrateGoals(id, session)).is_err() {
            form.goals.as_mut().unwrap().base = GoalsBase::Reopen;
            form.error = "Could not load workspace goals. The API worker stopped. Restart the dashboard.".into();
        }
        self.form = Some(form);
        self.hovered_task_id = None;
        self.set_menu_hover(None);
        self.refresh();
    }

    fn save(&mut self) {
        if self.busy || !self.confirmed_project_selected() {
            return;
        }
        if self.project_loading {
            if let Some(form) = &mut self.form {
                form.error =
                    "Wait for this project's tasks and agents to load. Your draft is still here."
                        .into();
            }
            return;
        }
        if self
            .form
            .as_ref()
            .and_then(|form| form.task_id.as_deref())
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .is_some_and(|id| self.native_task(id))
        {
            self.explain_native_read_only();
            if let Some(form) = self.form.as_mut() {
                form.error = NATIVE_READ_ONLY.into();
            }
            return;
        }
        let Some(form) = self.form.as_mut() else {
            return;
        };
        form.sync_images();
        if form.uncertain {
            form.error = if form.is_list_maker() {
                "The list may already exist. Cancel and refresh before creating another."
            } else {
                "The last save was not confirmed. Cancel and refresh before saving again."
            }
            .into();
            return;
        }
        if form
            .task_id
            .as_deref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .is_some_and(|id| {
                self.tasks
                    .iter()
                    .any(|task| task.id == id && task.execution_state == ExecutionState::Running)
            })
        {
            form.error = "The task started while you were editing. You cannot save changes while it runs. Your draft is still here.".into();
            return;
        }
        if let Some(error) = form.validation() {
            form.error = error.into();
            let field = match error {
                "At most 64 prerequisites are allowed."
                | "A prerequisite is unavailable. Remove it explicitly or refresh." => {
                    Field::Prerequisite
                }
                "Select a named agent; create one in Agents if the roster is empty."
                | "The assigned roster agent is unavailable. Select an available agent."
                | "The selected agent requires its exact model. Select the agent again." => {
                    Field::ManagedAgent
                }
                "A title is required." => Field::Title,
                "An Orchestrator model is required." => Field::Model,
                "An end condition is required." => Field::EndCondition,
                "An owning OMP model is required." => Field::Model,
                "Select an existing tab for Ask User."
                | "The selected tab is unavailable in this workspace. Choose another tab." => {
                    Field::Tab
                }
                "Select an existing OMP agent for Ask User." => Field::Agent,
                "The selected agent is unavailable in this tab. Choose another agent." => {
                    Field::Agent
                }
                _ if form.has_checklist() => Field::TodoAddPhase,
                _ if form.has_subagents() => form.focus_invalid_subagent(),
                _ if form.is_list_maker() => Field::WorkspaceGoals,
                _ => Field::Title,
            };
            form.focus_control(field, 0);
            return;
        }
        form.error.clear();
        let snapshot = Box::new(form.clone());
        let list_maker = snapshot.is_list_maker();
        self.busy = true;
        self.set_menu_hover(None);
        self.message.clear();
        self.send(if list_maker {
            Work::GenerateList(snapshot)
        } else {
            Work::Save(snapshot)
        });
    }

    fn project_playback_restriction(&self) -> Option<&'static str> {
        if self.busy {
            Some("Wait for the current change to finish before changing playback.")
        } else if self.project_loading || !self.confirmed_project_selected() {
            Some("Wait for the selected project's queue to load before changing playback.")
        } else if !self.playback_ready {
            Some("The startup pause has not been confirmed. Press R to retry.")
        } else {
            self.playback_blocked_reason(self.queue.playing)
        }
    }

    fn play(&mut self) {
        if let Some(reason) = self.project_playback_restriction() {
            self.message = reason.into();
            return;
        }
        self.busy = true;
        self.set_menu_hover(None);
        self.send(Work::Playback(!self.queue.playing));
    }

    fn begin_delete(&mut self, id: String) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.set_menu_hover(None);
        self.send(Work::Delete(id));
    }

    fn request_delete(&mut self) {
        if self.busy {
            return;
        }
        let Some((id, confirm)) = self.selected_task().map(|task| {
            (
                task.id.to_string(),
                task.native_source.is_none() && task.status == Status::Doing,
            )
        }) else {
            return;
        };
        if confirm {
            self.deleting = Some(id);
            self.menu_focus = 0;
            self.hovered_task_id = None;
            self.set_menu_hover(None);
        } else {
            self.begin_delete(id);
        }
    }

    fn delete(&mut self) {
        if let Some(id) = self.deleting.clone() {
            self.begin_delete(id);
        }
    }

    fn duplicate(&mut self) {
        if !self.toolbar_available(ToolbarHover::Duplicate) {
            return;
        }
        let Some(task) = self.selected_task() else {
            return;
        };
        let id = task.id.to_string();
        self.cancel_task_drag();
        self.busy = true;
        self.set_menu_hover(None);
        self.message.clear();
        self.send(Work::Duplicate(id));
    }

    fn move_task(&mut self, down: bool) {
        self.activate_board_selection();
        let hover_placement = self
            .hovered_task_id
            .and_then(|id| self.task_hover_placement(id));
        let status = [Status::Todo, Status::Doing, Status::Done][self.column];
        let count = self
            .tasks
            .iter()
            .filter(|task| task.status == status && self.kanban_matches(task))
            .count();
        self.selected[self.column] = if down {
            (self.selected[self.column] + 1).min(count.saturating_sub(1))
        } else {
            self.selected[self.column].saturating_sub(1)
        };
        self.detail_scroll = 0;
        self.reconcile_task_interaction(hover_placement);
        self.sync_selected_owner();
    }

    fn cancel_input_resizes(&mut self) {
        if let Some(form) = &mut self.form {
            form.cancel_input_resize();
        }
        self.connections.cancel_input_resize();
        self.todos.cancel_input_resize();
        self.interventions.cancel_input_resize();
    }

    fn cancel_inactive_input_resizes(&mut self) {
        let todos = !self.roster.active && self.todos.active;
        let interventions = !self.roster.active
            && !todos
            && interventions::available(self)
            && self.interventions.modal();
        let blocked = self.roster.active
            || todos
            || interventions
            || self.project_files.dialog.is_some()
            || self.inspector.modal()
            || self.project_action.is_some()
            || self.deleting.is_some();
        if blocked || self.busy {
            if let Some(form) = &mut self.form {
                form.cancel_input_resize();
            }
        }
        let connections = !blocked && self.form.is_none() && self.connections.modal();
        if !connections {
            self.connections.cancel_input_resize();
        }
        if !todos {
            self.todos.cancel_input_resize();
        }
        if !interventions {
            self.interventions.cancel_input_resize();
        }
    }

    // Paint-only: dispatch still happens on down. Cancel on the next input,
    // including a drag, even if the press opened or closed its original menu.
    fn clear_button_press(&mut self) {
        self.pressed_button = None;
        if let Some(form) = &mut self.form {
            form.pressed_component = None;
        }
        self.roster.clear_button_press();
        self.inspector.pressed_control = None;
        self.project_files.pressed_scroll = None;
        self.connections.pressed = None;
        self.interventions.clear_button_press();
    }

    fn resize(&mut self) {
        self.graph_lanes.release_pointer();
        self.clear_button_press();
        self.cancel_input_resizes();
        self.cancel_board_capture();
        self.cancel_inspector_resize();
        self.dag_zoom_wheel = None;
        self.hovered_task_id = None;
        self.geometry = Geometry::default();
        self.roster.clear_hits();
        self.connections.arrow_hits.clear();
        self.connections.clear_pointer_hover();
        self.connections.resize();
        self.project_goals.reset_pointer();
        self.interventions.resize();
        if let Some(form) = self.form.as_mut() {
            form.resize();
        }
    }
    fn queue_dag_camera(&mut self, request: DagCameraRequest) {
        self.hovered_task_id = None;
        self.connections.clear_pointer_hover();
        if !matches!(request, DagCameraRequest::ZoomAt { .. }) {
            self.dag_zoom_wheel = None;
        }
        if let (
            DagCameraRequest::ZoomAt {
                screen_x, screen_y, ..
            },
            DagCameraRequest::ZoomAt {
                screen_x: next_x,
                screen_y: next_y,
                ..
            },
        ) = (self.dag_camera_request, request)
        {
            if (screen_x, screen_y) == (next_x, next_y) {
                // Pan still belongs to the last drawn zoom. Keep that inverse
                // mapping while the queued wheel burst advances the zoom.
                return;
            }
        }
        self.dag_camera_request = request;
    }

    fn dag_wheel_requests_zoom(&mut self, down: bool) -> bool {
        let direction = if down { -1 } else { 1 };
        let now = Instant::now();
        let progress = self
            .dag_zoom_wheel
            .map_or(DAG_ZOOM_WHEEL_INITIAL_CREDIT, |wheel| {
                if wheel.direction == direction
                    && wheel.updated_at.elapsed()
                        <= Duration::from_millis(DAG_ZOOM_GESTURE_TIMEOUT_MS)
                {
                    wheel.progress
                } else {
                    DAG_ZOOM_WHEEL_INITIAL_CREDIT
                }
            });
        let accumulated = progress.saturating_add(DAG_ZOOM_WHEEL_UNITS);
        let requests_zoom = accumulated >= DAG_ZOOM_WHEEL_THRESHOLD;
        self.dag_zoom_wheel = Some(DagZoomWheel {
            direction,
            progress: if requests_zoom {
                accumulated - DAG_ZOOM_WHEEL_THRESHOLD
            } else {
                accumulated
            },
            updated_at: now,
        });
        requests_zoom
    }

    fn move_dag_task(&mut self, forward: bool) {
        self.activate_board_selection();
        self.dag_selected = if self.tasks.is_empty() {
            0
        } else if forward {
            self.dag_selected
                .saturating_add(1)
                .min(self.tasks.len() - 1)
        } else {
            self.dag_selected
                .min(self.tasks.len() - 1)
                .saturating_sub(1)
        };
        self.detail_scroll = 0;
        self.sync_selected_owner();
        if !self.tasks.is_empty() {
            self.queue_dag_camera(DagCameraRequest::RevealSelected);
        }
    }

    fn move_dag_task_vertical(&mut self, down: bool) {
        if !down && (self.tasks.is_empty() || self.dag_selected == 0) {
            self.activate_board_selection();
            self.toolbar_selected = Some(ToolbarHover::New);
            return;
        }
        self.move_dag_task(down);
    }

    fn board_reference(&self) -> Option<serde_json::Value> {
        if self.selection_hidden || self.connections.selected.is_some() {
            return None;
        }
        self.selected_task().map(|task| connection::task_ref(task.id))
    }

    fn connection_candidates(&self) -> Vec<connection::Candidate> {
        self.tasks
            .iter()
            .map(|task| connection::Candidate {
                reference: connection::task_ref(task.id),
                label: format!(
                    "{} · {} · {}",
                    task.title,
                    view::task_owner_label(task),
                    task.trigger_mode.as_str()
                ),
                native_observation: task.native_source.is_some(),
            })
            .collect()
    }

    fn connection_toggle(&mut self) {
        if !self.confirmed_project_selected() || (self.busy && !self.connections.picking) {
            return;
        }
        self.cancel_task_drag();
        let candidates = self.connection_candidates();
        self.connections.toggle(candidates);
        if self.connections.picking {
            self.activate_board_selection();
        }
        self.toolbar_selected = None;
        self.dag_drag = None;
        self.connections.hovered = self.board_reference();
    }

    fn connection_edit(&mut self) {
        if self.busy || self.connections.picking {
            return;
        }
        let candidates = self.connection_candidates();
        self.connections
            .edit(candidates, &self.models, &self.hierarchy);
    }

    fn connection_pick_key(&mut self, key: KeyEvent) {
        if key.modifiers.is_empty() && matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right)
            && self.dashboard_navigation_owns(key.code) {
            self.dashboard_step(key.code);
            return;
        }
        if self.inspector.focused && key.code == KeyCode::Enter {
            inspector::key(self, key);
            return;
        }
        if let Some(control) = self.toolbar_selected {
            if matches!(control, ToolbarHover::Owner(_)) && let Some(forward) = view::selector_adjustment(key) {
                self.cycle_agent(!forward);
                return;
            }
            if key.code == KeyCode::Enter {
                if self.dashboard_stops().any(|(_, stop)| stop == DashboardStop::Toolbar(control)) {
                    self.dispatch_toolbar(control);
                }
                return;
            }
        }
        match key.code {
            KeyCode::Char('b' | 'B')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.cycle_agent(
                    key.code == KeyCode::Char('B') || key.modifiers.contains(KeyModifiers::SHIFT),
                );
                self.connections.hovered = self.board_reference();
                return;
            }
            KeyCode::Esc | KeyCode::Char('c' | 'C') => {
                self.connection_toggle();
                return;
            }
            KeyCode::Enter => {
                if let Some(reference) = self.board_reference() {
                    self.connections
                        .pick(reference, &self.models, &self.hierarchy);
                }
                return;
            }
            KeyCode::Up
            | KeyCode::Down
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Char('+' | '=' | '-' | '0') => {}
            _ => return,
        }
        match key.code {
            KeyCode::Left | KeyCode::BackTab if self.dashboard_view == DashboardView::Dag => {
                self.move_dag_task(false)
            }
            KeyCode::Right | KeyCode::Tab if self.dashboard_view == DashboardView::Dag => {
                self.move_dag_task(true)
            }
            KeyCode::Up if self.dashboard_view == DashboardView::Dag => {
                self.move_dag_task_vertical(false)
            }
            KeyCode::Down if self.dashboard_view == DashboardView::Dag => {
                self.move_dag_task_vertical(true)
            }
            KeyCode::Up => self.move_task(false),
            KeyCode::Down => self.move_task(true),
            KeyCode::Left | KeyCode::BackTab => {
                self.activate_board_selection();
                self.column = (self.column + 2) % 3;
                self.sync_selected_owner();
            }
            KeyCode::Right | KeyCode::Tab => {
                self.activate_board_selection();
                self.column = (self.column + 1) % 3;
                self.sync_selected_owner();
            }
            KeyCode::Char('+' | '=') if self.connections.scene.enabled => {
                self.dag_zoom = (self.dag_zoom + 1).min(view::DAG_ZOOM_LEVELS - 1);
                self.queue_dag_camera(DagCameraRequest::RevealSelected);
            }
            KeyCode::Char('-') if self.connections.scene.enabled => {
                self.dag_zoom = self.dag_zoom.saturating_sub(1);
                self.queue_dag_camera(DagCameraRequest::RevealSelected);
            }
            KeyCode::PageDown => {
                self.dag_pan_y = (self.dag_pan_y + 3).min(self.geometry.dag_max_pan_y)
            }
            KeyCode::PageUp => {
                self.dag_pan_y = (self.dag_pan_y - 3).max(self.geometry.dag_min_pan_y)
            }
            _ => {}
        }
        self.connections.hovered = self.board_reference();
    }

    fn open_todos(&mut self) {
        if !self.confirmed_project_selected() {
            return;
        }
        let Some(project) = self
            .projects
            .iter()
            .find(|project| Some(project.id) == self.project_id)
            .cloned()
        else {
            self.message = "Select a project before opening Todos.".into();
            return;
        };
        let task = self
            .selected_task()
            .filter(|task| task.native_source.is_none())
            .map(|task| task.id);
        self.cancel_task_drag();
        self.dag_drag = None;
        self.toolbar_selected = None;
        self.todos.open(&project, task, &self.work);
    }

    fn screenshot_shortcut_action(key: KeyEvent) -> Option<u8> {
        if key.kind != KeyEventKind::Press
            || !(key.modifiers == (KeyModifiers::ALT | KeyModifiers::SHIFT)
                || (key.modifiers == KeyModifiers::ALT
                    && matches!(key.code, KeyCode::Char('Z' | 'X' | 'C'))))
        {
            return None;
        }
        match key.code {
            KeyCode::Char('z' | 'Z') => Some(0),
            KeyCode::Char('x' | 'X') => Some(1),
            KeyCode::Char('c' | 'C') => Some(2),
            _ => None,
        }
    }

    fn key(&mut self, key: KeyEvent) -> bool {
        self.clear_button_press();
        if key.kind == KeyEventKind::Release {
            return false;
        }
        self.cancel_inactive_input_resizes();
        if self.inspector.resizing() {
            self.cancel_inspector_resize();
            if key.code == KeyCode::Esc {
                return false;
            }
        }
        if let Some(action) = Self::screenshot_shortcut_action(key) {
            self.screenshot_action(action);
            return false;
        }
        if let Some(ProjectAction::Goals { id, session }) = self.project_action {
            self.project_goals_key(id, session, key);
            return false;
        }
        if self.roster.active {
            self.sync_roster_inventory();
            self.roster.project_playback_available = self.project_playback_restriction().is_none();
            self.roster.key(
                key,
                &self.managed_agents,
                &self.models,
                &self.work,
                &mut self.clipboard,
            );
            if let Some(owner) = self.roster.take_pick() {
                self.pick_owner(owner);
            }
            if self.roster.take_project_playback() {
                self.play();
                self.roster
                    .feedback(if self.busy { "" } else { &self.message });
            }
            return false;
        }
        if self.graph_lane_menu_key(key) {
            return false;
        }
        if self.busy
            && !self.todos.active
            && self.project_action.is_none()
            && self.project_files.dialog.is_none()
            && key.modifiers == KeyModifiers::SHIFT
            && !(matches!(self.toolbar_selected, Some(ToolbarHover::Owner(_)))
                && self.form.is_none()
                && self.deleting.is_none()
                && !self.connections.modal()
                && !self.todos.active
                && !self.inspector.modal())
            && matches!(key.code, KeyCode::Left | KeyCode::Right)
        {
            self.switch_project(key.code == KeyCode::Right);
            return false;
        }
        if self.todos.active {
            let project = self
                .projects
                .iter()
                .find(|project| Some(project.id) == self.project_id);
            self.todos
                .key(key, project, &self.work, &mut self.clipboard);
            return false;
        }
        if interventions::available(self) {
            if key.modifiers.contains(KeyModifiers::ALT)
                && matches!(key.code, KeyCode::Char('d' | 'D'))
            {
                self.dispatch_toolbar(ToolbarHover::Decisions);
                return false;
            }
            if self.interventions.key(key, &self.work, &mut self.clipboard) {
                self.apply_goals_choice();
                return false;
            }
        }
        if self.project_files.dialog.is_some() {
            self.project_files_key(key);
            return false;
        }
        if self.inspector.modal() {
            inspector::key(self, key);
            return false;
        }
        if self.task_drag.is_some() {
            self.cancel_task_drag();
            if key.code == KeyCode::Esc {
                return false;
            }
        }
        if self.project_action.is_some() {
            self.project_action_key(key);
            return false;
        }
        if self.connections.modal() && self.form.is_none() {
            self.connections.key(
                key,
                &self.work,
                &mut self.clipboard,
                &self.models,
                &self.hierarchy,
            );
            return false;
        }
        if self.connections.picking {
            self.connection_pick_key(key);
            return false;
        }
        if self.deleting.is_some() {
            if !self.busy {
                let stops = self.geometry.hits.iter().filter_map(|hit| match hit.target {
                    Target::ConfirmDelete => Some((0, hit.rect)),
                    Target::CancelDelete => Some((1, hit.rect)),
                    _ => None,
                });
                let destination = view::dialog_destination(stops, self.menu_focus, key.code);
                match key.code {
                    KeyCode::Left | KeyCode::Up | KeyCode::Right | KeyCode::Down if key.modifiers.is_empty() => {
                        if let Some(next) = destination { self.menu_focus = next; }
                    }
                    KeyCode::Enter if destination.is_none() => {}
                    KeyCode::Enter if destination == Some(0) => self.delete(),
                    KeyCode::Char('y' | 'Y') => self.delete(),
                    KeyCode::Enter | KeyCode::Esc | KeyCode::Char('n' | 'N') => {
                        self.deleting = None;
                        self.set_menu_hover(None);
                    }
                    _ => {}
                }
            }
            return false;
        }
        if self.form.is_some() {
            self.form_key(key);
            return false;
        }
        if key.modifiers.is_empty() && matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down)
            && (!self.connections.route_focus || self.inspector.focused)
            && !(matches!(key.code, KeyCode::Up | KeyCode::Down)
                && self.inspector.focused_control() == Some(&inspector::Action::Resize))
            && self.dashboard_navigation_owns(key.code)
        {
            self.dashboard_step(key.code);
            return false;
        }
        if self.inspector.focused && key.code == KeyCode::Enter && inspector::key(self, key) {
            return false;
        }
        if self.connections.route_focus {
            match key.code {
                KeyCode::Left | KeyCode::Up | KeyCode::Right | KeyCode::Down => {
                    self.connections
                        .navigate_routes(matches!(key.code, KeyCode::Right | KeyCode::Down));
                    return false;
                }
                KeyCode::Enter => {
                    self.connection_edit();
                    return false;
                }
                KeyCode::Esc | KeyCode::Tab => {
                    self.connections.clear_selection();
                    if key.code == KeyCode::Tab {
                        self.activate_board_selection();
                    }
                    return false;
                }
                _ => {}
            }
        }
        if key.code == KeyCode::F(9)
            || (matches!(key.code, KeyCode::Char('t' | 'T'))
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT))
        {
            self.open_todos();
            return false;
        }
        match key.code {
            KeyCode::F(6) => {
                if self.connections.route_focus {
                    self.connections.navigate_routes(true);
                } else {
                    let source = self.board_reference();
                    self.connections.cycle_arrow(source.as_ref());
                }
                if self.connections.selected.is_some() {
                    self.hide_board_selection();
                }
                return false;
            }
            KeyCode::F(7) => {
                self.connections.inspect_task = !self.connections.inspect_task;
                self.detail_scroll = 0;
                self.inspector.tab = if self.connections.inspect_task {
                    inspector::Tab::Details
                } else {
                    inspector::Tab::Connections
                };
                return false;
            }
            KeyCode::F(8) => {
                self.connection_toggle();
                return false;
            }
            _ => {}
        }
        if inspector::key(self, key) {
            return false;
        }
        if key.modifiers == KeyModifiers::CONTROL {
            match key.code {
                KeyCode::Char('s' | 'S') => {
                    self.save_project();
                    return false;
                }
                KeyCode::Char('o' | 'O') => {
                    self.open_project_files();
                    return false;
                }
                _ => {}
            }
        }
        if let Some(ToolbarHover::Owner(_)) = self.toolbar_selected
            && let Some(forward) = view::selector_adjustment(key)
        {
            if !self.busy { self.cycle_agent(!forward); }
            return false;
        }
        if key.code == KeyCode::Menu || key.code == KeyCode::F(10) && key.modifiers == KeyModifiers::SHIFT {
            let owner = match self.toolbar_selected {
                Some(ToolbarHover::Header(HeaderControl::Project(id))) => Some(id),
                _ => self.project_id,
            };
            if let Some(index) = self.projects.iter().position(|project| Some(project.id) == owner) {
                self.open_project_menu(index, None);
            }
            return false;
        }
        if key.modifiers == KeyModifiers::SHIFT {
            match key.code {
                KeyCode::Left => {
                    self.switch_project(false);
                    return false;
                }
                KeyCode::Right => {
                    self.switch_project(true);
                    return false;
                }
                _ => {}
            }
        }
        if key.modifiers.contains(KeyModifiers::ALT)
            && !key.modifiers.contains(KeyModifiers::CONTROL)
        {
            match key.code {
                KeyCode::Char('n' | 'N') => {
                    self.create_next_project();
                    return false;
                }
                KeyCode::Char('r' | 'R') => {
                    if !self.busy {
                        if let Some(id) = self.project_id {
                            self.begin_project_rename(id);
                        }
                    }
                    return false;
                }
                KeyCode::Char('h' | 'H') => {
                    if let Some(id) = self.project_id {
                        self.open_project_history(id);
                    }
                    return false;
                }
                KeyCode::Delete => {
                    if !self.busy {
                        if let Some(id) = self.project_id {
                            self.begin_project_delete(id);
                        }
                    }
                    return false;
                }
                _ => {}
            }
        }
        if self.graph_lane_key(key) { return false; }
        if !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            match key.code {
                KeyCode::Char('a' | 'A') => {
                    self.dispatch_toolbar(ToolbarHover::Agents);
                    return false;
                }
                KeyCode::Char('c' | 'C') => {
                    self.connection_toggle();
                    return false;
                }
                KeyCode::Char('e' | 'E') => {
                    self.dispatch_toolbar(ToolbarHover::Edit);
                    return false;
                }
                _ => {}
            }
            let source = self.board_reference();
            if self.connections.inspector_key(
                key.code,
                source.as_ref(),
                &self.work,
                &self.models,
                &self.hierarchy,
            ) {
                if self.connections.selected.is_some() {
                    self.hide_board_selection();
                }
                return false;
            }
        }
        if let Some(selected) = self.toolbar_selected {
            match key.code {
                KeyCode::Tab | KeyCode::BackTab => {
                    self.dashboard_step(key.code);
                    return false;
                }
                KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right => return false,
                KeyCode::Enter => {
                    if self.dashboard_stops().any(|(_, stop)| stop == DashboardStop::Toolbar(selected)) {
                        self.dispatch_toolbar(selected);
                    }
                    return false;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Char('b' | 'B')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.cycle_agent(
                    key.code == KeyCode::Char('B') || key.modifiers.contains(KeyModifiers::SHIFT),
                );
            }
            KeyCode::F(10) => {
                if let Some(index) = self
                    .selected_task()
                    .and_then(|selected| self.tasks.iter().position(|task| task.id == selected.id))
                {
                    self.toggle_checklist(index, true);
                }
            }
            KeyCode::PageDown | KeyCode::PageUp
                if key.modifiers.contains(KeyModifiers::ALT)
                    && self.dashboard_view == DashboardView::Kanban =>
            {
                if let Some(index) = self
                    .selected_task()
                    .and_then(|selected| self.tasks.iter().position(|task| task.id == selected.id))
                {
                    self.native_todos.scroll_by(
                        &self.tasks[index],
                        key.code == KeyCode::PageDown,
                        10,
                    );
                    self.hovered_task_id = None;
                }
            }
            KeyCode::Char('q' | 'Q') | KeyCode::Esc => return true,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return true,
            KeyCode::Char('v' | 'V')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let view = match self.dashboard_view {
                    DashboardView::Kanban => DashboardView::Dag,
                    DashboardView::Dag => DashboardView::Kanban,
                };
                self.set_dashboard_view(view);
            }
            KeyCode::Char('n' | 'N') => self.dispatch_toolbar(ToolbarHover::New),
            KeyCode::Char('e' | 'E') => self.dispatch_toolbar(ToolbarHover::Edit),
            KeyCode::Char('d' | 'D') => self.dispatch_toolbar(ToolbarHover::Duplicate),
            KeyCode::Char('o' | 'O') => self.dispatch_toolbar(ToolbarHover::ListMaker),
            KeyCode::Delete => self.dispatch_toolbar(ToolbarHover::Delete),
            KeyCode::Char('r' | 'R') => self.dispatch_toolbar(ToolbarHover::Refresh),
            KeyCode::Char(' ') => self.dispatch_toolbar(ToolbarHover::Play),
            KeyCode::Char('U' | 'u')
                if key.kind == KeyEventKind::Press
                    && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && (key.code == KeyCode::Char('U') || key.modifiers == KeyModifiers::SHIFT) =>
            {
                self.clean_completed();
            }
            KeyCode::Char('g' | 'G')
                if self.dashboard_view == DashboardView::Dag
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.toggle_dag_direction();
            }
            KeyCode::Char('0') if self.dashboard_view == DashboardView::Dag => {
                self.dag_zoom = view::DAG_DEFAULT_ZOOM;
                self.dag_pan_x = 0;
                self.dag_pan_y = 0;
                self.queue_dag_camera(DagCameraRequest::CenterSelected);
            }
            KeyCode::PageDown => {
                let step = self.inspector.body.height.max(1);
                self.detail_scroll = self.detail_scroll.saturating_add(step);
            }
            KeyCode::PageUp => {
                let step = self.inspector.body.height.max(1);
                self.detail_scroll = self.detail_scroll.saturating_sub(step);
            }
            KeyCode::Left | KeyCode::BackTab if self.dashboard_view == DashboardView::Dag => {
                self.move_dag_task(false);
            }
            KeyCode::Right | KeyCode::Tab if self.dashboard_view == DashboardView::Dag => {
                self.move_dag_task(true);
            }
            KeyCode::Up if self.dashboard_view == DashboardView::Dag => {
                self.move_dag_task_vertical(false);
            }
            KeyCode::Down if self.dashboard_view == DashboardView::Dag => {
                self.move_dag_task_vertical(true);
            }
            KeyCode::Down => self.move_task(true),
            KeyCode::Up => {
                let status = [Status::Todo, Status::Doing, Status::Done][self.column];
                let empty = !self
                    .tasks
                    .iter()
                    .any(|task| task.status == status && self.kanban_matches(task));
                if self.selected[self.column] == 0 || empty {
                    self.toolbar_selected = Some(ToolbarHover::New);
                } else {
                    self.move_task(false);
                }
            }
            KeyCode::Left | KeyCode::BackTab => {
                self.activate_board_selection();
                self.column = (self.column + 2) % 3;
                self.detail_scroll = 0;
                self.sync_selected_owner();
            }
            KeyCode::Right | KeyCode::Tab => {
                self.activate_board_selection();
                self.column = (self.column + 1) % 3;
                self.detail_scroll = 0;
                self.sync_selected_owner();
            }
            _ => {}
        }
        false
    }

    fn manual_refresh(&mut self) {
        if self.busy {
            return;
        }
        self.message.clear();
        if !self.screenshot_busy {
            self.screenshot_busy = true;
            self.send(Work::ScreenshotState);
        }
        self.refresh_project_membership();
        if self.project_id.is_some() && !self.playback_ready {
            self.busy = true;
            self.set_menu_hover(None);
            self.send(Work::Playback(false));
        }
        self.refresh();
        if self.confirmed_project_selected() && !self.models_loading {
            self.refresh_catalog();
        }
    }

    fn clipboard_key(&mut self, action: char) {
        if action == 'v' {
            match self.clipboard.paste() {
                Ok(text) => self.paste(&text),
                Err(error) => {
                    if let Some(form) = self.form.as_mut().filter(|form| !form.uncertain) {
                        form.error = error;
                    } else {
                        self.message = error;
                    }
                }
            }
            return;
        }
        let selected = self
            .form
            .as_ref()
            .and_then(|form| form.input(form.focus))
            .and_then(input::Input::selected_text);
        let Some(selected) = selected else {
            return;
        };
        if let Err(error) = self.clipboard.copy(&selected) {
            if let Some(form) = self.form.as_mut().filter(|form| !form.uncertain) {
                form.error = error;
            } else {
                self.message = error;
            }
            return;
        }
        if action == 'x' {
            if let Some(form) = self.form.as_mut() {
                let field = form.focus;
                if field == Field::WorkspaceGoals && !form.goals.as_ref().is_some_and(|g| g.editable()) {
                    return;
                }
                if let Some(input) = form.input_mut(field) {
                    input.delete_selection();
                    form.sync_images();
                    if !form.uncertain {
                        form.error.clear();
                    }
                    form.follow_focus = true;
                }
            }
        }
    }

    fn form_key(&mut self, key: KeyEvent) {
        if self.busy {
            return;
        }
        if let Some(goals) = self.form.as_mut().and_then(|f| f.goals.as_mut())
            && goals.completion.key(key, goals.project_id, goals.session, &self.work, &mut self.clipboard) { return; }
        if self
            .form
            .as_mut()
            .is_some_and(|form| !form.header_close && form.resize_input_key(key))
        {
            return;
        }
        if key.code == KeyCode::Esc {
            self.form = None;
            self.set_menu_hover(None);
            return;
        }
        if matches!(key.code, KeyCode::Char('s' | 'S'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            self.save();
            return;
        }
        let clipboard_action = match key.code {
            KeyCode::Char('\u{3}') => Some('c'),
            KeyCode::Char('\u{18}') => Some('x'),
            KeyCode::Char('\u{16}') => Some('v'),
            KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => Some('c'),
            KeyCode::Char('x' | 'X') if key.modifiers.contains(KeyModifiers::CONTROL) => Some('x'),
            KeyCode::Char('v' | 'V') if key.modifiers.contains(KeyModifiers::CONTROL) => Some('v'),
            _ => None,
        };
        if let Some(action) = clipboard_action {
            if self.form.as_ref().is_some_and(|form| {
                !matches!(form.stop(), form::FormStop::Close | form::FormStop::Resize(_))
            }) {
                self.clipboard_key(action);
            }
            return;
        }
        let form = self.form.as_mut().expect("form exists");
        let stop = form.stop();
        let width = self.geometry.description_width.max(1);
        if let form::FormStop::Field(field) = stop
            && matches!(key.code, KeyCode::Up | KeyCode::Down)
            && (key.modifiers == KeyModifiers::SHIFT
                || key.modifiers.is_empty() && form.editing && Form::multiline(field))
            && let Some(input) = form.input_mut(field)
            // A boundary arrow leaves the editor; it must not erase a range
            // selected there before moving focus to the next control.
            && (!key.modifiers.is_empty() || input.selection().is_none()
                || input.keeps_arrow(key, width, true))
            && input.move_vertical_selecting(key.code == KeyCode::Down, width, !key.modifiers.is_empty())
        {
            form.editing = true;
            form.follow_focus = true;
            return;
        }
        if key.modifiers.is_empty()
            && matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down)
            && !(form.editing && matches!(stop, form::FormStop::Field(_))
                && form.input(form.focus).is_some_and(|input| input.keeps_arrow(key, width, false)))
        {
            self.geometry.move_form_focus(form, key.code);
            return;
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            let back = key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
            self.geometry.move_form_focus(form, if back { KeyCode::BackTab } else { KeyCode::Tab });
            return;
        }
        if (key.code == KeyCode::Enter || key.code == KeyCode::Char(' ') && Form::is_action(form.focus))
            && !self.geometry.form_stops.iter().any(|&(target, _)| target == stop)
        {
            return;
        }
        if stop == form::FormStop::Close {
            if key.code == KeyCode::Enter {
                self.form = None;
                self.set_menu_hover(None);
            }
            return;
        }
        if let form::FormStop::Resize(field) = stop {
            if key.code == KeyCode::Enter {
                form.editing = !form.editing;
                form.follow_focus = true;
            } else if input::Input::expansion_key(key) {
                form.toggle_input_expansion(field);
            }
            return;
        }
        if input::Input::expansion_key(key) {
            form.toggle_input_expansion(form.focus);
            return;
        }
        if let Some(forward) = view::selector_adjustment(key)
            && form.enabled(form.focus)
            && form.input(form.focus).is_none()
            && !Form::is_action(form.focus)
            && !matches!(form.focus, Field::Mode | Field::Save | Field::Cancel)
        {
            form.change(form.focus, forward, &self.models);
            form.follow_focus = true;
            if form.is_list_maker() {
                self.orchestrate_usage_policy = form.usage_policy;
                self.orchestrate_preferences = form.task_type_preferences;
            }
            return;
        }
        match key.code {
            KeyCode::PageDown => {
                form.scroll = form.scroll.saturating_add(self.geometry.body.height.max(1));
                form.follow_focus = false;
            }
            KeyCode::PageUp => {
                form.scroll = form.scroll.saturating_sub(self.geometry.body.height.max(1));
                form.follow_focus = false;
            }
            KeyCode::Enter if form.focus == Field::Mode => {
                form.select_kind(form::FORM_TASK_KINDS[form.focus_component as usize]);
            }
            KeyCode::Enter if form.focus == Field::Save => {
                if form.enabled(Field::Save) {
                    self.save();
                }
            }
            KeyCode::Enter if form.focus == Field::Cancel => {
                self.form = None;
                self.set_menu_hover(None);
            }
            KeyCode::Enter | KeyCode::Char(' ') if Form::is_action(form.focus) => {
                form.action(form.focus);
            }
            KeyCode::Enter if !form.editing && form.input(form.focus).is_some() => {
                form.editing = true;
                form.follow_focus = true;
            }
            KeyCode::Enter if form.input(form.focus).is_some() && !Form::multiline(form.focus) => {
                self.geometry.move_form_focus(form, KeyCode::Tab);
            }
            _ => {
                let field = form.focus;
                if field == Field::WorkspaceGoals {
                    match key.code {
                        KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                            form.paste(c.encode_utf8(&mut [0; 4]));
                            return;
                        }
                        KeyCode::Enter => {
                            form.paste("\n");
                            return;
                        }
                        KeyCode::Backspace | KeyCode::Delete
                            if !form.goals.as_ref().is_some_and(|g| g.editable()) => return,
                        _ => {}
                    }
                }
                if let Some(input) = form.input_mut(field) {
                    let edits_text = matches!(
                        key.code,
                        KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete | KeyCode::Enter
                    ) && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                    if input.key(key, Form::maximum(field), Form::multiline(field)) {
                        form.editing = true;
                        if edits_text && !form.uncertain {
                            form.error.clear();
                        }
                        form.follow_focus = true;
                    }
                }
            }
        }
        if let Some(form) = self.form.as_mut() {
            form.sync_images();
        }
    }

    fn paste(&mut self, text: &str) {
        self.clear_button_press();
        if matches!(self.project_action, Some(ProjectAction::Goals { .. })) {
            if self.project_goals.completion.paste(text) { return; }
            if self.menu_focus == 0 { self.project_goals.insert(text); }
            return;
        }
        if self.roster.active {
            self.sync_roster_inventory();
            self.roster.paste(text, &self.managed_agents);
            return;
        }
        if self.todos.active {
            self.todos.paste(text);
            return;
        }
        if interventions::available(self) && self.interventions.modal() {
            self.interventions.paste(text);
            return;
        }
        if self.project_files.dialog.is_some() {
            return;
        }
        if self.inspector.modal() {
            return;
        }
        if self.project_action.is_some() {
            if self.busy || self.project_draft.submitted.is_some() {
                return;
            }
            match self.project_action {
                Some(ProjectAction::Rename { .. }) if self.menu_focus == 0 => {
                    self.project_draft.name.insert(text, 100, false)
                }
                _ => {}
            }
            return;
        }
        if self.connections.modal() && self.form.is_none() {
            self.connections.paste(text);
            return;
        }
        if self.busy {
            return;
        }
        if let Some(form) = self.form.as_mut() {
            if let Some(goals) = &mut form.goals && goals.completion.paste(text) { return; }
            form.paste(text);
        }
    }

    fn cancel_task_drag(&mut self) {
        if self.task_drag.take().is_some() {
            self.suppress_task_release = true;
            self.message = "Task drag cancelled.".into();
        }
    }
    fn cancel_board_capture(&mut self) {
        self.cancel_task_drag();
        let canvas = self.dag_drag.take().is_some();
        let input = self.dragging_input.take().is_some();
        self.suppress_task_release |= canvas || input;
    }

    fn drag_dag_camera(&mut self, mut drag: DagDrag, x: u16, y: u16) {
        let delta_x = i32::from(x) - drag.start_x;
        let delta_y = i32::from(y) - drag.start_y;
        if !drag.panning && delta_x.abs().max(delta_y.abs()) >= 2 {
            drag.panning = true;
            self.hovered_task_id = None;
            self.connections.clear_pointer_hover();
            self.set_menu_hover(None);
        }
        if drag.panning {
            // Preserve the unclamped origin when reversing at an edge.
            drag.start_pan_x -= delta_x;
            drag.start_pan_y -= delta_y;
            drag.start_x = i32::from(x);
            drag.start_y = i32::from(y);
            self.dag_pan_x = drag.start_pan_x
                .clamp(self.geometry.dag_min_pan_x, self.geometry.dag_max_pan_x);
            self.dag_pan_y = drag.start_pan_y
                .clamp(self.geometry.dag_min_pan_y, self.geometry.dag_max_pan_y);
        }
        self.dag_drag = Some(drag);
    }

    fn cancel_inspector_resize(&mut self) {
        if self.inspector.cancel_resize() {
            self.suppress_task_release = true;
        }
    }

    fn task_drop_target(&self, x: u16, y: u16) -> Option<(uuid::Uuid, bool)> {
        if self.geometry.dag_heading_at(x, y) {
            return None;
        }
        let hit = self.geometry.target(x, y);
        if matches!(hit, Some((Target::ChecklistToggle(_), _))) {
            return None;
        }
        let card = hit.as_ref().and_then(|(target, _)| self.task_id_for_target(target));
        if self.dashboard_view == DashboardView::Dag && view::contains(self.geometry.dag, x, y) {
            if (hit.is_some() && card.is_none()) || self.connections.route_hit_at(x, y) {
                return None;
            }
            // At fractional zoom an arrow can share a terminal cell with a
            // rounded card boundary. Keep that visible FIFO segment droppable.
            if let Some(task) = self
                .geometry
                .fifo_drop_hits
                .iter()
                .rev()
                .find(|(rect, _)| view::contains(*rect, x, y))
                .and_then(|(_, index)| self.tasks.get(*index))
                .filter(|task| task.native_source.is_none())
            {
                return Some((task.id, true));
            }
        }
        card.filter(|id| !self.native_task(*id))
            .map(|id| (id, false))
    }

    fn task_drop_status(&self, x: u16, y: u16) -> Option<Status> {
        if self
            .geometry
            .target(x, y)
            .and_then(|(target, _)| self.task_id_for_target(&target))
            .is_some_and(|id| self.native_task(id))
        {
            return None;
        }
        if self.dashboard_view != DashboardView::Kanban {
            return None;
        }
        self.geometry
            .columns
            .iter()
            .position(|rect| view::contains(*rect, x, y))
            .map(|column| [Status::Todo, Status::Doing, Status::Done][column])
    }

    /// A different Graph band owns the entire drop: an ineligible assignment
    /// must not fall through to FIFO insertion on a card underneath the pointer.
    fn cross_lane_assignment(
        &self, drag: &TaskDrag, x: u16, y: u16,
    ) -> Option<Result<(&herdr_trackr::types::ManagedAgent, Option<(usize, bool)>), &'static str>> {
        let source = drag.source_lane.as_ref()?;
        let Some(lane) = self.graph_drop_lane_at(x, y) else {
            return Some(Err("Drop inside an agent lane, not on a control."));
        };
        if lane == source {
            return None;
        }
        let KanbanAgent::Managed(agent_id) = lane else {
            return Some(Err("Drop on a named managed agent to reassign the task."));
        };
        if !self.geometry.dag_heading_at(x, y) {
            if !view::contains(view::rounded().inner(self.geometry.dag), x, y) {
                return Some(Err("Drop inside the new agent’s lane."));
            }
            if self.connections.route_hit_at(x, y) {
                return Some(Err("Drop on the agent lane, not a saved connection."));
            }
        }
        if self.geometry.target(x, y).is_some_and(|(target, _)| {
            matches!(target, Target::ChecklistToggle(_))
                || self.task_id_for_target(&target).is_none_or(|id| self.native_task(id))
        }) {
            return Some(Err("Drop on the agent lane, not a control or native observation."));
        }
        let task = self.tasks.iter().find(|task| task.id == drag.source)?;
        if task.agent_id == Some(*agent_id) {
            return Some(Err("The task already belongs to this agent."));
        }
        if task.native_source.is_some()
            || !matches!(task.task_kind, TaskKind::Standard | TaskKind::AgenticLoop)
        {
            return Some(Err("Only managed agent tasks can change owners."));
        }
        if task.status == Status::Doing || task.execution_state == ExecutionState::Running
            || self.queue.active_task_ids.contains(&task.id)
        {
            return Some(Err("Active tasks cannot change owners."));
        }
        let agent = self.managed_agents.iter().find(|agent| {
            agent.id == *agent_id && agent.project_id == task.project_id
                && Some(agent.project_id) == self.project_id
        }).filter(|_| self.confirmed_project_selected() && !self.project_loading && self.project_watch_error.is_none());
        Some(agent.ok_or("That agent is unavailable. Refresh before moving the task.")
            .and_then(|agent| {
                self.task_graph.lane_slot(&self.geometry, &self.tasks, agent, x, y)
                    .map(|slot| (agent, slot))
            }))
    }

    fn task_drag_mouse(&mut self, mouse: MouseEvent) -> bool {
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            self.cancel_task_drag();
            self.suppress_task_release = false;
            return false;
        }
        let Some(mut drag) = self.task_drag.take() else {
            if mouse.kind == MouseEventKind::Drag(MouseButton::Left)
                && self.dag_drag.is_none()
                && self.reject_native_selection()
            {
                return true;
            }
            return false;
        };
        let valid = !self.busy
            && drag.layout_stamp.as_ref().is_none_or(|pressed|
                self.task_graph.layout_stamp.as_ref().is_some_and(|current| std::sync::Arc::ptr_eq(pressed, current)))
            && !self.project_loading
            && !self.drag_snapshot_stale
            && !self.interventions.modal()
            && !self.connections.picking
            && !self.connections.modal()
            && self.form.is_none()
            && self.deleting.is_none()
            && self.project_action.is_none()
            && self.project_id == drag.project_id
            && self.ordering_version == drag.expected_version
            && self.tasks.iter().any(|task| {
                task.id == drag.source
                    && task.native_source.is_none()
                    && task.status == drag.source_status
                    && task.agent_id == drag.expected_agent_id
            })
            && drag
                .task_ids
                .iter()
                .copied()
                .eq(self.tasks.iter().map(|task| task.id));
        if !valid || !mouse.modifiers.is_empty() {
            self.suppress_task_release = mouse.kind != MouseEventKind::Up(MouseButton::Left);
            if self.native_task(drag.source) {
                self.explain_native_read_only();
            } else {
                self.message = "Task drag cancelled.".into();
            }
            return true;
        }
        match mouse.kind {
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                drag.pointer = (mouse.column, mouse.row);
                drag.moved |= mouse
                    .column
                    .abs_diff(drag.start.0)
                    .max(mouse.row.abs_diff(drag.start.1))
                    >= 2;
                let drop = self.task_drop_target(mouse.column, mouse.row);
                drag.target = drop.map(|(id, _)| id);
                drag.before_target = drop.is_some_and(|(_, before)| before);
                drag.destination_status = self
                    .task_drop_status(mouse.column, mouse.row)
                    .filter(|status| *status != drag.source_status);
                drag.moved |= drag.pointer != drag.start && drag.target.is_some_and(|target| target != drag.source);
                if drag.moved
                    && let Some(assignment) = self.cross_lane_assignment(&drag, mouse.column, mouse.row)
                {
                    let release = mouse.kind == MouseEventKind::Up(MouseButton::Left);
                    let mut write = None;
                    self.message = match assignment {
                        Ok((agent, slot)) if release => {
                            let from = drag.task_ids.iter().position(|id| *id == drag.source).unwrap();
                            place_in_lane(&mut drag.task_ids, &self.tasks, from, slot);
                            write = Some(Work::Reorder(ReorderTasks {
                                expected_version: drag.expected_version,
                                task_ids: std::mem::take(&mut drag.task_ids),
                                lane_move: Some(herdr_trackr::types::TaskLaneMove {
                                    task_id: drag.source, expected_agent_id: drag.expected_agent_id,
                                    agent_id: agent.id, model: agent.model.clone(),
                                }),
                            }));
                            format!("Assigning task to {}…", agent.name)
                        }
                        Ok((agent, slot)) => {
                            let position = slot.map_or_else(|| "empty lane".into(), |(index, before)| {
                                format!("{} task {}", if before { "before" } else { "after" }, self.task_number(index))
                            });
                            format!("Release to assign to {} ({}) · {} · Esc cancels", agent.name, agent.model, position)
                        }
                        Err(reason) => reason.into(),
                    };
                    self.hovered_task_id = None;
                    if let Some(work) = write {
                        self.busy = true;
                        self.send(work);
                    }
                    if !release {
                        drag.target = None;
                        self.task_drag = Some(drag);
                    }
                    return true;
                }
                if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                    if drag.moved {
                        if self
                            .geometry
                            .target(mouse.column, mouse.row)
                            .and_then(|(target, _)| self.task_id_for_target(&target))
                            .is_some_and(|id| self.native_task(id))
                        {
                            self.explain_native_read_only();
                            return true;
                        }
                        if let Some(status) = drag.destination_status {
                            self.busy = true;
                            self.drag_snapshot_stale = true;
                            self.message = "Saving task status…".into();
                            self.send(Work::SetStatus(drag.source, status));
                        } else if let Some(task_ids) = drag.target.and_then(|target| {
                            insertion_order(&self.tasks, drag.source, target, drag.before_target)
                        }) {
                            self.busy = true;
                            self.message = "Saving task order…".into();
                            self.send(Work::Reorder(ReorderTasks {
                                expected_version: drag.expected_version,
                                task_ids,
                                lane_move: None,
                            }));
                        } else {
                            self.message = "Task order unchanged.".into();
                        }
                    }
                    if !drag.moved && self.dashboard_view == DashboardView::Dag {
                        if let Some((phase, item)) = drag.clicked_todo {
                            self.native_todos.focus = Some((drag.source, phase, item));
                            self.inspector.show_details();
                        } else {
                            self.queue_dag_camera(DagCameraRequest::RevealSelected);
                        }
                    }
                } else {
                    if drag.moved {
                        self.hovered_task_id = drag.target;
                        self.message = if let Some(status) = drag.destination_status {
                            match status {
                                Status::Doing if self.tasks.iter().any(|task| task.id == drag.source && !task.trigger_mode.fifo_entry()) => "Only a selected Connection can start this task. You cannot move it to Doing · Esc cancels".into(),
                                Status::Doing => "Doing: start this task and cancel any conflicting task, placing it next in To do · Esc cancels".into(),
                                Status::Todo => "Drop in To do to change status and cancel active work on this task · Esc cancels".into(),
                                Status::Done => "Drop in Done to change status and cancel active work on this task · Esc cancels".into(),
                            }
                        } else {
                            match drag.target.and_then(|id| {
                                self.tasks.iter().position(|task| task.id == id)
                            }) {
                            Some(index) => format!(
                                "Release to insert {} task {} · native tasks stay in place · Esc cancels",
                                if drag.before_target { "before" } else { "after" },
                                self.task_number(index)
                            ),
                            None if self.dashboard_view == DashboardView::Kanban => "Drop on a managed task to reorder or in another column to change status · native tasks stay in place · Esc cancels".into(),
                            None => "Drop in another managed agent’s lane to reassign, or on a task or FIFO arrow in this lane to reorder · Esc cancels".into(),
                        }
                        };
                    }
                    self.task_drag = Some(drag);
                }
                true
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self.dashboard_view == DashboardView::Dag =>
            {
                drag.pointer = (mouse.column, mouse.row);
                drag.target = None;
                self.task_drag = Some(drag);
                false
            }
            MouseEventKind::Moved => {
                drag.pointer = (mouse.column, mouse.row);
                self.task_drag = Some(drag);
                true
            }
            _ => {
                self.suppress_task_release = true;
                self.message = "Task drag cancelled.".into();
                false
            }
        }
    }

    fn project_mouse(&mut self, mouse: MouseEvent) -> bool {
        let hit = self.geometry.target(mouse.column, mouse.row);
        if mouse.kind == MouseEventKind::Down(MouseButton::Right) {
            if let Some((Target::Project(index), _)) = hit {
                self.open_project_menu(index, Some((mouse.column, mouse.row)));
                return true;
            }
            if self.project_action.is_some() {
                self.project_action = None;
                self.set_menu_hover(None);
                return true;
            }
            return false;
        }
        if self.project_action.is_none() {
            return false;
        }
        if mouse.kind == MouseEventKind::Moved {
            let hovered = hit.and_then(|(target, _)| match target {
                Target::ProjectRename | Target::ProjectRenameSave => Some(MenuHover::ProjectRename),
                Target::ProjectDelete => Some(MenuHover::ProjectDelete),
                Target::ProjectGoals => Some(MenuHover::ProjectGoals),
                Target::ProjectConfirmDelete => Some(MenuHover::ProjectConfirmDelete),
                Target::ProjectCancel => Some(MenuHover::ProjectCancel),
                _ => None,
            });
            self.set_menu_hover(hovered);
            return true;
        }
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return true;
        }
        if let Some((Target::Project(index), _)) = hit {
            self.select_project(index);
            return true;
        }
        if self.busy {
            return true;
        }
        match hit {
            Some((Target::ProjectRename, _)) => {
                if let Some(ProjectAction::Menu { id, .. }) = self.project_action {
                    self.begin_project_rename(id);
                    if self.project_action == Some(ProjectAction::Rename { id }) {
                        self.project_context_origin = Some((mouse.column, mouse.row));
                    }
                }
            }
            Some((Target::ProjectGoals, _)) => {
                if let Some(ProjectAction::Menu { id, .. }) = self.project_action {
                    self.begin_project_goals(id);
                }
            }
            Some((Target::ProjectDelete, _)) => {
                if let Some(ProjectAction::Menu { id, .. }) = self.project_action {
                    self.begin_project_delete(id);
                    if self.project_action == Some(ProjectAction::Delete { id }) {
                        self.project_context_origin = Some((mouse.column, mouse.row));
                    }
                }
            }
            Some((Target::ProjectNameInput { lines, left, content }, _)) => {
                self.menu_focus = 0;
                self.project_draft.name.place_cursor(
                    &lines,
                    0,
                    left + usize::from(mouse.column.saturating_sub(content.x)),
                );
            }
            Some((Target::ProjectRenameSave, _)) => {
                if let Some(ProjectAction::Rename { id }) = self.project_action {
                    self.submit_project_rename(id);
                }
            }
            Some((Target::ProjectConfirmDelete, _)) => {
                if let Some(ProjectAction::Delete { id }) = self.project_action {
                    self.confirm_project_delete(id);
                }
            }
            Some((Target::ProjectCancel, _)) => {
                self.project_action = None;
                self.set_menu_hover(None);
            }
            Some((Target::Project(index), _)) => self.select_project(index),
            Some((Target::ProjectCreate, _)) => self.create_next_project(),
            Some((Target::ProjectPopup, _)) => {}
            _ => {
                self.project_action = None;
                self.set_menu_hover(None);
            }
        }
        true
    }

    fn mouse(&mut self, mouse: MouseEvent) {
        if mouse.kind == MouseEventKind::Moved {
            self.hover_pointer = Some(ratatui::layout::Position::new(mouse.column, mouse.row));
        }
        self.clear_button_press();
        if let Some(ProjectAction::Goals { id, session }) = self.project_action {
            self.project_goals_mouse(id, session, mouse);
            return;
        }
        if self.suppress_task_release {
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => self.suppress_task_release = false,
                MouseEventKind::Up(MouseButton::Left) => {
                    self.suppress_task_release = false;
                    return;
                }
                MouseEventKind::Drag(MouseButton::Left) => return,
                _ => {}
            }
        }
        self.cancel_inactive_input_resizes();
        if !self.busy
            && self
                .form
                .as_mut()
                .is_some_and(|form| form.resize_input_mouse(mouse))
        {
            self.dragging_input = None;
            return;
        }
        if self.inspector.resizing() {
            if self.roster.active
                || self.todos.active
                || self.interventions.modal()
                || self.project_files.dialog.is_some()
                || self.inspector.modal()
                || self.task_drag.is_some()
                || self.dag_drag.is_some()
                || self.dragging_input.is_some()
                || self.connections.modal()
                || self.project_action.is_some()
                || self.form.is_some()
                || self.deleting.is_some()
            {
                self.cancel_inspector_resize();
            } else {
                // A captured divider owns every position, even over native tasks
                // or usage/footer controls, until release. Generic task rejection
                // must never swallow a resize after its initial press.
                inspector::mouse(self, mouse);
                return;
            }
        }
        if self.roster.active {
            self.sync_roster_inventory();
            self.roster.project_playback_available = self.project_playback_restriction().is_none();
            if self.roster.context_mouse(mouse, &self.managed_agents, &mut self.clipboard) { return; }
            self.roster
                .mouse(mouse, &self.managed_agents, &self.models, &self.work);
            if let Some(owner) = self.roster.take_pick() {
                self.pick_owner(owner);
            }
            if self.roster.take_project_playback() {
                self.play();
                self.roster
                    .feedback(if self.busy { "" } else { &self.message });
            }
            return;
        }
        if self.todos.active {
            self.todos.mouse(mouse, &self.work);
            return;
        }
        if interventions::available(self) {
            if self.interventions.mouse(mouse, &self.work) {
                self.apply_goals_choice();
                return;
            }
        }
        if self.project_files.dialog.is_some() {
            self.project_files_mouse(mouse);
            return;
        }
        if self.inspector.modal() {
            inspector::mouse(self, mouse);
            return;
        }
        if !self.busy && let Some(goals) = self.form.as_mut().and_then(|f| f.goals.as_mut())
            && goals.completion.mouse(mouse, &self.geometry.hits, goals.project_id, goals.session, &self.work) { return; }
        if self.connections.modal() && self.form.is_none() {
            self.connections
                .mouse(mouse, &self.work, &self.models, &self.hierarchy);
            return;
        }
        if self.task_drag_mouse(mouse) {
            return;
        }
        if self.project_mouse(mouse) {
            return;
        }
        // A captured pan owns motion and release even when it crosses chrome.
        if let Some(drag) = self.dag_drag {
            match mouse.kind {
                MouseEventKind::Up(MouseButton::Left) => {
                    self.dag_drag = None;
                    return;
                }
                MouseEventKind::Drag(MouseButton::Left) => {
                    if !mouse.modifiers.contains(KeyModifiers::SHIFT) {
                        self.drag_dag_camera(drag, mouse.column, mouse.row);
                    }
                    return;
                }
                _ => {}
            }
        }
        if self.form.is_none() && self.deleting.is_none() {
            if self.graph_lane_mouse(mouse) { return; }
            if self.usage_display.mouse(mouse) && mouse.kind != MouseEventKind::Moved {
                return;
            }
            if view::contains(self.geometry.project_tabs, mouse.column, mouse.row)
                && matches!(
                    mouse.kind,
                    MouseEventKind::ScrollUp
                        | MouseEventKind::ScrollDown
                        | MouseEventKind::ScrollLeft
                        | MouseEventKind::ScrollRight
                )
            {
                self.project_tab_scroll.wheel(
                    matches!(
                        mouse.kind,
                        MouseEventKind::ScrollDown | MouseEventKind::ScrollRight
                    ),
                    Instant::now(),
                    self.project_tabs_scene.enabled,
                );
                self.set_menu_hover(None);
                return;
            }
            if inspector::mouse(self, mouse) {
                return;
            }
            if self.geometry.dag_heading_at(mouse.column, mouse.row)
                && matches!(mouse.kind, MouseEventKind::Moved | MouseEventKind::Down(_))
            {
                self.hovered_task_id = None;
                self.connections.hovered = None;
                self.connections.hovered_route = None;
                self.set_menu_hover(None);
                return;
            }
            let target = self
                .geometry
                .target(mouse.column, mouse.row)
                .map(|(target, _)| target);
            if matches!(target, Some(Target::CleanCompleted)) {
                self.hovered_task_id = None;
                self.connections.hovered = None;
                self.connections.hovered_route = None;
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) && self.cleanup_available() {
                    self.focus_toolbar(ToolbarHover::Cleanup);
                    self.pressed_button = Some(MenuHover::CleanCompleted);
                    self.clean_completed();
                } else if mouse.kind == MouseEventKind::Moved {
                    self.set_menu_hover(self.cleanup_available().then_some(MenuHover::CleanCompleted));
                }
                return;
            }
            let reference = target.as_ref()
                .and_then(|target| self.task_id_for_target(target))
                .map(connection::task_ref);
            if mouse.kind == MouseEventKind::Moved {
                self.connections.hover_routes(mouse.column, mouse.row);
                self.connections.hovered = reference.clone();
            }
            if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                if let Some(Target::ChecklistToggle(index)) = target.as_ref()
                {
                    if !self.connections.picking {
                        if let Some(task) = self.tasks.get(*index) { self.focus_toolbar(ToolbarHover::Checklist(task.id)); }
                        self.toggle_checklist(*index, false);
                    }
                    return;
                }
                match target.as_ref() {
                    Some(Target::Project(index)) => {
                        if let Some(project) = self.projects.get(*index) {
                            self.dispatch_toolbar(ToolbarHover::Header(HeaderControl::Project(project.id)));
                        }
                        return;
                    }
                    Some(Target::ProjectCreate) => {
                        let control = ToolbarHover::Header(HeaderControl::CreateProject);
                        if self.toolbar_available(control) { self.focus_toolbar(control); self.dispatch_toolbar(control); }
                        return;
                    }
                    Some(Target::KanbanAgent | Target::KanbanAgentPrev) => {
                        if self.connections.picking || !self.busy {
                            let backward = matches!(target, Some(Target::KanbanAgentPrev));
                            let control = ToolbarHover::Owner(if backward { -1 } else { 1 });
                            // Picking keeps Enter bound to the endpoint, not the owner arrow.
                            if !self.connections.picking {
                                self.focus_toolbar(control);
                            }
                            self.pressed_button = Some(MenuHover::Toolbar(control));
                            self.cycle_agent(backward);
                        }
                        self.connections.hovered = self.board_reference();
                        return;
                    }
                    _ => {}
                }
                if matches!(target, Some(Target::Connect)) {
                    self.pressed_button = self.toolbar_available(ToolbarHover::Connect)
                        .then_some(MenuHover::Toolbar(ToolbarHover::Connect));
                    self.connection_toggle();
                    return;
                }
                if self.connections.picking {
                    if let Some(reference) = reference {
                        // Picking must commit the same board selection that Enter reads.
                        if let Some(id) = reference["task_id"]
                            .as_str()
                            .and_then(|id| uuid::Uuid::parse_str(id).ok())
                        {
                            self.select_task_in_view(id, self.dashboard_view);
                        }
                        self.connections
                            .pick(reference, &self.models, &self.hierarchy);
                        return;
                    }
                    if !matches!(target, None) {
                        return;
                    }
                } else {
                    if self
                        .connections
                        .mouse(mouse, &self.work, &self.models, &self.hierarchy)
                    {
                        if self.connections.selected.is_some() {
                            self.hide_board_selection();
                        }
                        return;
                    }
                    if self.connections.select_portal_at(mouse.column, mouse.row) {
                        self.hide_board_selection();
                        self.detail_scroll = 0;
                        return;
                    }
                    if let Some((_, id)) = self
                        .connections
                        .arrow_hits
                        .iter()
                        .rev()
                        .find(|(r, _)| view::contains(*r, mouse.column, mouse.row))
                    {
                        let action = connection::Action::Select(id.clone());
                        self.connections
                            .action(action, &self.work, &self.models, &self.hierarchy);
                        self.hide_board_selection();
                        self.detail_scroll = 0;
                        return;
                    }
                    if reference.is_some() {
                        self.activate_board_selection();
                    }
                    if reference.is_none()
                        && target.is_none()
                        && (view::contains(self.geometry.dag, mouse.column, mouse.row)
                            || self
                                .geometry
                                .columns
                                .iter()
                                .any(|rect| view::contains(*rect, mouse.column, mouse.row)))
                    {
                        self.connections.clear_selection();
                        self.hide_board_selection();
                    }
                }
            }
        }
        if mouse.kind == MouseEventKind::Moved {
            let target = self.geometry.target(mouse.column, mouse.row);
            self.hovered_task_id = if self.dag_drag.is_some_and(|drag| drag.panning)
                || matches!(target.as_ref(), Some((Target::ChecklistToggle(_), _)))
            {
                None
            } else {
                target
                    .as_ref()
                    .and_then(|(target, _)| self.task_id_for_target(target))
            };
            if let Some(control) = target
                .as_ref()
                .and_then(|(target, _)| view::toolbar_control(target))
            {
                self.set_menu_hover(
                    (self.toolbar_available(control)
                        || control == ToolbarHover::Play
                            && self
                                .playback_blocked_reason(self.queue.playing)
                                .is_some())
                    .then_some(MenuHover::Toolbar(control)),
                );
                return;
            }
            let hovered = target.and_then(|(target, _)| {
                if self.busy && !matches!(target, Target::Project(_) | Target::KanbanAgent) {
                    return None;
                }
                match target {
                    Target::KanbanTab => Some(MenuHover::Dashboard(DashboardView::Kanban)),
                    Target::DagTab => Some(MenuHover::Dashboard(DashboardView::Dag)),
                    Target::DagDirection => Some(MenuHover::DagDirection),
                    Target::UserPresence(mode) => Some(MenuHover::UserPresence(mode)),
                    Target::Project(index) => Some(MenuHover::Project(index)),
                    Target::ProjectCreate => Some(MenuHover::ProjectCreate),
                    Target::ProjectSave => Some(MenuHover::ProjectSave),
                    Target::ProjectLoad => Some(MenuHover::ProjectLoad),
                    Target::Window(action) => Some(MenuHover::Window(action)),
                    Target::ChecklistToggle(index) => Some(MenuHover::Checklist(index)),
                    Target::TaskKind(kind) if self.form.is_some() => {
                        Some(MenuHover::TaskKind(kind))
                    }
                    Target::Field(field)
                        if self
                            .form
                            .as_ref()
                            .is_some_and(|form| form.input(field).is_none()) =>
                    {
                        Some(MenuHover::Selector(field))
                    }
                    Target::Arrow(field, forward) if self.form.is_some() => {
                        Some(MenuHover::Arrow(field, forward))
                    }
                    Target::Save
                        if self
                            .form
                            .as_ref()
                            .is_some_and(|form| !form.uncertain && form.validation().is_none()) =>
                    {
                        Some(MenuHover::Save)
                    }
                    Target::Cancel if self.form.is_some() => Some(MenuHover::Cancel),
                    Target::ConfirmDelete if self.deleting.is_some() => {
                        Some(MenuHover::ConfirmDelete)
                    }
                    Target::CancelDelete if self.deleting.is_some() => {
                        Some(MenuHover::CancelDelete)
                    }
                    _ => None,
                }
            });
            self.set_menu_hover(hovered);
            return;
        }
        if mouse.modifiers.contains(KeyModifiers::SHIFT) {
            return;
        }
        match mouse.kind {
            MouseEventKind::Up(MouseButton::Left) => {
                if self.dragging_input.take().is_some() {
                    self.dag_drag = None;
                    return;
                }
                self.dag_drag = None;
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(dragging) = self.dragging_input {
                    let Some((
                        Target::Input {
                            field,
                            lines,
                            first_row,
                            left,
                        },
                        rect,
                    )) = self.geometry.target(mouse.column, mouse.row)
                    else {
                        return;
                    };
                    if field != dragging {
                        return;
                    }
                    if let Some(form) = self.form.as_mut() {
                        form.focus = field;
                        form.follow_focus = true;
                        if let Some(input) = form.input_mut(field) {
                            input.place_cursor_selecting(
                                &lines,
                                first_row + (mouse.row - rect.y) as usize,
                                left + (mouse.column - rect.x) as usize,
                                true,
                            );
                        }
                    }
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let down = mouse.kind == MouseEventKind::ScrollDown;
                if self.form.is_none()
                    && self.dashboard_view == DashboardView::Kanban
                    && let Some((Target::ChecklistBody(index), _)) =
                        self.geometry.target(mouse.column, mouse.row)
                {
                    if let Some(task) = self.tasks.get(index) {
                        self.native_todos.scroll_by(task, down, 3);
                        self.hovered_task_id = None;
                    }
                    return;
                }
                if let Some(form) = self.form.as_mut() {
                    form.scroll = if down {
                        form.scroll.saturating_add(3)
                    } else {
                        form.scroll.saturating_sub(3)
                    };
                    form.follow_focus = false;
                } else if view::contains(self.geometry.details, mouse.column, mouse.row) {
                    let step = self.inspector.body.height.clamp(1, 3);
                    self.detail_scroll = if down {
                        self.detail_scroll.saturating_add(step)
                    } else {
                        self.detail_scroll.saturating_sub(step)
                    };
                } else if self.dashboard_view == DashboardView::Dag {
                    if view::contains(self.geometry.dag, mouse.column, mouse.row) {
                        if self.connections.scene.enabled && self.dag_wheel_requests_zoom(down) {
                            let old_zoom = self.dag_zoom;
                            let zoom = if down {
                                old_zoom.saturating_sub(1)
                            } else {
                                old_zoom.saturating_add(1).min(view::DAG_ZOOM_LEVELS - 1)
                            };
                            if zoom != old_zoom {
                                self.dag_zoom = zoom;
                                self.queue_dag_camera(DagCameraRequest::ZoomAt {
                                    screen_x: mouse.column,
                                    screen_y: mouse.row,
                                    old_zoom,
                                });
                            }
                        }
                        self.toolbar_selected = None;
                        self.set_menu_hover(None);
                    }
                } else {
                    if let Some(column) = self
                        .geometry
                        .columns
                        .iter()
                        .position(|rect| view::contains(*rect, mouse.column, mouse.row))
                    {
                        self.column = column;
                    }
                    self.move_task(down);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.dragging_input = None;
                self.dag_drag = None;
                let hit = self.geometry.target(mouse.column, mouse.row);
                if let Some(form) = &mut self.form {
                    form.cancel_input_resize();
                }
                if self.form.is_none() && self.deleting.is_none() {
                    if let Some(id) = hit
                        .as_ref()
                        .and_then(|(target, _)| self.task_id_for_target(target))
                    {
                        let hover_placement = self
                            .hovered_task_id
                            .and_then(|id| self.task_hover_placement(id));
                        self.select_task_in_view(id, self.dashboard_view);
                        self.detail_scroll = 0;
                        self.toolbar_selected = None;
                        self.set_menu_hover(None);
                        self.reconcile_task_interaction(hover_placement);
                        let can_drag = !self.busy && !self.project_loading && !self.drag_snapshot_stale
                            && !self.connections.picking && mouse.modifiers.is_empty();
                        let clicked_todo = if let Some((Target::TodoChild { phase, item, .. }, _)) = &hit {
                            if !can_drag || self.native_task(id) {
                                self.native_todos.focus = Some((id, *phase, *item));
                                self.inspector.show_details();
                                return;
                            }
                            Some((*phase, *item))
                        } else { None };
                        self.native_todos.focus = None;
                        if matches!(hit, Some((Target::ChecklistBody(_), _))) {
                            return;
                        }
                        if matches!(hit, Some((Target::DagCondition(_), _))) {
                            self.inspector.show_details();
                            return;
                        }
                        if self.native_task(id) {
                            self.message = NATIVE_READ_ONLY.into();
                            return;
                        }
                        if can_drag {
                            let task = self.tasks.iter().find(|task| task.id == id).unwrap();
                            let (_, rect) = hit.as_ref().unwrap();
                            let (origin, scale) = match hit.as_ref().map(|(target, _)| target) {
                                Some(Target::DagTask(index) | Target::TodoChild { task: index, .. }) =>
                                    self.geometry.dag_root_origin(*index),
                                _ => None,
                            }
                            .unwrap_or(((f64::from(rect.x), f64::from(rect.y)), 1.0));
                            self.task_drag = Some(TaskDrag {
                                source: id,
                                target: Some(id),
                                before_target: false,
                                source_status: task.status,
                                source_lane: if self.dashboard_view == DashboardView::Dag {
                                    self.graph_drop_lane_at(mouse.column, mouse.row).cloned()
                                } else {
                                    None
                                },
                                destination_status: None,
                                expected_agent_id: task.agent_id,
                                clicked_todo,
                                layout_stamp: if self.dashboard_view == DashboardView::Dag {
                                    self.task_graph.layout_stamp.clone()
                                } else { None },
                                task_ids: self.tasks.iter().map(|task| task.id).collect(),
                                expected_version: self.ordering_version,
                                project_id: self.project_id,
                                start: (mouse.column, mouse.row),
                                pointer: (mouse.column, mouse.row),
                                grab: (
                                    (f64::from(mouse.column) - origin.0) / scale,
                                    (f64::from(mouse.row) - origin.1) / scale,
                                ),
                                moved: false,
                            });
                        }
                        return;
                    }
                }
                if self.dashboard_view == DashboardView::Dag
                    && view::contains(self.geometry.dag, mouse.column, mouse.row)
                    && hit.is_none()
                {
                    self.dag_drag = Some(DagDrag {
                        start_x: i32::from(mouse.column),
                        start_y: i32::from(mouse.row),
                        start_pan_x: self.dag_pan_x,
                        start_pan_y: self.dag_pan_y,
                        panning: false,
                    });
                    self.toolbar_selected = None;
                    self.set_menu_hover(None);
                    self.dag_zoom_wheel = None;
                    return;
                }
                let Some((target, rect)) = hit else {
                    if self.dashboard_view == DashboardView::Kanban {
                        if let Some(column) = self
                            .geometry
                            .columns
                            .iter()
                            .position(|rect| view::contains(*rect, mouse.column, mouse.row))
                        {
                            self.column = column;
                            self.sync_selected_owner();
                            self.detail_scroll = 0;
                            self.toolbar_selected = None;
                            self.set_menu_hover(None);
                        }
                    }
                    return;
                };
                if let Some(header) = HeaderControl::for_target(&target) {
                    let control = ToolbarHover::Header(header);
                    if self.toolbar_available(control) {
                        self.focus_toolbar(control);
                        self.pressed_button = match header {
                            HeaderControl::Save => Some(MenuHover::ProjectSave),
                            HeaderControl::Presence(mode) => Some(MenuHover::UserPresence(mode)),
                            _ => None,
                        };
                        self.dispatch_toolbar(control);
                    }
                    return;
                }
                if let Some(control) = view::toolbar_control(&target) {
                    if self.toolbar_available(control) {
                        self.focus_toolbar(control);
                        self.pressed_button = Some(MenuHover::Toolbar(control));
                    }
                    if !matches!(target, Target::KanbanAgentFocus) {
                        self.dispatch_toolbar(control);
                    }
                    return;
                }
                match target {
                    Target::Project(index) => self.select_project(index),
                    Target::ProjectCreate => self.create_next_project(),
                    Target::Window(action) => {
                        let control = ToolbarHover::Header(HeaderControl::Window(action));
                        self.focus_toolbar(control);
                        self.dispatch_toolbar(control);
                    }
                    Target::ProjectPopup
                    | Target::ProjectRename
                    | Target::ProjectDelete
                    | Target::ProjectGoals
                    | Target::ProjectGoalsInput { .. }
                    | Target::ProjectGoalsRail { .. }
                    | Target::ProjectGoalsSave
                    | Target::Completion(_)
                    | Target::ProjectFile(_)
                    | Target::ProjectFileOpen
                    | Target::ProjectFileCancel
                    | Target::ProjectFilePage(_)
                    | Target::ProjectNameInput { .. }
                    | Target::ProjectRenameSave
                    | Target::ProjectConfirmDelete
                    | Target::ProjectCancel => {}
                    Target::Task(column, row) => {
                        self.activate_board_selection();
                        let hover_placement = self
                            .hovered_task_id
                            .and_then(|id| self.task_hover_placement(id));
                        self.column = column;
                        self.selected[column] = row;
                        self.sync_selected_owner();
                        self.detail_scroll = 0;
                        self.toolbar_selected = None;
                        self.set_menu_hover(None);
                        self.reconcile_task_interaction(hover_placement);
                    }
                    Target::DagDirection if self.toolbar_available(ToolbarHover::Rotate) => {
                        self.focus_toolbar(ToolbarHover::Rotate);
                        self.pressed_button = Some(MenuHover::DagDirection);
                        self.toggle_dag_direction();
                    }
                    Target::DagTask(_)
                    | Target::DagCondition(_)
                    | Target::DagZoom
                    | Target::TodoChild { .. } => {}
                    Target::TaskKind(kind) if !self.busy => {
                        if let Some(form) = self.form.as_mut() {
                            form.select_kind(kind);
                        }
                    }
                    Target::Save if !self.busy => {
                        if let Some(form) = &mut self.form && !form.uncertain {
                            // A click and Ctrl+S both reveal the first unmet requirement.
                            form.enter_field(Field::Save);
                            self.save();
                        }
                    }
                    Target::Cancel if !self.busy => {
                        self.form = None;
                        self.set_menu_hover(None);
                    }
                    Target::ConfirmDelete if !self.busy => {
                        self.menu_focus = 0;
                        self.delete();
                    }
                    Target::CancelDelete if !self.busy => {
                        self.deleting = None;
                        self.set_menu_hover(None);
                    }
                    Target::Field(field) if !self.busy => {
                        if let Some(form) = self.form.as_mut() {
                            form.focus_control(field, 0);
                            form.editing = form.input(field).is_some();
                            if Form::is_action(field) {
                                form.pressed_component = Some((field, 0));
                                form.action(field);
                            }
                        }
                    }
                    Target::Arrow(field, forward) if !self.busy => {
                        if let Some(form) = self.form.as_mut() {
                            let component = if forward { 1 } else { -1 };
                            form.enter_field(field);
                            form.pressed_component = Some((field, component));
                            form.change(field, forward, &self.models);
                            if form.is_list_maker() {
                                self.orchestrate_usage_policy = form.usage_policy;
                                self.orchestrate_preferences = form.task_type_preferences;
                            }
                        }
                    }
                    Target::ResizeInput(field) if !self.busy && mouse.modifiers.is_empty() => {
                        if let Some(form) = self.form.as_mut() {
                            form.focus_control(field, 0);
                            form.editing = true;
                            if let Some(input) = form.input_mut(field) {
                                input.begin_resize(mouse.row);
                            }
                        }
                    }
                    Target::Input {
                        field,
                        lines,
                        first_row,
                        left,
                    } if !self.busy => {
                        self.dragging_input = Some(field);
                        if let Some(form) = self.form.as_mut() {
                            form.focus_control(field, 0);
                            form.editing = true;
                            if let Some(input) = form.input_mut(field) {
                                input.place_cursor(
                                    &lines,
                                    first_row + (mouse.row - rect.y) as usize,
                                    left + (mouse.column - rect.x) as usize,
                                );
                                input.begin_selection();
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

struct TerminalGuard;
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            crossterm::style::Print("\x1b[?2026l"),
            DisableBracketedPaste,
            crossterm::event::DisableFocusChange,
            DisableMouseCapture,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
    }
}

const LARGE_PAN_PIXELS: u64 = 2 * 1024 * 1024;
const PAN_FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 60);

#[derive(Default)]
struct RedrawSchedule {
    dirty: bool,
    pointer_only: Option<InputBatch>,
    tab_wheel: Option<MouseEvent>,
    last_frame_started: Option<Instant>,
    pace_next_pan: bool,
}

impl RedrawSchedule {
    fn request(&mut self, batch: Option<InputBatch>) {
        let tab_wheel = match batch {
            Some(InputBatch::TabWheel(wheel)) => Some(wheel),
            _ => None,
        };
        // Only identical tab-wheel input may share a pending presentation.
        // An immediate update stays immediate, even if more wheels follow it.
        let pointer = batch.filter(|b| matches!(b, InputBatch::LaneDrag | InputBatch::DagPan(_)));
        self.pointer_only = if !self.dirty || self.pointer_only == pointer { pointer } else { None };
        if !self.dirty {
            self.tab_wheel = tab_wheel;
        } else if self.tab_wheel != tab_wheel {
            self.tab_wheel = None;
        }
        self.dirty = true;
    }

    fn input_barrier(&mut self, batch: Option<InputBatch>) -> bool {
        if self
            .tab_wheel
            .is_some_and(|wheel| batch != Some(InputBatch::TabWheel(wheel)))
            || (self.pace_next_pan
                && matches!(self.pointer_only, Some(InputBatch::DagPan(_)))
                && batch != self.pointer_only)
        {
            self.request(None);
            true
        } else {
            false
        }
    }

    fn wait(&self, now: Instant) -> Option<Duration> {
        self.dirty.then(|| {
            let interval = if self.tab_wheel.is_some() {
                TAB_FRAME_INTERVAL
            } else if self.pace_next_pan && matches!(self.pointer_only, Some(InputBatch::DagPan(_))) {
                PAN_FRAME_INTERVAL
            } else {
                return Duration::ZERO;
            };
            self.last_frame_started.map_or(Duration::ZERO, |started| {
                interval.saturating_sub(now.saturating_duration_since(started))
            })
        })
    }

    fn presented(&mut self, started: Instant, graph_pixels: u64) {
        // Don't hold the first motion after a press, resize or idle redraw.
        self.pace_next_pan = graph_pixels >= LARGE_PAN_PIXELS
            && matches!(self.pointer_only, Some(InputBatch::DagPan(_)));
        self.dirty = false;
        self.pointer_only = None;
        self.tab_wheel = None;
        self.last_frame_started = Some(started);
    }
}

fn redraw_due(
    immediate: bool,
    continuous_animation_active: bool,
    since_animation_repaint: Duration,
) -> bool {
    immediate
        || (continuous_animation_active
            && since_animation_repaint >= Duration::from_millis(MENU_REPAINT_MS))
}

fn screenshot_hotkey_notice(message: &str) {
    eprintln!("{message}");
    // Foot attaches child stderr to its PTY, not to the dashboard's journal.
    let entry = format!(
        "PRIORITY=5\nSYSLOG_IDENTIFIER=herdr-trackr\nMESSAGE={}\n",
        message.replace('\n', " ")
    );
    let recorded = std::os::unix::net::UnixDatagram::unbound()
        .and_then(|socket| socket.send_to(entry.as_bytes(), "/run/systemd/journal/socket"));
    if let Err(error) = recorded {
        eprintln!("Could not log global shortcut registration: {error}");
    }
}

pub fn run(api: String, reduced_motion: bool) -> anyhow::Result<()> {
    let mut app = App::new(api)?;
    app.project_tab_scroll.reduced_motion = reduced_motion;
    enable_raw_mode()?;
    let _guard = TerminalGuard;
    let mut stdout = io::stdout();
    let mut graphics = graphics::Renderer::detect(&mut stdout)?;
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        crossterm::event::EnableFocusChange,
        EnableBracketedPaste
    )?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    let (hotkey_sender, hotkey_results) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("screenshot-hotkeys".into())
        .spawn(move || {
            let _ = hotkey_sender.send(herdr_trackr::window_control::install_screenshot_hotkeys());
        })?;
    let mut screenshot_hotkeys = None;
    let mut redraw = RedrawSchedule::default();
    redraw.request(None);
    let mut pending_event = None;
    loop {
        if let Ok(result) = hotkey_results.try_recv() {
            match result {
                Ok(Some(hotkeys)) => {
                    screenshot_hotkey_notice(
                        "Hyprland global screenshot shortcuts registered and verified.",
                    );
                    app.message =
                        "Hyprland global screenshot shortcuts are active while Trackr is open.".into();
                    screenshot_hotkeys = Some(hotkeys);
                }
                Ok(None) => {}
                Err(error) => {
                    app.message = format!("Global screenshot shortcuts unavailable: {error:#}");
                    screenshot_hotkey_notice(&app.message);
                }
            }
            redraw.request(None);
        }
        if let Some(hotkeys) = &screenshot_hotkeys {
            match hotkeys.receive() {
                Ok(Some(action)) => {
                    app.screenshot_action(action.code());
                    redraw.request(None);
                }
                Ok(None) => {}
                Err(error) => {
                    app.message = format!("Global screenshot action rejected: {error:#}");
                    screenshot_hotkey_notice(&app.message);
                    redraw.request(None);
                }
            }
        }
        if app.receive() {
            redraw.request(None);
        }
        if app.last_poll.elapsed() >= Duration::from_secs(1) && !app.busy && app.task_drag.is_none()
        {
            app.refresh();
        }
        let continuous_animation_active = view::continuous_animation_active(&app);
        let frame_now = Instant::now();
        let tab_frame_due = app.project_tab_scroll.frame_wait(frame_now).is_some_and(|w| w.is_zero());
        // Only a captured pointer moved. Any app update, geometry change or
        // animation that needs presentation must use the full frame instead.
        if redraw.pointer_only == Some(InputBatch::LaneDrag) && !tab_frame_due
            && !redraw_due(false, continuous_animation_active, app.menu_repaint.elapsed())
            && app.graph_lanes.captured()
            && graphics.present_lane_drag(terminal.backend_mut(), app.graph_lanes.displacement().unwrap_or_default())?
        {
            redraw.presented(frame_now, 0);
        }
        if redraw_due(
            redraw
                .wait(frame_now)
                .is_some_and(|wait| wait.is_zero()) || tab_frame_due,
            continuous_animation_active,
            app.menu_repaint.elapsed(),
        ) {
            let frame_started = Instant::now();
            app.connections.scene.enabled = graphics.refresh_metrics();
            app.cell_metrics = graphics.cell_metrics();
            for scene in [
                &mut app.connections.scene,
                &mut app.dag_labels_scene,
                &mut app.task_drag_scene,
                &mut app.project_tabs_scene,
                &mut app.header_scene,
                &mut app.kanban_control_scene,
                &mut app.form_scene,
                &mut app.inspector.scene,
                &mut app.usage_display.scene,
                &mut app.popup_scene,
                &mut app.interventions.scene,
            ] {
                scene.set_palette(graphics.terminal_palette());
            }
            let full = graphics.begin(terminal.backend_mut())?;
            let mut retained = false;
            terminal.try_draw_with_clear(|frame| {
                view::draw(frame, &mut app);
                app.connections.scene.clear_glyphs(frame.buffer_mut());
                if !graphics.notice.is_empty() && app.task_drag.is_none() {
                    let area = frame.area();
                    let row = area.bottom().saturating_sub(1);
                    let width = app
                        .geometry
                        .hits
                        .iter()
                        .filter(|hit| hit.rect.y <= row && hit.rect.bottom() > row)
                        .map(|hit| hit.rect.x.saturating_sub(area.x + 1))
                        .min()
                        .unwrap_or(area.width);
                    frame.render_widget(
                        ratatui::widgets::Paragraph::new(view::clipped_text(
                            graphics.notice,
                            usize::from(width),
                        ))
                        .style(ratatui::style::Style::default().fg(view::YELLOW)),
                        ratatui::layout::Rect::new(area.x, row, width, 1),
                    );
                }
                retained = full && app.popup_scene.clip.is_empty()
                    && graphics.retains_editor(&app.header_scene);
                Ok::<_, std::io::Error>(full && !retained)
            })?;
            app.connections.scene.transient_pan = matches!(redraw.pointer_only, Some(InputBatch::DagPan(_)));
            graphics.set_lane_drag_active(app.graph_lanes.captured());
            graphics.finish(
                terminal.backend_mut(),
                &[
                    &app.connections.scene,
                    &app.task_drag_scene,
                    &app.dag_labels_scene,
                    &app.kanban_control_scene,
                    &app.project_tabs_scene,
                    &app.header_scene,
                    &app.form_scene,
                    &app.inspector.scene,
                    &app.usage_display.scene,
                    &app.popup_scene,
                    &app.interventions.scene,
                ],
                retained,
            )?;
            if continuous_animation_active {
                app.menu_repaint = Instant::now();
            }
            let graph_pixels = if app.connections.scene.enabled && app.connections.scene.transient_pan {
                graphics.graph_pixel_area(app.geometry.dag)
            } else {
                0
            };
            redraw.presented(frame_started, graph_pixels);
        }
        let poll_timeout = if continuous_animation_active {
            Duration::from_millis(33).min(
                Duration::from_millis(MENU_REPAINT_MS).saturating_sub(app.menu_repaint.elapsed()),
            )
        } else {
            Duration::from_millis(33)
        };
        let poll_timeout = app
            .project_tab_scroll
            .frame_wait(Instant::now())
            .map_or(poll_timeout, |wait| poll_timeout.min(wait));
        let poll_timeout = redraw
            .wait(Instant::now())
            .map_or(poll_timeout, |wait| poll_timeout.min(wait));
        let first = if let Some(event) = pending_event.take() {
            event
        } else {
            if !event::poll(poll_timeout)? {
                continue;
            }
            event::read()?
        };
        let batch = InputBatch::for_event(&app, &first);
        if redraw.input_barrier(batch) {
            // Rebuild hit geometry before a reversal, moved wheel pointer,
            // button, or other action; retain that event without executing it.
            pending_event = Some(first);
            continue;
        }
        let (quit, pending) = process_event_batch(&mut app, first, INPUT_BATCH_LIMIT, || {
            if event::poll(Duration::ZERO)? {
                event::read().map(Some)
            } else {
                Ok(None)
            }
        })?;
        if quit {
            break;
        }
        pending_event = pending;
        redraw.request(if pending_event.is_some() && batch != Some(InputBatch::LaneDrag) { None } else { batch });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use herdr_trackr::types::{AvailableAgent, AvailableSpace, AvailableTab, TaskList};
    use ratatui::backend::TestBackend;
    use std::sync::mpsc;

    fn task(id: u128) -> Task {
        Task {
            trigger_mode: herdr_trackr::types::TaskTriggerMode::Fifo,
            agent_id: None,
            assigned_agent: None,
            execution_attempt: None,
            isolated_agent: false,
            id: uuid::Uuid::from_u128(id),
            project_id: herdr_trackr::types::DEFAULT_PROJECT_ID,
            title: format!("Task {id}"),
            description: Some("Saved description".into()),
            images: Vec::new(),
            prerequisite_ids: Vec::new(),
            blocked_by: Vec::new(),
            model: Some("provider/model".into()),
            agent_binding: None,
            native_source: None,
            space_id: Some("workspace".into()),
            space_name: Some("Workspace".into()),
            task_kind: TaskKind::Standard,
            task_config: None,
            subtasks: Vec::new(),
            subagents: Vec::new(),
            loop_progress: None,
            elapsed_ms: None,
            status: Status::Todo,
            execution_state: ExecutionState::Idle,
            execution_activity: None,
            execution_error: None,
            execution_output: None,
            context_spaces: Vec::new(),
        }
    }

    pub(super) fn observed_task(id: u128) -> Task {
        let mut observed = task(id);
        observed.status = Status::Doing;
        observed.execution_state = ExecutionState::Running;
        observed.native_source = Some(herdr_trackr::types::NativeTaskSource {
            occupancy_id: None,
            endpoint: "http://native.invalid".into(),
            workspace_durable_id: uuid::Uuid::from_u128(900),
            session_id: "observed-session".into(),
            prompt_id: format!("observed-prompt-{id}"),
            steering: false,
            parent_prompt_id: None,
            session_file: "/native/session.jsonl".into(),
            agent_id: "observed-agent".into(),
            tab_id: "observed-tab".into(),
            agent_name: "Native agent".into(),
            agent_deleted: false,
            activity: herdr_trackr::types::NativeTaskActivity::Working,
            diagnostic: Some("Native diagnostic".into()),
            todo: None,
        });
        observed
    }

    #[test]
    fn checklist_disclosure_collapses_completion_and_preserves_manual_reopening() {
        use herdr_trackr::{
            todos::{NativeTodoItem, NativeTodoPhase, TodoStatus},
            types::{NativeTaskActivity, NativeTaskTodo},
        };
        let (mut app, requests) = app(false);
        app.form = None;
        let mut task = observed_task(1);
        task.subagents = serde_json::from_value(serde_json::json!([
            {"id":"child","agent":"scout","task":"Inspect","status":"running","result":null}
        ])).unwrap();
        task.native_source.as_mut().unwrap().todo = Some(NativeTaskTodo {
            generation_id: "generation-one".into(),
            source_entry_id: "entry-one".into(),
            phases: vec![NativeTodoPhase {
                name: "Phase".into(),
                tasks: vec![NativeTodoItem {
                    content: "Full checklist content".into(),
                    status: TodoStatus::InProgress,
                    blocker: None,
                }],
            }],
        });
        app.tasks = vec![task.clone(), observed_task(2)];
        app.select_task_in_view(task.id, DashboardView::Kanban);
        assert!(app.native_todos.expanded(&app.tasks[0]));
        key(&mut app, KeyCode::F(10));
        assert!(!app.native_todos.expanded(&app.tasks[0]));
        app.set_dashboard_view(DashboardView::Dag);
        app.native_todos.reconcile(&app.tasks);
        assert!(!app.native_todos.expanded(&app.tasks[0]));
        let other = app.tasks[1].id;
        app.select_task_in_view(other, DashboardView::Dag);
        render(&mut app, 174, 80);
        let control = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::ChecklistToggle(0)))
            .unwrap()
            .rect;
        left_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            control.x,
            control.y,
        );
        assert!(app.native_todos.expanded(&app.tasks[0]));
        assert!(app.task_drag.is_none());
        assert_eq!(app.selected_task().map(|task| task.id), Some(other));
        assert_eq!(app.tasks[0], task);
        assert!(requests.try_recv().is_err());
        app.connections.scene.enabled = true;
        for zoom in 0..view::DAG_ZOOM_LEVELS {
            for _ in 0..2 {
                app.dag_zoom = zoom;
                app.select_task_in_view(task.id, DashboardView::Dag);
                app.dag_camera_request = DagCameraRequest::CenterSelected;
                render(&mut app, 174, 80);
                app.select_task_in_view(other, DashboardView::Dag);
                let before = app.native_todos.expanded(&app.tasks[0]);
                let control = app
                    .geometry
                    .hits
                    .iter()
                    .find(|hit| matches!(hit.target, Target::ChecklistToggle(0)))
                    .unwrap()
                    .rect;
                left_mouse(
                    &mut app,
                    MouseEventKind::Down(MouseButton::Left),
                    control.x,
                    control.y,
                );
                assert_eq!(
                    app.native_todos.expanded(&app.tasks[0]),
                    !before,
                    "zoom {zoom}"
                );
                assert_eq!(app.selected_task().map(|task| task.id), Some(other));
                assert!(app.task_drag.is_none());
            }
        }
        app.select_task_in_view(task.id, DashboardView::Dag);
        key(&mut app, KeyCode::F(10));
        app.tasks[0]
            .native_source
            .as_mut()
            .unwrap()
            .todo
            .as_mut()
            .unwrap()
            .source_entry_id = "poll-entry".into();
        app.native_todos.reconcile(&app.tasks);
        assert!(!app.native_todos.expanded(&app.tasks[0]));
        app.tasks[0]
            .native_source
            .as_mut()
            .unwrap()
            .todo
            .as_mut()
            .unwrap()
            .generation_id = "generation-two".into();
        app.native_todos.reconcile(&app.tasks);
        assert!(app.native_todos.expanded(&app.tasks[0]));
        for activity in [
            NativeTaskActivity::Idle,
            NativeTaskActivity::Offline,
            NativeTaskActivity::Archived,
            NativeTaskActivity::Blocked,
        ] {
            app.tasks[0].native_source.as_mut().unwrap().activity = activity;
            app.tasks[0].execution_state = ExecutionState::Failed;
            app.native_todos.reconcile(&app.tasks);
            assert!(app.native_todos.expanded(&app.tasks[0]));
            key(&mut app, KeyCode::F(10));
            app.tasks[0].native_source.as_mut().unwrap().activity = NativeTaskActivity::Working;
            app.native_todos.reconcile(&app.tasks);
            assert!(!app.native_todos.expanded(&app.tasks[0]));
            key(&mut app, KeyCode::F(10));
        }
        app.tasks[0].native_source.as_mut().unwrap().activity = NativeTaskActivity::Working;
        app.tasks[0]
            .native_source
            .as_mut()
            .unwrap()
            .parent_prompt_id = Some("outer-prompt".into());
        for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
            app.set_dashboard_view(dashboard);
            app.select_task_in_view(task.id, dashboard);
            app.tasks[0].status = Status::Doing;
            app.tasks[0]
                .native_source
                .as_mut()
                .unwrap()
                .todo
                .as_mut()
                .unwrap()
                .phases[0]
                .tasks[0]
                .status = TodoStatus::Abandoned;
            app.native_todos.reconcile(&app.tasks);
            assert!(
                app.native_todos.expanded(&app.tasks[0]),
                "abandoned is not completed"
            );
            app.tasks[0].status = Status::Done;
            app.tasks[0].execution_state = ExecutionState::Failed;
            app.native_todos.reconcile(&app.tasks);
            assert!(app.native_todos.expanded(&app.tasks[0]), "Done/Failed cannot finish an abandoned checklist");
            app.tasks[0].status = Status::Doing;
            app.tasks[0]
                .native_source
                .as_mut()
                .unwrap()
                .todo
                .as_mut()
                .unwrap()
                .phases[0]
                .tasks[0]
                .status = TodoStatus::Completed;
            let completed_task = app.tasks[0].clone();
            render(&mut app, 174, 80);
            assert!(!app.native_todos.expanded(&app.tasks[0]));
            assert!(
                !app.geometry
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.target, Target::ChecklistBody(0) | Target::TodoChild { task: 0, .. }))
            );
            key(&mut app, KeyCode::F(10));
            render(&mut app, 174, 80);
            assert!(app.native_todos.expanded(&app.tasks[0]));
            assert!(
                app.geometry
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.target, Target::ChecklistToggle(0)))
            );
            assert_eq!(
                app.tasks[0], completed_task,
                "disclosure preserves task metadata"
            );
            app.tasks[0].status = Status::Done;
            app.tasks[0].native_source.as_mut().unwrap().activity = NativeTaskActivity::Idle;
            app.tasks[0]
                .native_source
                .as_mut()
                .unwrap()
                .todo
                .as_mut()
                .unwrap()
                .source_entry_id = "completed-poll".into();
            for _ in 0..2 {
                render(&mut app, 174, 80);
                assert!(app.native_todos.expanded(&app.tasks[0]));
            }
        }
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn native_observations_reject_shortcuts_stale_drafts_and_direct_mutations() {
        let (mut app, requests) = app(true);
        app.tasks[0] = observed_task(1);
        let id = app.tasks[0].id;
        app.form.as_mut().unwrap().task_id = Some(id.to_string());
        app.save();
        assert!(requests.try_recv().is_err());
        assert!(!app.inspector.modal());
        let stale_form = app.form.take().unwrap();
        app.send(Work::Save(Box::new(stale_form)));
        assert!(requests.try_recv().is_err());
        assert!(!app.inspector.modal());
        app.select_task_in_view(id, DashboardView::Kanban);
        for code in [KeyCode::Char('e')] {
            key(&mut app, code);
            assert!(!app.inspector.modal());
            assert!(requests.try_recv().is_err());
            assert!(app.form.is_none());
            assert!(app.deleting.is_none());
            assert!(!app.connections.picking);
        }
        for action in [
            inspector::Action::Edit,
            inspector::Action::Tab(inspector::Tab::Context),
        ] {
            inspector::action(&mut app, action);
            assert!(!app.inspector.modal());
            assert!(requests.try_recv().is_err());
            assert!(app.form.is_none());
        }
        app.send(Work::SetStatus(id, Status::Done));
        assert!(requests.try_recv().is_err());
        assert!(!app.inspector.modal());
        assert_eq!(
            app.connection_candidates()[0].reference,
            connection::task_ref(id)
        );
        assert_eq!(app.board_reference(), Some(connection::task_ref(id)));
    }

    #[test]
    fn native_observation_delete_uses_normal_controls_without_inspector_modal() {
        for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
            for status in [Status::Todo, Status::Doing, Status::Done] {
                for entrypoint in ["keyboard", "toolbar", "mouse"] {
                    let (mut app, requests) = app(false);
                    app.form = None;
                    app.dashboard_view = dashboard;
                    let mut observed = observed_task(1);
                    observed.status = status;
                    let id = observed.id;
                    app.tasks = vec![observed];
                    app.select_task_in_view(id, dashboard);
                    assert!(app.toolbar_available(ToolbarHover::Delete));
                    match entrypoint {
                        "toolbar" => {
                            render(&mut app, 140, 40);
                            app.toolbar_selected = Some(ToolbarHover::Delete);
                            key(&mut app, KeyCode::Enter);
                        }
                        "mouse" => {
                            render(&mut app, 140, 40);
                            let rect = app
                                .geometry
                                .hits
                                .iter()
                                .find(|hit| matches!(hit.target, Target::Delete))
                                .unwrap()
                                .rect;
                            click(&mut app, rect.x + 1, rect.y + 1);
                        }
                        _ => key(&mut app, KeyCode::Delete),
                    }
                    assert!(!app.inspector.modal());
                    assert!(app.deleting.is_none());
                    assert!(app.busy);
                    assert!(!app.inspector.modal());
                    assert!(matches!(
                        requests.try_recv().unwrap(),
                        Work::Delete(target) if target == id.to_string()
                    ));
                    assert!(requests.try_recv().is_err());
                }
            }
        }

        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks[0] = observed_task(1);
        let id = app.tasks[0].id.to_string();
        app.send(Work::Delete(id.clone()));
        assert!(matches!(requests.try_recv().unwrap(), Work::Delete(target) if target == id));
        assert!(!app.inspector.modal());
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn task_menu_uses_authoritative_workspace_model_not_queue_order() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.models.push(Model {
            selector: "openai-codex/gpt-6-astra".into(),
            name: "GPT-6-Astra".into(),
        });
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    tasks: vec![task(2), task(1)],
                    default_model: Some("openai-codex/gpt-6-astra".into()),
                    ordering_version: 1,
                    afk_deletions: Vec::new(),
                }),
                Ok(Default::default()),
            ))
            .unwrap();
        app.receive();
        app.open(false);
        assert_eq!(
            app.form.as_ref().unwrap().model.as_deref(),
            Some("openai-codex/gpt-6-astra")
        );
        app.form.as_mut().unwrap().model = Some("provider/model".into());
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    tasks: vec![task(1), task(2)],
                    default_model: Some("openai-codex/gpt-6-astra".into()),
                    ordering_version: 2,
                    afk_deletions: Vec::new(),
                }),
                Ok(Default::default()),
            ))
            .unwrap();
        app.receive();
        assert_eq!(
            app.form.as_ref().unwrap().model.as_deref(),
            Some("provider/model")
        );
        app.form = None;
        app.open(false);
        assert_eq!(
            app.form.as_ref().unwrap().model.as_deref(),
            Some("openai-codex/gpt-6-astra")
        );
        app.reset_project_board();
        assert!(app.default_model.is_none());
    }

    pub(super) fn assign_form_owner(form: &mut Form) {
        form.merge_managed_agents(&[herdr_trackr::types::ManagedAgent {
            id: uuid::Uuid::from_u128(99),
            project_id: herdr_trackr::types::DEFAULT_PROJECT_ID,
            name: "Fixture owner".into(),
            model: form
                .model
                .clone()
                .unwrap_or_else(|| "provider/model".into()),
            color: "#89b4fa".into(),
            paused: false,
        }]);
        form.select_managed_agent(uuid::Uuid::from_u128(99));
    }

    pub(super) fn app(edit: bool) -> (App, Receiver<Work>) {
        let (work, requests) = mpsc::channel();
        let (update_sender, updates) = mpsc::channel();
        let hierarchy = HerdrHierarchy {
            workspaces: vec![AvailableSpace {
                id: "workspace".into(),
                name: "Workspace".into(),
                endpoint: "http://127.0.0.1:7777".into(),
                server_incarnation: "test-incarnation".into(),
                native_durable_id: None,
            }],
            tabs: vec![AvailableTab {
                id: "tab".into(),
                workspace_id: "workspace".into(),
                name: "Tab".into(),
            }],
            agents: vec![AvailableAgent {
                id: "agent".into(),
                workspace_id: "workspace".into(),
                tab_id: "tab".into(),
                pane_id: "pane".into(),
                name: "Agent".into(),
                managed_agent_id: None,
                native_mutable: false,
                context_eligible: false,
                occupancy_id: None,
                native_session_file: None,
            }],
            ..Default::default()
        };
        let models = vec![Model {
            selector: "provider/model".into(),
            name: "Model".into(),
        }];
        let task = task(1);
        let mut form = Form::new(
            TaskKind::Standard,
            edit.then_some(&task),
            task.model.as_deref(),
            hierarchy.clone(),
            &models,
        );
        let project = Project {
            max_agents: 16,
            id: herdr_trackr::types::DEFAULT_PROJECT_ID,
            name: "Fixture".into(),
            max_parallel_tasks: 1,
            workspace_binding: herdr_trackr::types::WorkspaceBinding {
                status: herdr_trackr::types::WorkspaceBindingStatus::Ready,
                workspace_id: Some("workspace".into()),
                cwd: Some("/tmp".into()),
                ..Default::default()
            },
        };
        form.inherit_project(Some(&project));
        (
            App {
                tasks: vec![task],
                task_numbers: OnceCell::new(),
                managed_agents: Vec::new(),
                roster: roster::State::default(),
                afk_deletions: Vec::new(),
                seen_afk_deletions: HashMap::new(),
                ordering_version: 0,
                duplicate_selection: None,
                drop_selection: None,
                drag_snapshot_stale: false,
                task_drag: None,
                task_drag_scene: graphics::Scene::default(),
                dag_labels_scene: graphics::Scene::default(),
                project_tabs_scene: graphics::Scene::default(),
                project_tab_scroll: ProjectTabScroll::default(),
                header_scene: graphics::Scene::default(),
                kanban_control_scene: graphics::Scene::default(),
                cell_metrics: None,
                form_scene: graphics::Scene::default(),
                popup_scene: graphics::Scene::default(),
                suppress_task_release: false,
                default_model: None,
                hierarchy,
                models,
                orchestrate_usage_policy: UsagePolicy::default(),
                orchestrate_preferences: TaskTypePreferences::default(),
                models_loading: false,
                model_error: String::new(),
                dashboard_view: DashboardView::default(),
                kanban_agent: None,
                todos: todos::State::default(),
                native_todos: todos::Projection::default(),
                task_graph: view::TaskGraphCache::default(),
                connections: connection::State::default(),
                dag_selected: 0,
                selection_hidden: false,
                hovered_task_id: None,
                dag_zoom: view::DAG_DEFAULT_ZOOM,
                dag_horizontal: false,
                dag_pan_x: 0,
                dag_pan_y: 0,
                dag_camera_request: DagCameraRequest::None,
                dag_zoom_wheel: None,
                dag_drag: None,
                graph_lanes: Default::default(),
                selected: [0; 3],
                offsets: [0; 3],
                column: 0,
                detail_scroll: 0,
                inspector: inspector::State::default(),
                interventions: interventions::State::default(),
                usage_display: usage_display::State::default(),
                form: Some(form),
                deleting: None,
                menu_focus: 0,
                dragging_input: None,
                queue: QueueState::default(),
                project_id: Some(project.id),
                project_request: 0,
                project_loading: false,
                projects: vec![project],
                project_activity: HashMap::new(),
                project_navigation: HashMap::new(),
                project_connections: HashMap::new(),
                project_action: None,
                project_context_origin: None,
                project_files: project_files::State::default(),
                project_goals: Default::default(),
                project_draft: ProjectDraft::default(),
                project_drafts: HashMap::new(),
                project_creation: None,
                project_source: None,
                catalog_request: 0,
                project_forms: HashMap::new(),
                project_activity_pending: false,
                project_membership_pending: false,
                project_watch_revision: None,
                project_watch_selection: None,
                project_watch_error: None,
                busy: false,
                cleanup_pending: None,
                screenshot_busy: false,
                forward_screenshot: |_| Ok(false),
                playback_ready: true,
                refresh_pending: false,
                hierarchy_pending: false,
                focus_sync: focus::Sync::default(),
                message: String::new(),
                geometry: Geometry::default(),
                started: Instant::now(),
                menu_hovered: None,
                hover_pointer: None,
                pressed_button: None,
                toolbar_selected: None,
                menu_repaint: Instant::now(),
                transition_started: [None; 3],
                last_poll: Instant::now(),
                work,
                updates,
                update_sender,
                clipboard: Clipboard::Memory(String::new()),
            },
            requests,
        )
    }

    #[test]
    fn screenshot_hotkey_preempts_active_task_form() {
        let (mut app, requests) = app(true);
        assert!(app.form.is_some());

        app.key(KeyEvent::new(
            KeyCode::Char('z'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        ));

        assert!(app.form.is_some());
        assert!(app.screenshot_busy);
        assert!(matches!(requests.try_recv(), Ok(Work::Screenshot(
            herdr_trackr::window_control::ScreenshotHotkeyAction::Take,
            network::LocalScreenshot::Ready(None), _,
        ))));
    }

    #[test]
    fn native_duplicate_and_connect_leave_observation_immutable() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.dashboard_view = DashboardView::Dag;
        app.tasks = vec![observed_task(1), task(2)];
        let original = app.tasks[0].clone();
        app.select_task_in_view(original.id, DashboardView::Dag);
        key(&mut app, KeyCode::Char('d'));
        assert!(
            matches!(requests.try_recv().unwrap(), Work::Duplicate(id) if id == original.id.to_string())
        );
        assert_eq!(app.tasks[0], original);
        app.busy = false;
        key(&mut app, KeyCode::Char('c'));
        assert!(app.connections.picking);
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            app.connections.source,
            Some(connection::task_ref(original.id))
        );
        app.select_task_in_view(app.tasks[1].id, DashboardView::Dag);
        key(&mut app, KeyCode::Enter);
        assert!(app.connections.modal());
        assert_eq!(app.tasks[0], original);
        assert!(
            requests.try_recv().is_err(),
            "picking never creates or starts a replay"
        );
    }

    #[test]
    fn projected_saved_route_click_and_delete_do_not_mutate_endpoint_tasks() {
        for zoom in [1, 8, 11] {
            let (mut app, requests) = app(false);
            app.form = None;
            app.dashboard_view = DashboardView::Dag;
            app.dag_camera_request = DagCameraRequest::None;
            app.dag_zoom = zoom;
            app.connections.scene.reset(true);
            app.tasks.push(task(2));
            let original = app.tasks.clone();
            app.connections.connections.push(serde_json::json!({
                "id":"saved","revision":1,"enabled":true,
                "configuration":{"source":connection::task_ref(app.tasks[0].id),"kind":"human",
                    "description":"Choose","max_traversals":1,"timeout_seconds":30,
                    "options":[{"id":"next","label":"Next","target":connection::task_ref(app.tasks[1].id)}]}
            }));
            render(&mut app, 180, 90);
            let hit = app
                .connections
                .arrow_hits
                .iter()
                .find_map(|(rect, id)| {
                    let point = (rect.x + rect.width / 2, rect.y + rect.height / 2);
                    (id == "saved" && app.geometry.target(point.0, point.1).is_none())
                        .then_some(point)
                })
                .expect("a saved shaft has an independently selectable projected hit");
            click(&mut app, hit.0, hit.1);
            assert_eq!(
                app.connections.selected.as_deref(),
                Some("saved"),
                "zoom {zoom}"
            );
            assert!(app.connections.route_focus);
            assert!(app.selected_task().is_none());
            render(&mut app, 180, 90);
            key(&mut app, KeyCode::Delete);
            let Work::Connection(request) = requests.try_recv().unwrap() else {
                panic!("Delete must target the saved edge, never its endpoint task");
            };
            assert_eq!(request.method, reqwest::Method::DELETE);
            assert_eq!(request.path, "/api/connections/saved");
            assert_eq!(app.tasks, original);
            assert!(requests.try_recv().is_err());
        }
    }

    fn key(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn render(app: &mut App, width: u16, height: u16) {
        // Fixtures mutate the task list directly rather than receiving snapshots.
        app.task_numbers.take();
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| view::draw(frame, app)).unwrap();
    }

    fn click(app: &mut App, x: u16, y: u16) {
        app.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn left_mouse(app: &mut App, kind: MouseEventKind, x: u16, y: u16) {
        app.mouse(MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn move_mouse(app: &mut App, x: u16, y: u16) {
        app.mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
    }

    #[test]
    fn clicked_task_kind_owns_enter_and_arrows_move_only_focus() {
        let (mut app, requests) = app(false);
        for (index, kind) in form::FORM_TASK_KINDS.into_iter().enumerate() {
            app.form.as_mut().unwrap().focus = Field::Mode;
            render(&mut app, 120, 50);
            let rect = app.geometry.hits.iter().find(|hit| {
                matches!(hit.target, Target::TaskKind(value) if value == kind)
            }).unwrap().rect;
            click(&mut app, rect.x + 1, rect.y + 1);
            left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), rect.x + 1, rect.y + 1);
            key(&mut app, KeyCode::Enter);
            let form = app.form.as_ref().unwrap();
            assert_eq!((form.focus, form.focus_component, form.task_kind), (Field::Mode, index as i8, kind));
            let next = if index == 0 { 1 } else { index - 1 };
            key(&mut app, if next > index { KeyCode::Right } else { KeyCode::Left });
            move_mouse(&mut app, rect.x + 1, rect.y + 1);
            let form = app.form.as_ref().unwrap();
            assert_eq!((form.focus_component, form.task_kind), (next as i8, kind));
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.form.as_ref().unwrap().task_kind, form::FORM_TASK_KINDS[next]);
        }
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn arrows_reach_each_rendered_form_control_including_nested_fields() {
        use form::FormStop;
        for variant in 0..6 {
            let (mut app, _requests) = app(variant == 1);
            if variant == 5 {
                app.orchestrate();
            } else {
                let form = app.form.as_mut().unwrap();
                if variant == 1 {
                    assign_form_owner(form);
                } else if variant == 2 {
                    form.select_kind(TaskKind::AgenticLoop);
                } else if variant == 3 {
                    form.change(Field::NativePlan, true, &[]);
                    form.action(Field::TodoAddPhase);
                } else if variant == 4 {
                    form.change(Field::NativePlan, true, &[]);
                    form.change(Field::NativePlan, true, &[]);
                    form.action(Field::SubagentAdd);
                }
            }
            for (width, height) in [(40, 16), (120, 50)] {
                render(&mut app, width, height);
                let mut reached = vec![FormStop::Field(if variant == 5 { Field::WorkspaceGoals } else { Field::Title })];
                let mut i = 0;
                while i < reached.len() {
                    for code in [KeyCode::Up, KeyCode::Down, KeyCode::Left, KeyCode::Right] {
                        app.form.as_mut().unwrap().focus_stop(reached[i]);
                        key(&mut app, code);
                        let stop = app.form.as_ref().unwrap().stop();
                        if !reached.contains(&stop) {
                            reached.push(stop);
                        }
                    }
                    i += 1;
                }
                let form = app.form.as_ref().unwrap();
                assert!(reached.contains(&FormStop::Close));
                for field in form.fields() {
                    if field == Field::Mode {
                        for kind in form::FORM_TASK_KINDS {
                            assert!(reached.contains(&FormStop::Kind(kind)));
                        }
                    } else {
                        assert_eq!(reached.contains(&FormStop::Field(field)), form.enabled(field),
                            "variant {variant}, {width}×{height}, {field:?}");
                        if Form::multiline(field) {
                            assert!(reached.contains(&FormStop::Resize(field)), "{field:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn editor_activation_and_grip_navigation_preserve_text_and_selection() {
        let (mut app, requests) = app(true);
        let form = app.form.as_mut().unwrap();
        form.description = input::Input::new("first\nsecond");
        form.enter_field(Field::Title);
        render(&mut app, 70, 25);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.form.as_ref().unwrap().focus, Field::Title);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        app.key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
        app.key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        let selection = app.form.as_ref().unwrap().description.selection();
        assert!(selection.is_some());
        key(&mut app, KeyCode::Down);
        assert_eq!(app.form.as_ref().unwrap().stop(), form::FormStop::Resize(Field::Description));
        key(&mut app, KeyCode::Up);
        assert_eq!(app.form.as_ref().unwrap().description.selection(), selection);
        key(&mut app, KeyCode::Char('>'));
        assert_eq!(app.form.as_ref().unwrap().description.text, "first\nsecon>");
        key(&mut app, KeyCode::Down);
        assert_eq!(app.form.as_ref().unwrap().stop(), form::FormStop::Resize(Field::Description));
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Down);
        assert!(app.form.as_ref().unwrap().description.preferred_height().is_some());
        assert_eq!(app.form.as_ref().unwrap().stop(), form::FormStop::Resize(Field::Description));
        key(&mut app, KeyCode::Enter);
        app.key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert!(app.form.as_ref().unwrap().description.expanded);
        render(&mut app, 70, 25);
        assert!(app.geometry.hits.iter().any(|hit| matches!(hit.target, Target::ResizeInput(Field::Description))));
        key(&mut app, KeyCode::Down);
        assert_eq!(app.form.as_ref().unwrap().focus, Field::TriggerMode);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn presence_click_then_arrow_does_not_change_availability_until_enter() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.queue.user_presence.mode = UserMode::Active;
        render(&mut app, 140, 40);
        let rect = app.geometry.hits.iter().find(|hit| {
            matches!(hit.target, Target::UserPresence(UserMode::Active))
        }).unwrap().rect;
        click(&mut app, rect.x + 1, rect.y + 1);
        key(&mut app, KeyCode::Left);
        assert_eq!(app.toolbar_selected, Some(ToolbarHover::Header(HeaderControl::Presence(UserMode::Afk))));
        assert_eq!(app.queue.user_presence.mode, UserMode::Active);
        assert!(requests.try_recv().is_err());
        key(&mut app, KeyCode::Enter);
        assert!(matches!(requests.try_recv(), Ok(Work::UserPresence(UserMode::Afk))));
    }

    #[test]
    fn concurrent_doing_owners_are_filtered_in_kanban_but_all_selectable_in_graph() {
        let (mut app, _) = app(false);
        app.form = None;
        app.tasks = vec![task(1), task(2)];
        for (index, task) in app.tasks.iter_mut().enumerate() {
            let agent = herdr_trackr::types::ManagedAgent {
                id: uuid::Uuid::from_u128(100 + index as u128),
                project_id: task.project_id,
                name: format!("Owner {index}"),
                model: "provider/model".into(),
                color: "#89b4fa".into(),
                paused: false,
            };
            task.agent_id = Some(agent.id);
            app.managed_agents.push(agent.clone());
            task.assigned_agent = Some(agent);
            task.status = Status::Doing;
            task.execution_state = ExecutionState::Running;
        }
        let ids = app.tasks.iter().map(|task| task.id).collect::<Vec<_>>();
        app.queue.active_task_ids = ids.clone();
        app.projects[0].max_parallel_tasks = 2;
        for (view, filter, expected) in [
            (DashboardView::Kanban, None, Vec::new()),
            (
                DashboardView::Kanban,
                Some(KanbanAgent::Managed(uuid::Uuid::from_u128(101))),
                vec![ids[1]],
            ),
            (
                DashboardView::Dag,
                Some(KanbanAgent::Managed(uuid::Uuid::from_u128(101))),
                ids.clone(),
            ),
        ] {
            app.dashboard_view = view;
            app.kanban_agent = filter;
            render(&mut app, 180, 60);
            let selectable = app
                .geometry
                .hits
                .iter()
                .filter_map(|hit| app.task_id_for_target(&hit.target))
                .collect::<HashSet<_>>();
            for id in &ids {
                assert_eq!(selectable.contains(id), expected.contains(id));
            }
            assert_eq!(app.queue.active_task_ids, ids);
            assert!(app.tasks.iter().all(|task| task.status == Status::Doing));
        }
    }

    #[test]
    fn prompt_user_to_complete_task_wait_blocks_mouse_and_keyboard_resume_but_allows_pause() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks[0].task_kind = TaskKind::PromptUserToCompleteTask;
        app.tasks[0].status = Status::Doing;
        app.queue.active_task_ids = vec![app.tasks[0].id];
        render(&mut app, 140, 30);
        let rect = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Play))
            .unwrap()
            .rect;

        click(&mut app, rect.x + 1, rect.y + 1);
        key(&mut app, KeyCode::Char(' '));
        app.toolbar_selected = Some(ToolbarHover::Play);
        key(&mut app, KeyCode::Enter);
        assert!(requests.try_recv().is_err());

        move_mouse(&mut app, rect.x + 1, rect.y + 1);
        let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("Complete the pending Prompt User to Complete Task"));

        app.queue.playing = true;
        key(&mut app, KeyCode::Char(' '));
        assert!(matches!(requests.try_recv(), Ok(Work::Playback(false))));

        app.busy = false;
        app.queue.playing = false;
        app.tasks[0].status = Status::Done;
        app.queue.active_task_ids.clear();
        key(&mut app, KeyCode::Char(' '));
        assert!(matches!(requests.try_recv(), Ok(Work::Playback(true))));
    }

    #[test]
    fn ask_user_only_blocks_resume_while_real_prompt_is_pending() {
        use herdr_trackr::types::{AskUserPrompt, AskUserQuestion};

        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks[0].task_kind = TaskKind::AskUser;
        app.tasks[0].status = Status::Doing;
        app.tasks[0].execution_state = ExecutionState::Running;
        app.queue.active_task_ids = vec![app.tasks[0].id];
        app.queue.ask_user_status = Some("Connecting to agent".into());
        key(&mut app, KeyCode::Char(' '));
        assert!(matches!(requests.try_recv(), Ok(Work::Playback(true))));

        app.busy = false;
        app.queue.ask_user_prompt = Some(AskUserPrompt {
            prompt_id: "prompt".into(),
            intent: "Choose a release".into(),
            questions: vec![AskUserQuestion {
                id: "release".into(),
                question: "Which release?".into(),
                options: vec![],
                multi: false,
            }],
        });
        key(&mut app, KeyCode::Char(' '));
        assert!(requests.try_recv().is_err());

        app.queue.ask_user_prompt = None;
        key(&mut app, KeyCode::Char(' '));
        assert!(matches!(requests.try_recv(), Ok(Work::Playback(true))));
    }

    fn scroll_mouse(app: &mut App, kind: MouseEventKind, x: u16, y: u16) {
        app.mouse(MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn batch_mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn zoom_batch_app() -> (App, Receiver<Work>) {
        let (mut app, requests) = app(false);
        app.form = None;
        app.dashboard_view = DashboardView::Dag;
        app.connections.scene.enabled = true;
        app.dag_zoom = 5;
        app.tasks = vec![task(1), task(2), task(3)];
        app.dag_selected = 1;
        app.geometry.dag = ratatui::layout::Rect::new(20, 10, 30, 10);
        (app, requests)
    }

    #[test]
    fn repeated_graph_zoom_out_stops_at_fifty_percent_projection() {
        let (mut app, requests) = zoom_batch_app();
        let tasks = app.tasks.clone();
        for _ in 0..usize::from(view::DAG_ZOOM_LEVELS) * 4 {
            scroll_mouse(&mut app, MouseEventKind::ScrollDown, 24, 13);
        }
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let transform = app.connections.scene.graph_transform().unwrap();
        let origin = transform.point(0.0, 0.0);
        let projected = transform.point(10.0, 10.0);
        assert_eq!((projected.0 - origin.0, projected.1 - origin.1), (5.0, 5.0));
        for _ in 0..8 {
            scroll_mouse(&mut app, MouseEventKind::ScrollDown, 24, 13);
        }
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let transform = app.connections.scene.graph_transform().unwrap();
        let origin = transform.point(0.0, 0.0);
        let projected = transform.point(10.0, 10.0);
        assert_eq!((projected.0 - origin.0, projected.1 - origin.1), (5.0, 5.0));
        assert_eq!(app.tasks, tasks);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn queued_zoom_stops_before_ordered_geometry_and_direction_barriers() {
        let up = batch_mouse(MouseEventKind::ScrollUp, 24, 13);
        for barrier in [
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
            Event::Resize(90, 30),
            Event::Paste("draft".into()),
            batch_mouse(MouseEventKind::Down(MouseButton::Left), 24, 13),
            batch_mouse(MouseEventKind::Moved, 24, 13),
            batch_mouse(MouseEventKind::ScrollUp, 25, 13),
            batch_mouse(MouseEventKind::ScrollDown, 24, 13),
        ] {
            let (mut app, _requests) = zoom_batch_app();
            let mut queued =
                std::collections::VecDeque::from([up.clone(), barrier.clone(), up.clone()]);
            let (quit, pending) =
                process_event_batch(&mut app, up.clone(), 16, || Ok(queued.pop_front())).unwrap();
            assert!(!quit);
            assert_eq!(pending, Some(barrier));
            assert_eq!(queued.pop_front(), Some(up.clone()));
            assert!(queued.is_empty());
            assert_eq!(app.dag_zoom, 6);
            assert_eq!(app.dag_selected, 1);
            assert!(app.dag_drag.is_none());
            if matches!(&pending, Some(Event::Key(_))) {
                let (quit, pending) = process_event_batch(&mut app, pending.unwrap(), 16, || {
                    panic!("quit must not consume later input");
                })
                .unwrap();
                assert!(quit);
                assert!(pending.is_none());
            }
        }
    }

    #[test]
    fn queued_zoom_is_bounded_without_losing_wheel_credit_or_reversals() {
        let (mut app, _requests) = zoom_batch_app();
        let up = batch_mouse(MouseEventKind::ScrollUp, 24, 13);
        let down = batch_mouse(MouseEventKind::ScrollDown, 24, 13);
        app.dag_zoom = view::DAG_ZOOM_LEVELS - 2;
        let mut queued = std::collections::VecDeque::from([
            up.clone(),
            up.clone(),
            up.clone(),
            down.clone(),
            down.clone(),
            down.clone(),
        ]);
        let (quit, pending) =
            process_event_batch(&mut app, up.clone(), 2, || Ok(queued.pop_front())).unwrap();
        assert!(!quit);
        assert!(pending.is_none());
        assert_eq!(app.dag_zoom, view::DAG_ZOOM_LEVELS - 1);
        assert_eq!(
            queued.len(),
            5,
            "the batch must yield with input still queued"
        );
        render(&mut app, 100, 40);

        let first = queued.pop_front().unwrap();
        let (_, pending) =
            process_event_batch(&mut app, first, 16, || Ok(queued.pop_front())).unwrap();
        assert_eq!(pending, Some(down));
        assert_eq!(app.dag_zoom, view::DAG_ZOOM_LEVELS - 1);
        render(&mut app, 100, 40);
        let first = pending.unwrap();
        let (_, pending) =
            process_event_batch(&mut app, first, 16, || Ok(queued.pop_front())).unwrap();
        assert!(pending.is_none());
        assert!(queued.is_empty());
        assert_eq!(app.dag_zoom, view::DAG_ZOOM_LEVELS - 3);
        assert_eq!(app.dag_selected, 1);
    }

    #[test]
    fn queued_wheel_zoom_anchors_the_original_drawn_world_point() {
        let (mut app, _requests) = zoom_batch_app();
        app.tasks = (1..=100).map(task).collect();
        app.dag_pan_x = 20;
        app.dag_pan_y = 10;
        render(&mut app, 100, 40);
        let before = app.connections.scene.graph_transform().unwrap();
        let pointer = (
            before.viewport.x + before.viewport.width / 2,
            before.viewport.y + before.viewport.height / 2,
        );
        let source = before.inverse(f64::from(pointer.0), f64::from(pointer.1));
        let world = (
            source.0 - f64::from(app.geometry.routing.viewport.offset_x),
            source.1 - f64::from(app.geometry.routing.viewport.offset_y),
        );
        let old_zoom = app.dag_zoom;
        let up = batch_mouse(MouseEventKind::ScrollUp, pointer.0, pointer.1);
        let mut queued = std::collections::VecDeque::from(vec![up.clone(); 6]);
        process_event_batch(&mut app, up, 16, || Ok(queued.pop_front())).unwrap();
        assert_eq!(app.dag_zoom, old_zoom + 4);
        render(&mut app, 100, 40);
        let after = app.connections.scene.graph_transform().unwrap().point(
            world.0 + f64::from(app.geometry.routing.viewport.offset_x),
            world.1 + f64::from(app.geometry.routing.viewport.offset_y),
        );
        assert!((after.0 - f64::from(pointer.0)).abs() <= 0.5);
        assert!((after.1 - f64::from(pointer.1)).abs() <= 0.5);
        assert_eq!(app.dag_selected, 1);
    }

    #[test]
    fn motion_batches_keep_latest_hover_before_button_barrier() {
        let (mut app, _requests) = zoom_batch_app();
        let rect = ratatui::layout::Rect::new(24, 13, 8, 3);
        app.geometry.hits.push(view::Hit {
            rect,
            content: rect,
            target: Target::DagTask(2),
        });
        let outside = batch_mouse(MouseEventKind::Moved, rect.right() + 1, rect.bottom() + 1);
        let inside = batch_mouse(MouseEventKind::Moved, rect.x, rect.y);
        let click = batch_mouse(MouseEventKind::Down(MouseButton::Left), rect.x, rect.y);
        let mut queued = std::collections::VecDeque::from([
            inside.clone(),
            outside.clone(),
            inside,
            click.clone(),
            outside.clone(),
        ]);
        let (_, pending) =
            process_event_batch(&mut app, outside.clone(), 16, || Ok(queued.pop_front())).unwrap();
        assert_eq!(pending, Some(click));
        assert_eq!(app.hovered_task_id, Some(task(3).id));
        assert_eq!(app.dag_selected, 1);
        assert_eq!(queued.pop_front(), Some(outside));
    }

    #[test]
    fn captured_lane_tracks_latest_position_before_release_not_the_next_gesture() {
        let (mut app, _, _, _) = project_tabs_app();
        app.dashboard_view = DashboardView::Dag;
        app.project_loading = false;
        let rect = ratatui::layout::Rect::new(5, 9, 18, 2);
        app.geometry.dag_headings.push((rect, KanbanAgent::Unassigned));
        click(&mut app, 9, 10);
        let drag = |x, y| batch_mouse(MouseEventKind::Drag(MouseButton::Left), x, y);
        let release = batch_mouse(MouseEventKind::Up(MouseButton::Left), 20, 22);
        let mut moves = std::collections::VecDeque::from([drag(5, 13), drag(20, 22), release.clone(), drag(70, 33)]);
        let (_, barrier) = process_event_batch(&mut app, drag(8, 13), 16, || Ok(moves.pop_front())).unwrap();
        assert_eq!(app.graph_lanes.displacement(), Some((11, 12)));
        assert_eq!(barrier, Some(release));
        assert_eq!(moves.pop_front(), Some(drag(70, 33)));
        process_event_batch(&mut app, barrier.unwrap(), 16, || Ok(None)).unwrap();
        assert!(!app.graph_lanes.captured());
    }

    #[test]
    fn form_input_is_not_drained_as_dag_zoom() {
        let (mut app, _requests) = app(false);
        app.dashboard_view = DashboardView::Dag;
        app.connections.scene.enabled = true;
        let before = app.dag_zoom;
        process_event_batch(
            &mut app,
            batch_mouse(MouseEventKind::ScrollDown, 24, 13),
            16,
            || panic!("form scrolling must remain a rendering barrier"),
        )
        .unwrap();
        assert_eq!(app.dag_zoom, before);
        assert!(!app.form.as_ref().unwrap().follow_focus);
    }

    #[test]
    fn blank_pan_batch_preserves_threshold_history_and_release_barrier() {
        let (mut app, _requests) = zoom_batch_app();
        app.geometry.dag_min_pan_x = 0;
        app.geometry.dag_max_pan_x = 100;
        app.geometry.dag_min_pan_y = 0;
        app.geometry.dag_max_pan_y = 100;
        app.dag_drag = Some(DagDrag {
            start_x: 40,
            start_y: 20,
            start_pan_x: 10,
            start_pan_y: 10,
            panning: false,
        });
        let drag = |x| batch_mouse(MouseEventKind::Drag(MouseButton::Left), x, 20);
        let release = batch_mouse(MouseEventKind::Up(MouseButton::Left), 41, 20);
        let later = drag(60);
        let mut queued = std::collections::VecDeque::from([
            drag(50),
            drag(40),
            drag(41),
            release.clone(),
            later.clone(),
        ]);
        let (_, pending) =
            process_event_batch(&mut app, drag(41), 16, || Ok(queued.pop_front())).unwrap();
        assert_eq!(pending, Some(release));
        // Crossing the threshold then returning within one cell is still a pan.
        assert_eq!((app.dag_pan_x, app.dag_pan_y), (9, 10));
        assert_eq!(queued.pop_front(), Some(later));
        assert!(queued.is_empty());
        process_event_batch(&mut app, pending.unwrap(), 16, || {
            panic!("release must remain an input barrier")
        })
        .unwrap();
        assert_eq!((app.dag_pan_x, app.dag_pan_y), (9, 10));
    }

    #[test]
    fn one_way_wheel_zoom_rebases_a_captured_pan_and_resize_ends_it() {
        let (mut app, requests) = zoom_batch_app();
        app.tasks = (1..=100).map(task).collect();
        app.dag_pan_y = 30;
        render(&mut app, 100, 40);
        let viewport = app.geometry.dag;
        let blank = |x, y| !app.geometry.dag_heading_at(x, y)
            && !view::contains(app.geometry.details, x, y)
            && app.geometry.target(x, y).is_none();
        let y = viewport.y + viewport.height / 2;
        let x = (viewport.x + viewport.width / 5..viewport.x + viewport.width / 2)
            .find(|&x| blank(x, y) && blank(x, y - 4))
            .expect("off-center blank canvas and motion within the graph");
        let tasks = app.tasks.clone();
        let drive = |app: &mut App, event| {
            process_event_batch(app, event, 16, || Ok(None)).unwrap();
        };
        let left = MouseButton::Left;
        drive(&mut app, batch_mouse(MouseEventKind::Down(left), x, y));
        assert!(app.dag_drag.is_some(), "press must arm blank-canvas capture");
        let selection = app.selected_task().map(|task| task.id);
        drive(&mut app, batch_mouse(MouseEventKind::Drag(left), x, y - 4));
        assert!(app.dag_drag.is_some_and(|drag| drag.panning));
        render(&mut app, 100, 40);
        let before_y = app.dag_pan_y;
        let before_zoom = app.dag_zoom;
        drive(&mut app, batch_mouse(MouseEventKind::ScrollUp, x, y - 4));
        render(&mut app, 100, 40);
        assert_eq!(app.dag_zoom, before_zoom + 1);
        assert_ne!(view::dag_scale(app.dag_zoom).fract(), 0.0);
        let anchored = (app.dag_pan_x, app.dag_pan_y);
        assert_ne!(anchored.1, before_y, "the wheel must change this pan");
        drive(&mut app, batch_mouse(MouseEventKind::Drag(left), x, y - 4));
        assert_eq!((app.dag_pan_x, app.dag_pan_y), anchored);
        drive(&mut app, batch_mouse(MouseEventKind::Drag(left), x, y - 5));
        assert_eq!((app.dag_pan_x, app.dag_pan_y), (anchored.0, anchored.1 + 1));
        drive(&mut app, Event::Resize(98, 39));
        assert!(app.dag_drag.is_none());
        render(&mut app, 98, 39);
        let resized = (app.dag_pan_x, app.dag_pan_y);
        drive(&mut app, batch_mouse(MouseEventKind::Drag(left), x, y - 7));
        drive(&mut app, batch_mouse(MouseEventKind::Up(left), x, y - 7));
        assert_eq!((app.dag_pan_x, app.dag_pan_y), resized);
        assert_eq!(app.tasks, tasks);
        assert_eq!(app.selected_task().map(|task| task.id), selection);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn static_graph_acks_equal_reads_but_presents_real_changes() {
        let (mut app, requests) = zoom_batch_app();
        app.tasks = (1..=100).map(task).collect();
        render(&mut app, 100, 40);
        let mut list = TaskList {
            tasks: app.tasks.clone(),
            managed_agents: app.managed_agents.clone(),
            default_model: app.default_model.clone(),
            ordering_version: app.ordering_version,
            afk_deletions: Vec::new(),
        };
        let queue = app.queue.clone();
        let send = app.update_sender.clone();
        send.send(Update::NativeTodos(Ok(herdr_trackr::todos::TodoLists { lists: Vec::new() }))).unwrap();
        assert!(app.receive(), "first Todo read is not a no-op");
        let activity = |queue: QueueState| interventions::Activity {
            questions: Ok(Vec::new()),
            snapshots: Ok(vec![interventions::ActivitySnapshot {
                project: app.projects[0].clone(),
                queue,
                tasks: Vec::new(),
                managed_agents: Vec::new(),
                task_numbers: Vec::new(),
                generations: serde_json::json!({"generations":[]}),
                decisions: serde_json::json!({"decisions":[]}),
            }]),
        };
        let idle = activity(queue.clone());
        let playing = QueueState { playing: true, ..queue.clone() };
        let running = activity(playing.clone());
        send.send(Update::ProjectActivity(1, idle)).unwrap();
        assert!(app.receive(), "first project status must draw");
        app.connections.selected = Some("exact route".into());
        app.connections.connections = vec![serde_json::json!({"id":"exact route"})];
        let cycle = |app: &mut App, serial| {
            app.refresh_pending = true;
            app.hierarchy_pending = true;
            app.project_activity_pending = true;
            app.connections.refresh(&app.work);
            let mut reads = 0;
            for request in requests.try_iter() {
                let update = match request {
                    Work::Connection(request) => Update::Connection(connection::Response {
                        result: Ok(match request.purpose {
                            connection::Purpose::Defaults => serde_json::json!({
                                "code_directory":"/disposable", "max_traversals":300, "timeout_seconds":1000
                            }),
                            connection::Purpose::Connections => serde_json::json!({"connections":app.connections.connections}),
                            connection::Purpose::Decisions => serde_json::json!({"decisions":[]}),
                            _ => panic!("unexpected connection read"),
                        }),
                        purpose: request.purpose,
                    }),
                    _ => panic!("unexpected static poll request"),
                };
                reads += 1;
                send.send(update).unwrap();
            }
            assert!(reads >= 2, "connection and decision listings must accept another poll");
            send.send(Update::Snapshot(Ok(list.clone()), Ok(queue.clone()))).unwrap();
            send.send(Update::Hierarchy(app.focus_sync.epoch, Ok(app.hierarchy.clone()))).unwrap();
            send.send(Update::NativeTodos(Ok(herdr_trackr::todos::TodoLists { lists: Vec::new() }))).unwrap();
            send.send(Update::ProjectActivity(serial, interventions::Activity {
                questions: Ok(Vec::new()),
                snapshots: Ok(Vec::new()),
            })).unwrap();
            app.receive()
        };
        assert!(cycle(&mut app, 2), "initial connection defaults still settle visibly");
        assert!(!cycle(&mut app, 3));
        assert!(!cycle(&mut app, 4));
        assert!(!app.refresh_pending && !app.hierarchy_pending && !app.project_activity_pending);
        assert_eq!(app.connections.selected.as_deref(), Some("exact route"));
        assert!(!view::continuous_animation_active(&app), "an offscreen selected route is not an animation");
        list.tasks[0].title = "Updated visible task".into();
        send.send(Update::Snapshot(Ok(list.clone()), Ok(queue.clone()))).unwrap();
        assert!(app.receive());
        assert_eq!(app.tasks[0].title, "Updated visible task");
        let last = list.tasks.len() - 1;
        assert!(!app.geometry.hits.iter().any(|hit| matches!(hit.target, Target::DagTask(i) if i == last)));
        list.tasks[last].status = Status::Done;
        send.send(Update::Snapshot(Ok(list.clone()), Ok(queue.clone()))).unwrap();
        assert!(app.receive(), "offscreen status changes can invalidate layout");
        assert_eq!(app.tasks[last].status, Status::Done);
        send.send(Update::Snapshot(Ok(list), Ok(playing))).unwrap();
        send.send(Update::ProjectActivity(5, running)).unwrap();
        assert!(app.receive());
        assert!(app.queue.playing);
        assert_eq!(app.project_activity[&app.project_id.unwrap()], ProjectActivity::Running);
        send.send(Update::NativeTodos(Err("offline fixture".into()))).unwrap();
        assert!(app.receive());
        assert!(app.message.contains("offline fixture"));
    }

    #[test]
    fn synchronized_clear_restores_unchanged_cells_without_discarding_the_current_frame() {
        use ratatui::{backend::Backend, layout::Rect, widgets::Paragraph};

        let mut terminal = Terminal::new(TestBackend::new(12, 2)).unwrap();
        let render = |frame: &mut ratatui::Frame, text| {
            frame.render_widget(Paragraph::new(text), Rect::new(0, 0, 12, 1));
        };
        terminal.draw(|frame| render(frame, "Alpha")).unwrap();
        // Simulate an image replacing the physical terminal cells while
        // Ratatui still has its last submitted text in the previous buffer.
        terminal.backend_mut().clear().unwrap();
        terminal.try_draw_with_clear(|frame| {
            render(frame, "Alpha Beta");
            Ok::<_, std::io::Error>(true)
        }).unwrap();
        let actual: String = (0..10).map(|x| terminal.backend().buffer()[(x, 0)].symbol()).collect();
        assert_eq!(actual, "Alpha Beta");
    }

    #[test]
    fn redraw_schedule_throttles_animations_without_delaying_immediate_updates() {
        let cadence = Duration::from_millis(MENU_REPAINT_MS);

        assert!(!redraw_due(false, true, cadence - Duration::from_millis(1)));
        assert!(redraw_due(false, true, cadence));
        assert!(!redraw_due(false, false, cadence));
        assert!(redraw_due(true, false, Duration::ZERO));
    }

    #[test]
    fn fullscreen_pan_deadline_tracks_presentation_not_the_latest_mouse_event() {
        let start = Instant::now();
        let pan = Some(InputBatch::DagPan(KeyModifiers::NONE));
        let mut redraw = RedrawSchedule::default();
        redraw.request(pan);
        assert_eq!(redraw.wait(start), Some(Duration::ZERO));
        redraw.presented(start, LARGE_PAN_PIXELS);
        for elapsed in [3, 8, 14] {
            let elapsed = Duration::from_millis(elapsed);
            redraw.request(pan);
            assert_eq!(redraw.wait(start + elapsed), Some(PAN_FRAME_INTERVAL - elapsed));
        }
        assert_eq!(redraw.wait(start + PAN_FRAME_INTERVAL), Some(Duration::ZERO));
        // A button release or other action must see the last camera without
        // waiting for the timer, even if another pan report is queued.
        assert!(redraw.input_barrier(None));
        redraw.request(pan);
        assert_eq!(redraw.wait(start), Some(Duration::ZERO));
        redraw.presented(start, LARGE_PAN_PIXELS);
        redraw.request(pan);
        assert_eq!(redraw.wait(start), Some(Duration::ZERO));
        redraw.presented(start, LARGE_PAN_PIXELS - 1);
        redraw.request(pan);
        assert_eq!(redraw.wait(start), Some(Duration::ZERO));
    }

    #[test]
    fn tab_wheel_pacing_processes_credit_without_extending_the_frame_deadline() {
        let (mut app, _requests, _, _) = project_tabs_app();
        app.geometry.project_tabs = ratatui::layout::Rect::new(10, 2, 40, 3);
        app.project_tab_scroll.maximum = 8;
        let wheel = batch_mouse(MouseEventKind::ScrollRight, 12, 3);
        let batch = InputBatch::for_event(&app, &wheel);
        let start = Instant::now();
        let mut redraw = RedrawSchedule::default();
        redraw.presented(start, 0);
        for (milliseconds, offset, half_cell) in [(1, 1, true), (6, 3, false), (11, 4, true)] {
            let (quit, pending) =
                process_event_batch(&mut app, wheel.clone(), INPUT_BATCH_LIMIT, || Ok(None))
                    .unwrap();
            assert!(!quit);
            assert!(pending.is_none());
            redraw.request(batch);
            assert_eq!(app.project_tab_scroll.offset, offset);
            assert_eq!(app.project_tab_scroll.half_cell, half_cell);
            assert_eq!(
                redraw.wait(start + Duration::from_millis(milliseconds)),
                Some(Duration::from_millis(16 - milliseconds))
            );
        }
        assert_eq!(
            redraw.wait(start + TAB_FRAME_INTERVAL),
            Some(Duration::ZERO)
        );
        redraw.presented(start + TAB_FRAME_INTERVAL, 0);
        assert_eq!(redraw.wait(start + TAB_FRAME_INTERVAL), None);
        redraw.request(batch);
        assert_eq!(
            redraw.wait(start + TAB_FRAME_INTERVAL * 2),
            Some(Duration::ZERO),
            "a slow frame must not add another interval after it finishes"
        );
    }

    #[test]
    fn pending_tab_wheels_present_before_reversal_pointer_and_action_barriers() {
        let (mut app, _requests, _, _) = project_tabs_app();
        app.geometry.project_tabs = ratatui::layout::Rect::new(10, 2, 40, 3);
        let wheel = batch_mouse(MouseEventKind::ScrollRight, 12, 3);
        let batch = InputBatch::for_event(&app, &wheel);
        let start = Instant::now();
        for barrier in [
            batch_mouse(MouseEventKind::ScrollLeft, 12, 3),
            batch_mouse(MouseEventKind::ScrollRight, 13, 3),
            batch_mouse(MouseEventKind::Down(MouseButton::Left), 12, 3),
            Event::Resize(90, 30),
        ] {
            let mut redraw = RedrawSchedule::default();
            redraw.presented(start, 0);
            redraw.request(batch);
            assert!(!redraw.input_barrier(batch));
            assert_eq!(
                redraw.wait(start + Duration::from_millis(5)),
                Some(Duration::from_millis(11))
            );
            assert!(redraw.input_barrier(InputBatch::for_event(&app, &barrier)));
            assert_eq!(
                redraw.wait(start + Duration::from_millis(5)),
                Some(Duration::ZERO),
                "the next action must see freshly presented hit geometry"
            );
            redraw.request(batch);
            assert_eq!(
                redraw.wait(start + Duration::from_millis(5)),
                Some(Duration::ZERO)
            );
        }
    }

    #[test]
    fn network_updates_override_pending_tab_wheel_presentation() {
        let (mut app, _requests, first, second) = project_tabs_app();
        app.geometry.project_tabs = ratatui::layout::Rect::new(10, 2, 40, 3);
        let batch = InputBatch::for_event(&app, &batch_mouse(MouseEventKind::ScrollRight, 12, 3));
        let start = Instant::now();
        let mut redraw = RedrawSchedule::default();
        redraw.presented(start, 0);
        redraw.request(batch);
        assert_eq!(
            redraw.wait(start + Duration::from_millis(5)),
            Some(Duration::from_millis(11))
        );
        app.update_sender
            .send(Update::ProjectMembership(Ok(ProjectChanges {
                revision: uuid::Uuid::from_u128(61),
                error: None,
                listing: ProjectList {
                    projects: vec![Project {
                        id: first,
                        name: "Renamed while scrolling".into(),
                        max_parallel_tasks: 1,
                        max_agents: 16,
                        workspace_binding: Default::default(),
                    }],
                    selected_project_id: Some(second),
                },
            })))
            .unwrap();
        if app.receive() {
            redraw.request(None);
        }
        assert_eq!(app.projects[0].name, "Renamed while scrolling");
        assert_eq!(
            redraw.wait(start + Duration::from_millis(5)),
            Some(Duration::ZERO)
        );
        redraw.request(batch);
        assert_eq!(
            redraw.wait(start + Duration::from_millis(5)),
            Some(Duration::ZERO),
            "later wheel input cannot delay a network-triggered redraw"
        );
    }

    #[test]
    fn orchestrate_control_and_o_shortcut_open_dedicated_form() {
        let (mut app, _requests) = app(false);
        app.form = None;
        render(&mut app, 140, 30);
        let x = |target: fn(&Target) -> bool| {
            app.geometry
                .hits
                .iter()
                .find(|hit| target(&hit.target))
                .unwrap()
                .rect
                .x
        };
        let delete = x(|target| matches!(target, Target::Delete));
        let orchestrate = x(|target| matches!(target, Target::ListMaker));
        let refresh = x(|target| matches!(target, Target::Refresh));
        assert!(delete < orchestrate && orchestrate < refresh);

        let rect = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::ListMaker))
            .unwrap()
            .rect;
        click(&mut app, rect.x + 1, rect.y + 1);
        let form = app.form.as_ref().unwrap();
        assert!(form.is_list_maker());
        assert!(form.fields().contains(&Field::Usage));
        app.form = None;
        key(&mut app, KeyCode::Char('O'));
        assert!(app.form.as_ref().unwrap().is_list_maker());
    }

    #[test]
    fn board_menu_hover_tracks_every_button_boundary_and_clears_for_forms() {
        let (mut app, _requests) = app(false);
        app.form = None;
        render(&mut app, 140, 30);
        let controls: [(fn(&Target) -> bool, MenuHover); 10] = [
            (
                |target| matches!(target, Target::KanbanTab),
                MenuHover::Dashboard(DashboardView::Kanban),
            ),
            (
                |target| matches!(target, Target::DagTab),
                MenuHover::Dashboard(DashboardView::Dag),
            ),
            (
                |target| matches!(target, Target::New),
                MenuHover::Toolbar(ToolbarHover::New),
            ),
            (
                |target| matches!(target, Target::Connect),
                MenuHover::Toolbar(ToolbarHover::Connect),
            ),
            (
                |target| matches!(target, Target::Edit),
                MenuHover::Toolbar(ToolbarHover::Edit),
            ),
            (
                |target| matches!(target, Target::Duplicate),
                MenuHover::Toolbar(ToolbarHover::Duplicate),
            ),
            (
                |target| matches!(target, Target::Delete),
                MenuHover::Toolbar(ToolbarHover::Delete),
            ),
            (
                |target| matches!(target, Target::ListMaker),
                MenuHover::Toolbar(ToolbarHover::ListMaker),
            ),
            (
                |target| matches!(target, Target::Refresh),
                MenuHover::Toolbar(ToolbarHover::Refresh),
            ),
            (
                |target| matches!(target, Target::Play),
                MenuHover::Toolbar(ToolbarHover::Play),
            ),
        ];

        for (matches_target, expected) in controls {
            if expected == MenuHover::Toolbar(ToolbarHover::Duplicate) {
                app.tasks[0].status = Status::Done;
                app.column = 2;
            }
            let rect = app
                .geometry
                .hits
                .iter()
                .find(|hit| matches_target(&hit.target))
                .unwrap()
                .rect;
            move_mouse(&mut app, rect.x, rect.y);
            assert_eq!(app.menu_hovered, Some(expected));
            // The shared divider belongs to the following segment.
            move_mouse(&mut app, rect.right() - 2, rect.bottom() - 1);
            assert_eq!(app.menu_hovered, Some(expected));
            move_mouse(&mut app, rect.x, rect.bottom());
            assert_ne!(app.menu_hovered, Some(expected));
        }

        let rect = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::ListMaker))
            .unwrap()
            .rect;
        move_mouse(&mut app, rect.x, rect.y);
        assert_eq!(
            app.menu_hovered,
            Some(MenuHover::Toolbar(ToolbarHover::ListMaker))
        );
        key(&mut app, KeyCode::Char('O'));
        assert!(app.form.as_ref().unwrap().is_list_maker());
        assert_eq!(app.menu_hovered, None);
    }

    #[test]
    fn toolbar_hover_requires_the_same_state_as_each_action() {
        let (mut app, requests) = app(false);
        app.form = None;
        render(&mut app, 140, 30);
        let toolbar_rect = |app: &App, matches_target: fn(&Target) -> bool| {
            app.geometry
                .hits
                .iter()
                .find(|hit| matches_target(&hit.target))
                .unwrap()
                .rect
        };
        let new_task = toolbar_rect(&app, |target| matches!(target, Target::New));
        let edit = toolbar_rect(&app, |target| matches!(target, Target::Edit));
        let duplicate = toolbar_rect(&app, |target| matches!(target, Target::Duplicate));
        let delete = toolbar_rect(&app, |target| matches!(target, Target::Delete));
        let list_maker = toolbar_rect(&app, |target| matches!(target, Target::ListMaker));
        let refresh = toolbar_rect(&app, |target| matches!(target, Target::Refresh));
        let play = toolbar_rect(&app, |target| matches!(target, Target::Play));

        app.busy = true;
        for rect in [new_task, edit, duplicate, delete, list_maker, refresh, play] {
            move_mouse(&mut app, rect.x, rect.y);
            assert_eq!(app.menu_hovered, None);
        }

        app.busy = false;
        for (rect, expected) in [
            (new_task, ToolbarHover::New),
            (list_maker, ToolbarHover::ListMaker),
            (refresh, ToolbarHover::Refresh),
        ] {
            move_mouse(&mut app, rect.x, rect.y);
            assert_eq!(app.menu_hovered, Some(MenuHover::Toolbar(expected)));
        }

        move_mouse(&mut app, edit.x, edit.y);
        assert_eq!(
            app.menu_hovered,
            Some(MenuHover::Toolbar(ToolbarHover::Edit))
        );
        move_mouse(&mut app, delete.x, delete.y);
        assert_eq!(
            app.menu_hovered,
            Some(MenuHover::Toolbar(ToolbarHover::Delete))
        );
        move_mouse(&mut app, duplicate.x, duplicate.y);
        assert_eq!(
            app.menu_hovered,
            Some(MenuHover::Toolbar(ToolbarHover::Duplicate))
        );

        app.tasks[0].execution_state = ExecutionState::Running;
        move_mouse(&mut app, duplicate.x, duplicate.y);
        assert_eq!(
            app.menu_hovered,
            Some(MenuHover::Toolbar(ToolbarHover::Duplicate))
        );
        move_mouse(&mut app, edit.x, edit.y);
        assert_eq!(app.menu_hovered, None);
        app.tasks[0].execution_state = ExecutionState::Idle;

        move_mouse(&mut app, play.x, play.y);
        assert_eq!(
            app.menu_hovered,
            Some(MenuHover::Toolbar(ToolbarHover::Play))
        );
        app.playback_ready = false;
        move_mouse(&mut app, play.x, play.y);
        assert_eq!(app.menu_hovered, None);
        app.playback_ready = true;

        app.tasks.clear();
        for rect in [edit, duplicate, delete] {
            move_mouse(&mut app, rect.x, rect.y);
            assert_eq!(app.menu_hovered, None);
        }

        let mut done = task(2);
        done.status = Status::Done;
        app.tasks.push(done);
        app.column = 2;
        for (rect, expected) in [
            (edit, ToolbarHover::Edit),
            (duplicate, ToolbarHover::Duplicate),
            (delete, ToolbarHover::Delete),
        ] {
            move_mouse(&mut app, rect.x, rect.y);
            assert_eq!(app.menu_hovered, Some(MenuHover::Toolbar(expected)));
        }
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn form_menu_hover_maps_only_selectable_boxes_without_mutating_the_draft() {
        let (mut app, requests) = app(false);
        {
            let form = app.form.as_mut().unwrap();
            form.title.text = "Ready to save".into();
            form.focus = Field::Description;
            assign_form_owner(form);
            assert_eq!(form.validation(), None);
        }
        render(&mut app, 140, 70);
        let draft_before = format!("{:?}", app.form.as_ref().unwrap());
        let hits = app.geometry.hits.clone();
        let mut saw_task_kind = false;
        let mut saw_selector = false;
        let mut saw_arrow = false;
        let mut saw_input = false;
        let mut saw_save = false;
        let mut saw_cancel = false;

        for hit in hits {
            let expected = match &hit.target {
                Target::TaskKind(kind) => {
                    saw_task_kind = true;
                    Some(MenuHover::TaskKind(*kind))
                }
                Target::Field(field)
                    if app
                        .form
                        .as_ref()
                        .is_some_and(|form| form.input(*field).is_none()) =>
                {
                    saw_selector = true;
                    Some(MenuHover::Selector(*field))
                }
                Target::Arrow(field, forward) => {
                    saw_arrow = true;
                    Some(MenuHover::Arrow(*field, *forward))
                }
                Target::Save => {
                    saw_save = true;
                    Some(MenuHover::Save)
                }
                Target::Cancel => {
                    saw_cancel = true;
                    Some(MenuHover::Cancel)
                }
                Target::Input { .. } => {
                    saw_input = true;
                    None
                }
                _ => None,
            };
            if expected.is_some() || matches!(&hit.target, Target::Input { .. } | Target::Field(_))
            {
                move_mouse(&mut app, hit.rect.x, hit.rect.y);
                assert_eq!(app.menu_hovered, expected, "{:?}", hit.target);
            }
        }

        assert!(saw_task_kind && saw_selector && saw_arrow && saw_input && saw_save && saw_cancel);
        assert_eq!(format!("{:?}", app.form.as_ref().unwrap()), draft_before);
        assert!(requests.try_recv().is_err());

        move_mouse(&mut app, 0, 0);
        assert_eq!(app.menu_hovered, None);
        assert_eq!(format!("{:?}", app.form.as_ref().unwrap()), draft_before);
    }

    #[test]
    fn invalid_save_and_busy_form_controls_never_hover() {
        let (mut app, requests) = app(false);
        assert!(app.form.as_ref().unwrap().validation().is_some());
        render(&mut app, 100, 40);
        let save = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Save))
            .unwrap()
            .rect;
        move_mouse(&mut app, save.x, save.y);
        assert_eq!(app.menu_hovered, None);
        assert!(app.form.as_ref().unwrap().error.is_empty());
        click(&mut app, save.x, save.y);
        let form = app.form.as_ref().unwrap();
        assert_eq!(form.error, form.validation().unwrap());
        assert_ne!(form.focus, Field::Save);
        assert!(requests.try_recv().is_err());

        let cancel = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Cancel))
            .unwrap()
            .rect;
        app.busy = true;
        move_mouse(&mut app, cancel.x, cancel.y);
        assert_eq!(app.menu_hovered, None);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn board_movement_is_visual_only_and_excluded_surfaces_clear_hover() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks.push(task(2));
        app.selected[0] = 1;
        app.detail_scroll = 7;
        render(&mut app, 100, 30);
        let selected_before = app.selected;
        let column_before = app.column;
        let scroll_before = app.detail_scroll;
        let task_before = app.selected_task().unwrap().id;

        let task_hit = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, 0)))
            .unwrap()
            .clone();
        app.set_menu_hover(Some(MenuHover::Toolbar(ToolbarHover::New)));
        move_mouse(&mut app, task_hit.rect.x, task_hit.rect.y);
        assert_eq!(app.menu_hovered, None);

        for rect in [app.geometry.columns[1], app.geometry.details] {
            move_mouse(
                &mut app,
                rect.x + rect.width.saturating_sub(1) / 2,
                rect.y + rect.height.saturating_sub(1) / 2,
            );
            assert_eq!(app.menu_hovered, None);
        }
        assert_eq!(app.selected, selected_before);
        assert_eq!(app.column, column_before);
        assert_eq!(app.detail_scroll, scroll_before);
        assert_eq!(app.selected_task().unwrap().id, task_before);
        assert!(requests.try_recv().is_err());

        let new_task = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::New))
            .unwrap()
            .rect;
        app.menu_repaint = Instant::now() - Duration::from_secs(1);
        move_mouse(&mut app, new_task.x, new_task.y);
        assert!(app.menu_repaint.elapsed() < Duration::from_millis(100));
        key(&mut app, KeyCode::Up);
        assert_eq!(app.selected[0], 0);
        assert_eq!(app.column, 0);
        app.menu_repaint = Instant::now() - Duration::from_secs(1);
        move_mouse(&mut app, task_hit.rect.x, task_hit.rect.y);
        assert_eq!(app.menu_hovered, None);
        assert!(app.menu_repaint.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn selector_keyboard_behavior_remains_independent_from_hover() {
        let (mut app, _requests) = app(false);
        app.models.push(Model {
            selector: "provider/alternate".into(),
            name: "Alternate".into(),
        });
        app.form.as_mut().unwrap().focus = Field::Model;
        render(&mut app, 120, 50);
        let arrow = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Arrow(Field::Model, true)))
            .unwrap()
            .rect;
        move_mouse(&mut app, arrow.x, arrow.y);
        let hover_before = app.menu_hovered;
        key(&mut app, KeyCode::Right);
        assert_eq!(app.form.as_ref().unwrap().stop(), form::FormStop::Field(Field::Model));
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.form.as_ref().unwrap().model.as_deref(), Some("provider/model"));
        app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert_eq!(
            app.form.as_ref().unwrap().model.as_deref(),
            Some("provider/alternate")
        );
        assert_eq!(app.form.as_ref().unwrap().focus, Field::Model);
        assert_eq!(app.menu_hovered, hover_before);
    }

    #[test]
    fn held_arrows_reach_long_form_numeric_buttons_and_footer_without_redraw_or_tab() {
        let (mut app, requests) = app(false);
        app.form.as_mut().unwrap().task_kind = TaskKind::AgenticLoop;
        app.form.as_mut().unwrap().time_limit_minutes = 5;
        render(&mut app, 40, 16);
        for _ in 0..40 {
            if app.form.as_ref().unwrap().focus == Field::TimeLimit {
                break;
            }
            key(&mut app, KeyCode::Down);
        }
        assert_eq!(app.form.as_ref().unwrap().focus, Field::TimeLimit);
        key(&mut app, KeyCode::Right);
        assert_eq!(app.form.as_ref().unwrap().time_limit_minutes, 5);
        key(&mut app, KeyCode::Char('>'));
        assert_eq!(app.form.as_ref().unwrap().time_limit_minutes, 15);
        for _ in 0..100 {
            key(&mut app, KeyCode::Down);
        }
        assert_eq!(app.form.as_ref().unwrap().stop(), form::FormStop::Field(Field::Cancel));
        assert!(!app.geometry.form_stops.iter().any(|(stop, _)| *stop == form::FormStop::Field(Field::Save)));
        key(&mut app, KeyCode::Enter);
        assert!(
            app.form.is_none(),
            "footer Cancel must activate after held Down"
        );
        assert!(
            requests.try_recv().is_err(),
            "navigation and cancelling cannot submit"
        );
    }

    #[test]
    fn delete_confirmation_hover_is_action_free_and_clears_at_page_boundaries() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks[0].status = Status::Doing;
        let mut hovered_task = task(2);
        hovered_task.status = Status::Doing;
        let hovered_id = hovered_task.id;
        app.tasks.push(hovered_task);
        app.column = 1;
        render(&mut app, 90, 24);
        let task_rect = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(1, 1)))
            .unwrap()
            .rect;
        let selected_before = app.selected_task().unwrap().id;
        move_mouse(&mut app, task_rect.x, task_rect.y);
        assert_eq!(app.hovered_task_id, Some(hovered_id));
        assert!(view::continuous_animation_active(&app));
        key(&mut app, KeyCode::Delete);
        assert!(app.deleting.is_some());
        assert_eq!(app.hovered_task_id, None);
        assert_eq!(app.menu_hovered, None);
        assert_eq!(app.selected_task().unwrap().id, selected_before);
        assert!(requests.try_recv().is_err());

        render(&mut app, 90, 24);
        let controls: [(fn(&Target) -> bool, MenuHover); 2] = [
            (
                |target: &Target| matches!(target, Target::ConfirmDelete),
                MenuHover::ConfirmDelete,
            ),
            (
                |target: &Target| matches!(target, Target::CancelDelete),
                MenuHover::CancelDelete,
            ),
        ];
        for (target, expected) in controls {
            let rect = app
                .geometry
                .hits
                .iter()
                .find(|hit| target(&hit.target))
                .unwrap()
                .rect;
            move_mouse(&mut app, rect.x, rect.y);
            assert_eq!(app.menu_hovered, Some(expected));
            assert!(requests.try_recv().is_err());
        }
        key(&mut app, KeyCode::Char('n'));
        assert!(app.deleting.is_none());
        assert_eq!(app.menu_hovered, None);
        render(&mut app, 90, 24);
        assert_eq!(app.hovered_task_id, None);
        assert_eq!(app.selected_task().unwrap().id, selected_before);

        app.request_delete();
        render(&mut app, 90, 24);
        let confirm = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::ConfirmDelete))
            .unwrap()
            .rect;
        move_mouse(&mut app, confirm.x, confirm.y);
        key(&mut app, KeyCode::Enter);
        assert!(app.busy);
        assert!(matches!(requests.try_recv().unwrap(), Work::Delete(_)));
        move_mouse(&mut app, confirm.x, confirm.y);
        assert_eq!(app.menu_hovered, None);
    }

    #[test]
    fn form_entry_cancel_and_successful_save_or_list_generation_clear_hover() {
        for shortcut in [KeyCode::Char('n'), KeyCode::Char('e'), KeyCode::Char('o')] {
            let (mut entry_app, _requests) = app(false);
            entry_app.form = None;
            let hovered_id = task(2).id;
            entry_app.tasks.push(task(2));
            render(&mut entry_app, 90, 24);
            let task_rect = entry_app
                .geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::Task(0, 1)))
                .unwrap()
                .rect;
            let selected_before = entry_app.selected_task().unwrap().id;
            move_mouse(&mut entry_app, task_rect.x, task_rect.y);
            assert_eq!(entry_app.hovered_task_id, Some(hovered_id));
            assert!(view::continuous_animation_active(&entry_app));

            key(&mut entry_app, shortcut);
            assert!(entry_app.form.is_some());
            assert_eq!(entry_app.hovered_task_id, None);
            assert_eq!(entry_app.menu_hovered, None);
            assert_eq!(entry_app.selected_task().unwrap().id, selected_before);

            key(&mut entry_app, KeyCode::Esc);
            assert!(entry_app.form.is_none());
            render(&mut entry_app, 90, 24);
            assert_eq!(entry_app.hovered_task_id, None);
            assert_eq!(entry_app.selected_task().unwrap().id, selected_before);
        }

        let (mut save_app, _requests) = app(false);
        let snapshot = Box::new(save_app.form.as_ref().unwrap().clone());
        save_app.set_menu_hover(Some(MenuHover::Save));
        save_app.busy = true;
        save_app
            .update_sender
            .send(Update::Saved(snapshot, Ok(task(20))))
            .unwrap();
        save_app.receive();
        assert!(save_app.form.is_none());
        assert_eq!(save_app.menu_hovered, None);

        let (mut generation_app, _requests) = app(false);
        generation_app.form = None;
        generation_app.orchestrate();
        let snapshot = Box::new(generation_app.form.as_ref().unwrap().clone());
        generation_app.set_menu_hover(Some(MenuHover::TaskKind(
            TaskKind::PromptUserToCompleteTask,
        )));
        generation_app.busy = true;
        generation_app
            .update_sender
            .send(Update::ListGenerated(
                snapshot,
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(30)],
                    afk_deletions: Vec::new(),
                }),
            ))
            .unwrap();
        generation_app.receive();
        assert!(generation_app.form.is_none());
        assert_eq!(generation_app.menu_hovered, None);
    }

    #[test]
    fn orchestrate_waits_for_the_opening_revision_and_retains_verbatim_goals() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.orchestrate();
        let Some(Work::ReadOrchestrateGoals(id, first)) = requests.try_recv().ok() else { panic!("expected goals read") };
        app.paste("ignore before load");
        assert!(app.form.as_ref().unwrap().goals.as_ref().unwrap().input.text.is_empty());
        assert_eq!(
            app.form
                .as_ref()
                .unwrap()
                .preference(TaskKind::PromptUserToCompleteTask),
            0
        );
        app.form.as_mut().unwrap().focus =
            Field::TaskPreference(TaskKind::PromptUserToCompleteTask);
        render(&mut app, 80, 30);
        app.form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.orchestrate_preferences.prompt_user_to_complete_task, 0);
        app.form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert_eq!(app.orchestrate_preferences.prompt_user_to_complete_task, 1);
        app.form = None;
        app.orchestrate();
        let session = std::iter::from_fn(|| requests.try_recv().ok()).find_map(|work| match work {
            Work::ReadOrchestrateGoals(project, session) if project == id => Some(session),
            _ => None,
        }).unwrap();
        let send = |app: &App, session, revision, text: &str| {
            app.update_sender.send(Update::OrchestrateGoals(id, session, Ok(herdr_trackr::types::ProjectGoals {
                revision, goals: text.into(),
            }))).unwrap();
        };
        send(&app, first, 3, "canceled opening");
        app.receive();
        assert_eq!(app.form.as_ref().unwrap().validation(), Some("Loading workspace goals…"));
        send(&app, session, 5, "  Ship\t🎯\n");
        app.receive();
        let form = app.form.as_mut().unwrap();
        assert_eq!(form.preference(TaskKind::PromptUserToCompleteTask), 1);
        assert_eq!(form.focus, Field::WorkspaceGoals);
        assert!(!form.fields().contains(&Field::Title));
        assert!(!form.fields().contains(&Field::Description));
        let goals = form.goals.as_ref().unwrap();
        assert_eq!(goals.base, GoalsBase::Ready(5));
        assert_eq!(goals.input.text, "  Ship\t🎯\n");
        app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.form.as_ref().unwrap().validation(), None, "blank requests graph-informed inference");
        let expected = format!(" \t{}\r\n", "界".repeat(9_996));
        app.paste(&expected);
        app.paste("over limit");
        assert!(app.form.as_ref().unwrap().error.contains("10000"));
        send(&app, session, 6, "late refresh");
        app.receive();
        let form = app.form.as_ref().unwrap();
        assert_eq!(form.goals.as_ref().unwrap().input.text, expected);
        assert_eq!(form.validation(), None);

        app.save();
        assert!(app.busy);
        assert!(app.form.as_ref().unwrap().is_list_maker());
        assert!(
            std::iter::from_fn(|| requests.try_recv().ok())
                .any(|work| matches!(work, Work::GenerateList(form)
                    if form.goals.as_ref().is_some_and(|g| g.base == GoalsBase::Ready(5) && g.input.text == expected)))
        );

        let mut terminal = Terminal::new(TestBackend::new(120, 50)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let save = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Save))
            .unwrap()
            .rect;
        let buffer = terminal.backend().buffer();
        let label = "Orchestrate";
        let label_width = label.len() as u16;
        let label_y = save.y + save.height / 2;
        let label_x = (save.x..=save.right() - label_width)
            .find(|&start| {
                (start..start + label_width)
                    .map(|x| buffer[(x, label_y)].symbol())
                    .collect::<String>()
                    == label
            })
            .expect("busy save button renders the exact Orchestrate label");
        let colors = (label_x..label_x + label_width)
            .map(|x| buffer[(x, label_y)].fg)
            .collect::<Vec<_>>();
        let is_magic_family = |color| match color {
            ratatui::style::Color::Rgb(red, green, blue) => {
                (red == 71 && green == 245 && (158..=245).contains(&blue))
                    || (red == 71 && blue == 245 && (71..=245).contains(&green))
                    || (green == 71 && blue == 245 && (71..=187).contains(&red))
            }
            _ => false,
        };
        assert!(colors.iter().copied().all(is_magic_family));
        assert!(colors.windows(2).any(|pair| pair[0] != pair[1]));
        assert!(colors.iter().any(|color| {
            matches!(
                color,
                ratatui::style::Color::Rgb(158, 71, 245) | ratatui::style::Color::Rgb(187, 71, 245)
            )
        }));
    }

    #[test]
    fn completed_list_closes_form_adds_todos_and_keeps_playback_paused() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.orchestrate();
        app.busy = true;
        app.queue.playing = true;
        let generated = vec![task(40), task(41)];
        app.update_sender
            .send(Update::ListGenerated(
                Box::new(app.form.as_ref().unwrap().clone()),
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: generated.clone(),
                    afk_deletions: Vec::new(),
                }),
            ))
            .unwrap();
        app.receive();
        assert!(app.form.is_none());
        assert!(!app.busy);
        assert!(!app.queue.playing);
        assert!(generated.iter().all(|generated| {
            app.tasks
                .iter()
                .any(|task| task.id == generated.id && task.status == Status::Todo)
        }));
        assert_eq!(
            app.message,
            "Created 2 To-do items. Playback remains paused."
        );
    }

    #[test]
    fn todo_children_keep_indented_column_numbering() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.tasks.clear();
        for (column, status) in [Status::Todo, Status::Doing, Status::Done]
            .into_iter()
            .enumerate()
        {
            let mut first = task(10 + column as u128);
            first.title = format!("First {column}");
            first.status = status;
            let mut meta = task(20 + column as u128);
            meta.title = format!("Meta {column}");
            meta.status = status;
            meta.task_kind = TaskKind::Standard;
            meta.subtasks = vec!["IndexWorkspace".into(), "ImplementChange".into()];
            app.tasks.extend([first, meta]);
        }
        let mut terminal = Terminal::new(TestBackend::new(180, 30)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let screen = (0..30)
            .map(|y| {
                (0..180)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(screen.matches("2a. IndexWorkspace").count(), 3);
        assert_eq!(screen.matches("2b. ImplementChange").count(), 3);
        let meta_hits = app
            .geometry
            .hits
            .iter()
            .filter(|hit| matches!(hit.target, Target::Task(_, 1)))
            .collect::<Vec<_>>();
        assert_eq!(meta_hits.len(), 3);
        assert!(meta_hits.iter().all(|hit| hit.rect.height == 3));
    }

    #[test]
    fn new_and_edit_share_text_navigation_without_hierarchy_creation() {
        for edit in [false, true] {
            let (mut app, _requests) = app(edit);
            app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
            app.paste("Title\r\n界");
            assert_eq!(app.form.as_ref().unwrap().title.text, "Title 界");
            render(&mut app, 70, 25);
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.form.as_ref().unwrap().focus, Field::Description);
            app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
            app.paste("first\nsecond");
            render(&mut app, 70, 25);
            key(&mut app, KeyCode::Home);
            key(&mut app, KeyCode::Up);
            assert_eq!(app.form.as_ref().unwrap().focus, Field::Description);
            key(&mut app, KeyCode::Up);
            assert_eq!(app.form.as_ref().unwrap().focus, Field::Title);
            key(&mut app, KeyCode::Tab);
            app.key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
            key(&mut app, KeyCode::Enter);
            assert_eq!(
                app.form.as_ref().unwrap().description.text,
                "first\nsecond\n"
            );
            key(&mut app, KeyCode::Esc);
            assert!(app.form.is_none());
        }
    }

    #[test]
    fn save_blocks_mutation_preserves_failed_drafts_and_never_repeats_uncertain_writes() {
        let (mut app, requests) = app(false);
        assign_form_owner(app.form.as_mut().unwrap());
        app.paste("Draft");
        render(&mut app, 70, 25);
        key(&mut app, KeyCode::Tab);
        app.paste("line one\n界");
        app.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let Work::Save(snapshot) = requests.try_recv().unwrap() else {
            panic!("save expected")
        };
        app.paste("ignored");
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Backspace);
        app.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(requests.try_recv().is_err());
        assert_eq!(app.form.as_ref().unwrap().description.text, "line one\n界");
        app.update_sender
            .send(Update::Saved(snapshot, Err("Rejected".into())))
            .unwrap();
        app.receive();
        assert!(
            requests
                .try_iter()
                .all(|work| !matches!(work, Work::Save(_)))
        );
        assert!(!app.busy);
        assert_eq!(app.form.as_ref().unwrap().title.text, "Draft");
        assert_eq!(app.form.as_ref().unwrap().description.text, "line one\n界");
        key(&mut app, KeyCode::Left);
        assert_eq!(app.form.as_ref().unwrap().error, "Rejected");
        app.form.as_mut().unwrap().focus = Field::Save;
        render(&mut app, 70, 25);
        key(&mut app, KeyCode::Enter);
        let Work::Save(mut snapshot) = requests.try_recv().unwrap() else {
            panic!("retry expected")
        };
        snapshot.uncertain = true;
        app.update_sender
            .send(Update::Saved(snapshot, Err("Outcome unknown".into())))
            .unwrap();
        app.receive();
        assert!(
            requests
                .try_iter()
                .all(|work| !matches!(work, Work::Save(_)))
        );
        app.form.as_mut().unwrap().focus = Field::Title;
        app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        key(&mut app, KeyCode::Backspace);
        app.paste("Updated draft");
        assert_eq!(app.form.as_ref().unwrap().error, "Outcome unknown");
        app.form.as_mut().unwrap().enter_field(Field::ManagedAgent);
        render(&mut app, 70, 25);
        key(&mut app, KeyCode::Left);
        assert_eq!(app.form.as_ref().unwrap().error, "Outcome unknown");
        app.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(app.form.as_ref().unwrap().focus, Field::ManagedAgent);
        render(&mut app, 70, 25);
        let save = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Save))
            .unwrap()
            .rect;
        click(&mut app, save.x, save.y);
        assert!(requests.try_recv().is_err());
        assert!(!app.busy);
        assert!(app.form.as_ref().unwrap().uncertain);
        key(&mut app, KeyCode::Esc);
        assert!(app.form.is_none());
    }

    #[test]
    fn task_starting_after_editor_open_does_not_submit_or_discard_todo_draft() {
        let (mut app, requests) = app(true);
        let form = app.form.as_mut().unwrap();
        form.task_kind = TaskKind::Standard;
        form.todo_action(Field::TodoAddPhase);
        form.todo_phases[0].title = super::input::Input::new("Retained draft");
        let task_id = uuid::Uuid::parse_str(form.task_id.as_ref().unwrap()).unwrap();
        let draft = form.todo_phases();
        app.tasks
            .iter_mut()
            .find(|task| task.id == task_id)
            .unwrap()
            .execution_state = ExecutionState::Running;
        app.save();
        assert!(requests.try_recv().is_err());
        assert!(!app.busy);
        let form = app.form.as_ref().unwrap();
        assert_eq!(form.todo_phases(), draft);
        assert!(!form.error.is_empty());
    }

    #[test]
    fn mouse_save_waits_for_success_and_mouse_cancel_discards_only_the_draft() {
        let (mut app, requests) = app(true);
        render(&mut app, 70, 25);
        let save = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Save))
            .unwrap()
            .rect;
        click(&mut app, save.x, save.y);
        let Work::Save(snapshot) = requests.try_recv().unwrap() else {
            panic!("save expected")
        };
        assert!(app.busy);
        assert!(app.form.is_some());
        let mut saved = task(1);
        saved.title = "Saved task".into();
        app.update_sender
            .send(Update::Saved(snapshot, Ok(saved)))
            .unwrap();
        app.receive();
        assert!(!app.busy);
        assert!(app.form.is_none());
        assert_eq!(app.selected_task().unwrap().title, "Saved task");
        app.open(false);
        assert!(
            app.form.is_none(),
            "edited workspace defaults need reconciliation"
        );
        assert!(
            requests
                .try_iter()
                .any(|work| matches!(work, Work::Refresh))
        );
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: Some("provider/model".into()),
                    ordering_version: 1,
                    tasks: app.tasks.clone(),
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        app.open(false);
        assert_eq!(
            app.form.as_ref().unwrap().model.as_deref(),
            Some("provider/model")
        );
        app.paste("Discard me");
        render(&mut app, 70, 25);
        let cancel = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Cancel))
            .unwrap()
            .rect;
        click(&mut app, cancel.x, cancel.y);
        assert!(app.form.is_none());
        assert!(
            requests
                .try_iter()
                .all(|work| !matches!(work, Work::Save(_)))
        );
        app.open(false);
        assert_eq!(app.form.as_ref().unwrap().title.text, "");
        assert_eq!(app.selected_task().unwrap().title, "Saved task");
    }
    #[test]
    fn duplicate_active_task_waits_for_ordered_snapshot_and_selects_new_identity() {
        use herdr_trackr::types::TaskList;
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks[0].status = Status::Doing;
        app.tasks[0].execution_state = ExecutionState::Running;
        app.tasks[0].execution_output = Some("running".into());
        app.column = 1;
        let original = app.tasks[0].clone();
        key(&mut app, KeyCode::Char('D'));
        assert!(
            matches!(requests.try_recv().unwrap(), Work::Duplicate(id) if id == original.id.to_string())
        );
        key(&mut app, KeyCode::Char('d'));
        assert!(requests.try_recv().is_err());
        let duplicated = task(2);
        app.update_sender
            .send(Update::Duplicated(Ok(duplicated.clone())))
            .unwrap();
        app.receive();
        assert!(app.busy);
        assert_eq!(app.tasks[0].id, original.id);
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 1,
                    tasks: vec![original.clone(), duplicated.clone()],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        assert!(!app.busy);
        assert_eq!(app.selected_task().unwrap().id, duplicated.id);
        assert_eq!(app.tasks[0].status, Status::Doing);
        assert_eq!(app.tasks[0].execution_state, ExecutionState::Running);
        assert_eq!(app.tasks[0].execution_output, original.execution_output);
    }

    fn drag_board(app: &mut App, view: DashboardView) {
        app.form = None;
        app.dashboard_view = view;
        app.tasks = vec![task(1), task(2), task(3)];
        app.tasks[1].status = Status::Doing;
        app.tasks[1].execution_state = ExecutionState::Running;
        app.tasks[2].status = Status::Done;
        app.ordering_version = 7;
        app.geometry.dag = ratatui::layout::Rect::new(0, 5, 80, 20);
        app.geometry.columns =
            std::array::from_fn(|column| ratatui::layout::Rect::new(column as u16 * 20, 5, 20, 20));
        app.geometry.hits = (0..3)
            .map(|index| {
                let rect = ratatui::layout::Rect::new(5 + index as u16 * 20, 10, 10, 3);
                view::Hit {
                    rect,
                    content: rect,
                    target: if view == DashboardView::Dag {
                        Target::DagTask(index)
                    } else {
                        Target::Task(index, 0)
                    },
                }
            })
            .collect();
    }

    #[test]
    fn focus_loss_discards_old_task_drops_and_accepts_a_new_press() {
        let left = MouseButton::Left;
        for dashboard in [DashboardView::Dag, DashboardView::Kanban] {
            for moved in [false, true] {
                let (mut app, requests) = app(false);
                drag_board(&mut app, dashboard);
                let drive = |app: &mut App, event| {
                    process_event_batch(app, event, 16, || Ok(None)).unwrap();
                };
                drive(&mut app, batch_mouse(MouseEventKind::Down(left), 5, 10));
                if moved {
                    drive(&mut app, batch_mouse(MouseEventKind::Drag(left), 45, 10));
                }
                assert_eq!(app.task_drag.as_ref().unwrap().moved, moved);
                let selected = app.selected_task().map(|task| task.id);
                drive(&mut app, Event::FocusLost);
                assert!(app.task_drag.is_none() && app.suppress_task_release);
                drive(&mut app, Event::FocusGained);
                drive(&mut app, batch_mouse(MouseEventKind::Drag(left), 45, 10));
                drive(&mut app, batch_mouse(MouseEventKind::Up(left), 45, 10));
                assert!(requests.try_recv().is_err());
                assert!(!app.suppress_task_release);
                assert_eq!(app.selected_task().map(|task| task.id), selected);
                assert_eq!(app.ordering_version, 7);
                drive(&mut app, batch_mouse(MouseEventKind::Down(left), 5, 10));
                drive(&mut app, batch_mouse(MouseEventKind::Drag(left), 45, 10));
                drive(&mut app, batch_mouse(MouseEventKind::Up(left), 45, 10));
                match (dashboard, requests.try_recv().unwrap()) {
                    (DashboardView::Dag, Work::Reorder(order)) => {
                        assert_eq!(order.task_ids, [task(2).id, task(3).id, task(1).id]);
                        assert_eq!(order.expected_version, 7);
                    }
                    (DashboardView::Kanban, Work::SetStatus(id, Status::Done)) => {
                        assert_eq!(id, task(1).id);
                    }
                    _ => panic!("fresh drop must submit to the exact target"),
                }
                assert!(requests.try_recv().is_err());
            }
        }
        let (mut app, requests) = zoom_batch_app();
        let saved = (app.dag_pan_x, app.dag_pan_y);
        scroll_mouse(&mut app, MouseEventKind::Down(left), 24, 13);
        assert!(app.dag_drag.is_some());
        app.dragging_input = Some(Field::Description);
        process_event_batch(&mut app, Event::FocusLost, 16, || Ok(None)).unwrap();
        assert!(app.dag_drag.is_none() && app.dragging_input.is_none());
        scroll_mouse(&mut app, MouseEventKind::Drag(left), 27, 13);
        scroll_mouse(&mut app, MouseEventKind::Up(left), 27, 13);
        assert_eq!((app.dag_pan_x, app.dag_pan_y), saved);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn observed_selection_keeps_inspector_resize_capture_across_redraws_and_outside_release() {
        for (width, height) in [(120, 50), (45, 25)] {
            let (mut app, requests) = app(false);
            app.form = None;
            app.dashboard_view = DashboardView::Dag;
            app.tasks = vec![observed_task(1)];
            let id = app.tasks[0].id;
            app.select_task_in_view(id, DashboardView::Dag);
            render(&mut app, width, height);
            app.dag_camera_request = DagCameraRequest::None;
            let camera = (app.dag_zoom, app.dag_pan_x, app.dag_pan_y);
            let original = app.inspector.area;
            let x = original.x + original.width / 2;
            left_mouse(&mut app, MouseEventKind::Moved, x, original.y);
            assert_eq!(app.inspector.height(height, 7), original.height);
            left_mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                x,
                original.y,
            );
            left_mouse(
                &mut app,
                MouseEventKind::Up(MouseButton::Left),
                x,
                original.y,
            );
            render(&mut app, width, height);
            assert_eq!(app.inspector.area, original);
            left_mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                x,
                original.y,
            );
            for (column, row, expected) in [
                (x, original.y - 2, original.height + 2),
                (0, original.y - 4, original.height + 4),
                (width - 1, original.y - 1, original.height + 1),
            ] {
                left_mouse(
                    &mut app,
                    MouseEventKind::Drag(MouseButton::Left),
                    column,
                    row,
                );
                render(&mut app, width, height);
                assert_eq!(app.inspector.area.height, expected);
                assert!(app.inspector.resizing());
                assert_eq!(app.selected_task().unwrap().id, id);
                assert!(app.geometry.dag.height >= 5);
                assert!(app.inspector.area.bottom() < height);
            }
            left_mouse(
                &mut app,
                MouseEventKind::Up(MouseButton::Left),
                width - 1,
                original.y - 1,
            );
            assert!(!app.inspector.resizing());
            let resized = app.inspector.area.height;
            left_mouse(
                &mut app,
                MouseEventKind::Drag(MouseButton::Left),
                0,
                original.y - 5,
            );
            assert_eq!(app.inspector.height(height, 7), resized);
            assert_eq!((app.dag_zoom, app.dag_pan_x, app.dag_pan_y), camera);
            assert_eq!(app.dag_camera_request, DagCameraRequest::None);
            assert_eq!(app.selected_task().unwrap().id, id);
            assert!(app.task_drag.is_none());
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn inspector_resize_cancellation_and_keyboard_adjustment_do_not_act_on_tasks() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks = vec![observed_task(1)];
        let id = app.tasks[0].id;
        app.select_task_in_view(id, DashboardView::Kanban);
        render(&mut app, 100, 40);
        let original = app.inspector.area;
        let x = original.x + original.width / 2;
        left_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            x,
            original.y,
        );
        key(&mut app, KeyCode::Esc);
        left_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            0,
            original.y - 3,
        );
        left_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            0,
            original.y - 3,
        );
        assert!(!app.inspector.resizing());
        assert_eq!(app.inspector.height(40, 7), original.height);
        left_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            x,
            original.y,
        );
        left_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            x,
            original.y,
        );
        key(&mut app, KeyCode::Up);
        render(&mut app, 100, 40);
        assert_eq!(app.inspector.area.height, original.height + 1);
        app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        render(&mut app, 100, 40);
        assert_eq!(app.inspector.area.height, original.height + 2);
        app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
        render(&mut app, 100, 40);
        assert_eq!(app.inspector.area.height, original.height + 1);
        let before_shrink = app.inspector.area.height;
        app.resize();
        render(&mut app, 30, 15);
        render(&mut app, 100, 40);
        assert_eq!(app.inspector.area.height, before_shrink);
        inspector::action(&mut app, inspector::Action::Tab(inspector::Tab::Activity));
        render(&mut app, 100, 40);
        assert_eq!(app.inspector.area.height, before_shrink);
        app.dashboard_view = DashboardView::Dag;
        render(&mut app, 100, 40);
        assert_eq!(app.inspector.area.height, before_shrink);
        assert_eq!(app.selected_task().unwrap().id, id);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn native_observations_cannot_drag_and_managed_reorders_retain_native_positions() {
        let (mut app, requests) = app(false);
        drag_board(&mut app, DashboardView::Dag);
        app.tasks[1] = observed_task(2);
        let native = app.geometry.hits[1].rect;
        left_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            native.x,
            native.y,
        );
        assert_eq!(app.selected_task().unwrap().id, app.tasks[1].id);
        assert!(app.task_drag.is_none());
        assert!(!app.inspector.modal());
        click(&mut app, native.x, native.y);
        assert!(!app.inspector.modal());
        assert!(app.form.is_none());
        left_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            native.x + 3,
            native.y,
        );
        assert!(!app.inspector.modal());
        assert!(requests.try_recv().is_err());
        let source = app.geometry.hits[2].rect;
        let target = app.geometry.hits[0].rect;
        left_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            source.x,
            source.y,
        );
        left_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            target.x,
            target.y,
        );
        left_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            target.x,
            target.y,
        );
        let Work::Reorder(order) = requests.try_recv().unwrap() else {
            panic!("managed reorder expected");
        };
        assert_eq!(order.task_ids, [3, 2, 1].map(uuid::Uuid::from_u128));
        assert_eq!(order.expected_version, 7);
        app.busy = false;
        app.send(Work::Reorder(ReorderTasks {
            expected_version: app.ordering_version,
            task_ids: [1, 3, 2].map(uuid::Uuid::from_u128).to_vec(),
            lane_move: None,
        }));
        assert!(requests.try_recv().is_err());
        assert!(!app.inspector.modal());
        assert!(app.task_drop_target(native.x, native.y).is_none());
        app.sync_task_owner(app.tasks[1].id);
        app.dashboard_view = DashboardView::Kanban;
        app.geometry.hits[1].target = Target::Task(1, 0);
        assert!(app.task_drop_status(native.x, native.y).is_none());
    }

    #[test]
    fn interleaved_native_drag_keeps_history_middle_and_tail_slots_fixed() {
        for (source, target, fifo, expected) in [
            (0, 2, false, [10, 2, 11, 3, 1, 12]),
            (2, 0, false, [10, 3, 11, 1, 2, 12]),
            (0, 2, true, [10, 2, 11, 1, 3, 12]),
        ] {
            let (mut app, requests) = app(false);
            drag_board(&mut app, DashboardView::Dag);
            app.tasks = vec![
                observed_task(10),
                task(1),
                observed_task(11),
                task(2),
                task(3),
                observed_task(12),
            ];
            for (hit, index) in app.geometry.hits.iter_mut().zip([1, 3, 4]) {
                hit.target = Target::DagTask(index);
            }
            let from = app.geometry.hits[source].rect;
            let to = if fifo {
                let rect = ratatui::layout::Rect::new(25, 8, 1, 1);
                app.geometry.fifo_drop_hits.push((rect, 4));
                rect
            } else {
                app.geometry.hits[target].rect
            };
            left_mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                from.x,
                from.y,
            );
            left_mouse(
                &mut app,
                MouseEventKind::Drag(MouseButton::Left),
                to.x,
                to.y,
            );
            left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), to.x, to.y);
            let Work::Reorder(order) = requests.try_recv().unwrap() else {
                panic!("managed insertion around native observations expected");
            };
            assert_eq!(order.task_ids, expected.map(uuid::Uuid::from_u128));
            assert_eq!(order.expected_version, 7);
            assert_eq!(
                app.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
                [10, 1, 11, 2, 3, 12].map(uuid::Uuid::from_u128),
            );
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn graph_card_drop_assigns_exact_owner_and_model_in_both_orientations() {
        let left = MouseButton::Left;
        for horizontal in [false, true] {
            let (mut app, requests) = app(false);
            let project = app.project_id.unwrap();
            app.form = None;
            app.dashboard_view = DashboardView::Dag;
            app.dag_horizontal = horizontal;
            app.managed_agents = vec![roster_agent(project, 101), roster_agent(project, 102)];
            app.managed_agents[1].model = "other/exact-model".into();
            app.tasks = vec![assigned_task(1, 101)];
            render(&mut app, 180, 80);
            let from = app.geometry.hits.iter().find(|hit| matches!(hit.target, Target::DagTask(0))).unwrap().rect;
            let agent = app.managed_agents[1].id;
            let heading = app.geometry.dag_headings.iter().find(|(_, key)| key == &KanbanAgent::Managed(agent)).unwrap().0;
            let to = if horizontal {
                (from.x + from.width / 2, heading.y + heading.height / 2)
            } else {
                (heading.x + heading.width / 2, from.y + from.height / 2)
            };
            click(&mut app, from.x + from.width / 2, from.y + from.height / 2);
            left_mouse(&mut app, MouseEventKind::Drag(left), to.0, to.1);
            assert!(requests.try_recv().is_err());
            assert!(app.message.contains("other/exact-model"));
            left_mouse(&mut app, MouseEventKind::Up(left), to.0, to.1);
            let Work::Reorder(order) = requests.try_recv().unwrap() else {
                panic!("cross-lane release must atomically move and reorder");
            };
            let source = &app.tasks[0];
            assert_eq!(order.expected_version, app.ordering_version);
            assert_eq!(order.task_ids, [source.id]);
            assert_eq!(source.agent_id, Some(app.managed_agents[0].id));
            assert_eq!(serde_json::to_value(order.lane_move.unwrap()).unwrap(), serde_json::json!({
                "task_id": source.id, "expected_agent_id": source.agent_id,
                "agent_id": agent, "model": "other/exact-model",
            }));
            left_mouse(&mut app, MouseEventKind::Up(left), to.0, to.1);
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn graph_todo_drop_places_before_between_and_after_lane_roots_with_native_slot_fixed() {
        use herdr_trackr::types::{TaskConfig, TodoItemDefinition, TodoPhaseDefinition};
        for horizontal in [false, true] {
            for (destination, after, expected) in [
                (1, false, [1, 4, 3, 2, 5, 6, 7]),
                (5, false, [1, 2, 3, 5, 4, 6, 7]),
                (5, true,  [1, 2, 3, 5, 6, 4, 7]),
            ] {
                let (mut app, requests) = zoom_batch_app();
                app.dag_horizontal = horizontal;
                app.dag_zoom = 1;
                let project = app.project_id.unwrap();
                app.managed_agents = vec![roster_agent(project, 101), roster_agent(project, 102)];
                app.tasks = vec![assigned_task(1, 101), assigned_task(2, 102), observed_task(3),
                    assigned_task(4, 101), assigned_task(5, 101), assigned_task(6, 102), assigned_task(7, 101)];
                app.tasks[3].task_config = Some(TaskConfig::TodoList { phases: vec![TodoPhaseDefinition {
                    id: uuid::Uuid::from_u128(91), title: "Phase".into(), items: vec![TodoItemDefinition {
                        id: uuid::Uuid::from_u128(92), content: "Grab here".into(), execution: None,
                    }],
                }] });
                let original = app.tasks.clone();
                render(&mut app, 240, 120);
                let from = app.geometry.hits.iter().find(|hit| matches!(hit.target,
                    Target::TodoChild { task: 3, item: Some(0), .. })).unwrap().rect;
                let root = app.geometry.hits.iter().find(|hit|
                    matches!(hit.target, Target::DagTask(index) if index == destination)).unwrap().rect;
                let to = if horizontal {
                    (if after { root.right() - 1 } else { root.x }, root.y + root.height / 2)
                } else {
                    (root.x + root.width / 2, if after { root.bottom() - 1 } else { root.y })
                };
                click(&mut app, from.x + from.width / 2, from.y + from.height / 2);
                left_mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), to.0, to.1);
                render(&mut app, 240, 120);
                assert!(requests.try_recv().is_err());
                left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), to.0, to.1);
                let Work::Reorder(order) = requests.try_recv().unwrap() else { panic!("expected atomic move") };
                assert_eq!(order.task_ids, expected.map(uuid::Uuid::from_u128));
                assert_eq!(order.expected_version, app.ordering_version);
                let movement = order.lane_move.unwrap();
                assert_eq!(movement.task_id, app.tasks[3].id);
                assert_eq!(movement.expected_agent_id, app.tasks[3].agent_id);
                assert_eq!(movement.agent_id, app.managed_agents[1].id);
                assert_eq!(app.tasks, original, "no optimistic model mutation");
                assert!(requests.try_recv().is_err());
            }
        }
    }

    #[test]
    fn rejected_graph_lane_drops_never_fall_back_to_card_reorder() {
        let left = MouseButton::Left;
        for guard in ["doing", "running", "active", "human", "native lane", "unassigned",
            "missing agent", "foreign agent", "authored route", "native card"] {
            let (mut app, requests) = app(false);
            drag_board(&mut app, DashboardView::Dag);
            let project = app.project_id.unwrap();
            app.managed_agents = vec![roster_agent(project, 101), roster_agent(project, 102)];
            app.tasks[0] = assigned_task(1, 101);
            let mut destination = KanbanAgent::Managed(app.managed_agents[1].id);
            match guard {
                "doing" => app.tasks[0].status = Status::Doing,
                "running" => app.tasks[0].execution_state = ExecutionState::Running,
                "active" => app.queue.active_task_ids.push(app.tasks[0].id),
                "human" => app.tasks[0].task_kind = TaskKind::PromptUserToCompleteTask,
                "native lane" => destination = KanbanAgent::Native("pane".into()),
                "unassigned" => destination = KanbanAgent::Unassigned,
                "missing agent" => { app.managed_agents.pop(); }
                "foreign agent" => app.managed_agents[1].project_id = uuid::Uuid::from_u128(999),
                "authored route" => app.connections.arrow_hits.push((app.geometry.hits[1].rect, "route".into())),
                "native card" => app.tasks[1] = observed_task(2),
                _ => unreachable!(),
            }
            app.geometry.dag_headings = vec![
                (ratatui::layout::Rect::new(0, 5, 20, 2), KanbanAgent::Managed(app.managed_agents[0].id)),
                (ratatui::layout::Rect::new(20, 5, 40, 2), destination),
            ];
            click(&mut app, 5, 10);
            left_mouse(&mut app, MouseEventKind::Drag(left), 25, 10);
            left_mouse(&mut app, MouseEventKind::Up(left), 25, 10);
            assert!(requests.try_recv().is_err(), "{guard} must not submit any mutation");
        }
    }

    #[test]
    fn graph_lane_release_refuses_changed_owner_roster_and_cancelled_capture() {
        for guard in ["source owner", "destination model", "layout", "escape"] {
            let (mut app, requests) = zoom_batch_app();
            let project = app.project_id.unwrap();
            app.managed_agents = vec![roster_agent(project, 101), roster_agent(project, 102)];
            app.tasks = vec![assigned_task(1, 101), assigned_task(2, 102)];
            app.dag_zoom = view::DAG_DEFAULT_ZOOM;
            render(&mut app, 180, 80);
            let center = |index| {
                let rect = app.geometry.hits.iter().find(|hit|
                    matches!(hit.target, Target::DagTask(n) if n == index)).unwrap().rect;
                (rect.x + rect.width / 2, rect.y + rect.height / 2)
            };
            let (from, to) = (center(0), center(1));
            click(&mut app, from.0, from.1);
            left_mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), to.0, to.1);
            assert!(app.task_drag.as_ref().unwrap().moved);
            match guard {
                "source owner" => app.tasks[0].agent_id = None,
                "destination model" => app.managed_agents[1].model = "changed/model".into(),
                "layout" => {
                    app.tasks[1].title = "A changed layout during capture".into();
                    render(&mut app, 180, 80);
                }
                _ => { app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); }
            }
            left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), to.0, to.1);
            assert!(requests.try_recv().is_err(), "unexpected mutation after {guard}");
        }
    }

    #[test]
    fn uncertain_graph_assignment_refreshes_without_retrying_or_moving_locally() {
        let (mut app, requests) = app(false);
        drag_board(&mut app, DashboardView::Dag);
        let project = app.project_id.unwrap();
        app.managed_agents = vec![roster_agent(project, 101), roster_agent(project, 102)];
        app.tasks[0] = assigned_task(1, 101);
        let id = app.tasks[0].id;
        app.busy = true;
        app.update_sender.send(Update::Reordered(Some(id), Err(network::Failure {
            message: "connection lost".into(), uncertain: true,
        }))).unwrap();
        app.receive();
        assert!(app.message.contains("outcome unknown"));
        assert_eq!(app.tasks[0].agent_id, Some(app.managed_agents[0].id));
        assert!(app.drag_snapshot_stale);
        let mut refreshed = false;
        for work in requests.try_iter() {
            assert!(!matches!(work, Work::Reorder(_)));
            refreshed |= matches!(work, Work::Refresh);
        }
        assert!(refreshed);
        let mut tasks = app.tasks.clone();
        tasks[0] = assigned_task(1, 102);
        app.update_sender.send(Update::Snapshot(Ok(TaskList {
            tasks, managed_agents: app.managed_agents.clone(), default_model: None,
            ordering_version: app.ordering_version, afk_deletions: Vec::new(),
        }), Ok(QueueState::default()))).unwrap();
        app.receive();
        assert!(!app.busy && !app.drag_snapshot_stale);
        assert_eq!(app.selected_task().unwrap().id, id);
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Managed(app.managed_agents[1].id)));
        assert!(requests.try_iter().all(|work| !matches!(work, Work::Reorder(_))));
    }

    #[test]
    fn dag_drag_inserts_without_changing_status_or_identity() {
        for (source, target, expected) in [(2, 0, [3, 1, 2]), (0, 2, [2, 3, 1])] {
            let (mut app, requests) = app(false);
            drag_board(&mut app, DashboardView::Dag);
            let source_id = app.tasks[source].id;
            let from = app.geometry.hits[source].rect;
            let to = app.geometry.hits[target].rect;
            left_mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                from.x,
                from.y,
            );
            left_mouse(
                &mut app,
                MouseEventKind::Drag(MouseButton::Left),
                to.x,
                to.y,
            );
            left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), to.x, to.y);
            let Work::Reorder(order) = requests.try_recv().unwrap() else {
                panic!("order request expected")
            };
            let expected = expected.map(uuid::Uuid::from_u128);
            assert_eq!(order.task_ids, expected);
            assert_eq!(order.expected_version, 7);
            assert_eq!(
                app.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
                [task(1).id, task(2).id, task(3).id]
            );
            let ordered = expected
                .iter()
                .map(|id| {
                    app.tasks
                        .iter()
                        .find(|task| task.id == *id)
                        .unwrap()
                        .clone()
                })
                .collect();
            app.update_sender
                .send(Update::Reordered(None, Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 8,
                    tasks: ordered,
                    afk_deletions: Vec::new(),
                })))
                .unwrap();
            app.receive();
            assert_eq!(
                app.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
                expected
            );
            assert_eq!(app.selected_task().unwrap().id, source_id);
            assert_eq!(
                app.tasks
                    .iter()
                    .find(|task| task.id == uuid::Uuid::from_u128(2))
                    .unwrap()
                    .status,
                Status::Doing
            );
            assert_eq!(
                app.tasks
                    .iter()
                    .find(|task| task.id == uuid::Uuid::from_u128(3))
                    .unwrap()
                    .status,
                Status::Done
            );
        }
    }

    #[test]
    fn graph_detail_click_selects_owner_without_submitting_a_reorder() {
        for target in [
            Target::TodoChild {
                task: 1,
                phase: 0,
                item: Some(2),
            },
            Target::DagCondition(1),
        ] {
            let (mut app, requests) = app(false);
            drag_board(&mut app, DashboardView::Dag);
            let owner = app.tasks[1].id;
            let checklist = matches!(target, Target::TodoChild { .. });
            app.geometry.hits = vec![view::Hit::plain(
                ratatui::layout::Rect::new(10, 10, 20, 6),
                target,
            )];
            left_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 12, 12);
            assert_eq!(app.selected_task().unwrap().id, owner);
            assert_eq!(app.task_drag.is_some(), checklist, "only todo nodes arm a group drag");
            left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 12, 12);
            assert_eq!(
                app.native_todos.focus,
                checklist.then_some((owner, 0, Some(2)))
            );
            assert!(app.task_drag.is_none());
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn kanban_cross_column_drops_change_status_on_cards_background_and_empty_columns() {
        for (source, destination, y, empty) in [
            (2, 0, 19, false),
            (2, 0, 19, true),
            (2, 1, 10, false),
            (0, 2, 10, false),
        ] {
            let (mut app, requests) = app(false);
            drag_board(&mut app, DashboardView::Kanban);
            let source_id = app.tasks[source].id;
            let source_status = app.tasks[source].status;
            if empty {
                app.tasks.remove(0);
                app.geometry.hits.remove(0);
            }
            let x = destination as u16 * 20 + 5;
            left_mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                source as u16 * 20 + 5,
                10,
            );
            left_mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), x, y);
            left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
            let Work::SetStatus(id, status) = requests.try_recv().unwrap() else {
                panic!("one status mutation expected, not a reorder or playback request")
            };
            assert_eq!(id, source_id);
            assert_eq!(
                status,
                [Status::Todo, Status::Doing, Status::Done][destination]
            );
            assert_eq!(
                app.tasks.iter().find(|task| task.id == id).unwrap().status,
                source_status
            );
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn status_drop_waits_for_task_and_queue_snapshots_and_preserves_selection() {
        let (mut app, requests) = app(false);
        drag_board(&mut app, DashboardView::Kanban);
        let dropped = app.tasks[2].id;
        left_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 45, 10);
        left_mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 25, 10);
        left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 25, 10);
        assert!(matches!(
            requests.try_recv().unwrap(),
            Work::SetStatus(_, Status::Doing)
        ));
        let mut started = app.tasks[2].clone();
        started.status = Status::Doing;
        started.execution_state = ExecutionState::Running;
        app.update_sender
            .send(Update::StatusChanged(
                dropped,
                Ok(herdr_trackr::types::TaskStatusResult::Task(started.clone())),
            ))
            .unwrap();
        app.receive();
        assert_eq!(app.tasks[2].status, Status::Done);
        assert!(app.busy);
        let mut interrupted = app.tasks[1].clone();
        interrupted.status = Status::Todo;
        interrupted.execution_state = ExecutionState::Idle;
        let snapshot = TaskList {
            managed_agents: Vec::new(),
            default_model: None,
            ordering_version: 8,
            tasks: vec![started, interrupted, app.tasks[0].clone()],
            afk_deletions: Vec::new(),
        };
        app.update_sender
            .send(Update::Snapshot(
                Ok(snapshot.clone()),
                Err("temporarily unavailable".into()),
            ))
            .unwrap();
        app.receive();
        left_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 5, 10);
        assert!(app.task_drag.is_none());
        app.update_sender
            .send(Update::Snapshot(
                Ok(snapshot),
                Ok(QueueState {
                    active_task_ids: vec![dropped],
                    playing: true,
                    ..QueueState::default()
                }),
            ))
            .unwrap();
        app.receive();
        assert_eq!(app.selected_task().unwrap().id, dropped);
        assert_eq!(app.tasks[1].status, Status::Todo);
        assert_eq!(app.queue.active_task_ids, vec![dropped]);
        assert!(!app.drag_snapshot_stale);
        assert!(!app.busy);
        assert!(
            requests
                .try_iter()
                .all(|work| !matches!(work, Work::SetStatus(..) | Work::Reorder(_))),
            "snapshot reconciliation must not repeat status or ordering mutations"
        );
    }

    #[test]
    fn task_drag_survives_wheel_zoom_and_drops_on_redrawn_tasks() {
        for wheel in [MouseEventKind::ScrollDown, MouseEventKind::ScrollUp] {
            let (mut app, requests) = zoom_batch_app();
            app.dag_zoom = view::DAG_DEFAULT_ZOOM;
            render(&mut app, 180, 100);
            let source = app
                .geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::DagTask(2)))
                .unwrap()
                .rect;
            left_mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                source.x + 4,
                source.y + 2,
            );
            render(&mut app, 180, 100);
            left_mouse(
                &mut app,
                MouseEventKind::Drag(MouseButton::Left),
                source.x + 8,
                source.y + 2,
            );
            render(&mut app, 180, 100);
            let grab = app
                .task_drag_scene
                .graph_transform()
                .unwrap()
                .inverse(f64::from(source.x + 8), f64::from(source.y + 2));
            scroll_mouse(&mut app, wheel, source.x + 8, source.y + 2);
            render(&mut app, 180, 100);
            let preview_pointer = app
                .task_drag_scene
                .graph_transform()
                .unwrap()
                .point(grab.0, grab.1);
            assert!((preview_pointer.0 - f64::from(source.x + 8)).abs() < 0.001);
            assert!((preview_pointer.1 - f64::from(source.y + 2)).abs() < 0.001);
            let target = app
                .geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::DagTask(0)))
                .unwrap()
                .rect;
            left_mouse(
                &mut app,
                MouseEventKind::Drag(MouseButton::Left),
                target.x + 1,
                target.y + 1,
            );
            render(&mut app, 180, 100);
            left_mouse(
                &mut app,
                MouseEventKind::Up(MouseButton::Left),
                target.x + 1,
                target.y + 1,
            );
            let Work::Reorder(order) = requests.try_recv().expect("zoom must not cancel insertion")
            else {
                panic!("order request expected")
            };
            assert_eq!(order.task_ids, [task(3).id, task(1).id, task(2).id]);
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn fifo_edge_drops_insert_between_neighbors_at_fractional_and_large_zoom() {
        for (zoom, source, destination, expected) in [
            (0, 5, 1, [1, 6, 2, 3, 4, 5]),
            (4, 0, 4, [2, 3, 4, 1, 5, 6]),
            (8, 1, 5, [1, 3, 4, 5, 2, 6]),
        ] {
            let (mut app, requests) = zoom_batch_app();
            app.tasks = (1..=6).map(task).collect();
            app.dag_zoom = zoom;
            render(&mut app, 240, 180);
            let from = app
                .geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::DagTask(index) if index == source))
                .unwrap()
                .rect;
            let to = app
                .geometry
                .fifo_drop_hits
                .iter()
                .filter(|(_, index)| *index == destination)
                .map(|(rect, _)| *rect)
                .find(|rect| {
                    app.task_drop_target(rect.x, rect.y) == Some((app.tasks[destination].id, true))
                })
                .unwrap();
            left_mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                from.x,
                from.y,
            );
            render(&mut app, 240, 180);
            left_mouse(
                &mut app,
                MouseEventKind::Drag(MouseButton::Left),
                to.x,
                to.y,
            );
            render(&mut app, 240, 180);
            left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), to.x, to.y);
            let Work::Reorder(order) = requests.try_recv().unwrap() else {
                panic!("FIFO edge insertion expected")
            };
            assert_eq!(order.task_ids, expected.map(uuid::Uuid::from_u128));
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn adjacent_fifo_drops_and_authored_edges_do_not_reorder() {
        for (source, authored) in [(0, false), (1, false), (2, true)] {
            let (mut app, requests) = zoom_batch_app();
            app.dag_zoom = 8;
            render(&mut app, 180, 100);
            let from = app
                .geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::DagTask(index) if index == source))
                .unwrap()
                .rect;
            let to = app
                .geometry
                .fifo_drop_hits
                .iter()
                .find(|(rect, index)| *index == 1 && app.geometry.target(rect.x, rect.y).is_none())
                .unwrap()
                .0;
            left_mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                from.x,
                from.y,
            );
            if authored {
                app.connections.arrow_hits.push((to, "authored".into()));
            }
            left_mouse(
                &mut app,
                MouseEventKind::Drag(MouseButton::Left),
                to.x,
                to.y,
            );
            left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), to.x, to.y);
            assert!(requests.try_recv().is_err());
            assert_eq!(
                app.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
                [task(1).id, task(2).id, task(3).id]
            );
        }
    }

    #[test]
    fn zoom_keeps_drag_preview_when_original_moves_offscreen() {
        let (mut app, requests) = zoom_batch_app();
        app.tasks = (1..=20).map(task).collect();
        app.dag_zoom = 2;
        render(&mut app, 100, 50);
        let from = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::DagTask(0)))
            .unwrap()
            .rect;
        let pointer = (app.geometry.dag.right() - 3, app.geometry.dag.bottom() - 3);
        left_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            from.x + 1,
            from.y + 1,
        );
        render(&mut app, 100, 50);
        left_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            pointer.0,
            pointer.1,
        );
        render(&mut app, 100, 50);
        let grab = app
            .task_drag_scene
            .graph_transform()
            .unwrap()
            .inverse(f64::from(pointer.0), f64::from(pointer.1));
        for _ in 0..24 {
            scroll_mouse(&mut app, MouseEventKind::ScrollUp, pointer.0, pointer.1);
            render(&mut app, 100, 50);
        }
        assert!(
            !app.geometry
                .hits
                .iter()
                .any(|hit| matches!(hit.target, Target::DagTask(0)))
        );
        let preview_pointer = app
            .task_drag_scene
            .graph_transform()
            .unwrap()
            .point(grab.0, grab.1);
        assert!((preview_pointer.0 - f64::from(pointer.0)).abs() < 0.001);
        assert!((preview_pointer.1 - f64::from(pointer.1)).abs() < 0.001);
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        left_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            pointer.0,
            pointer.1,
        );
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn adjacent_kanban_drag_starts_during_poll_and_survives_unchanged_snapshot() {
        let (mut app, requests) = app(false);
        drag_board(&mut app, DashboardView::Kanban);
        for (index, task) in app.tasks.iter_mut().enumerate() {
            task.status = Status::Todo;
            let rect = ratatui::layout::Rect::new(5, 10 + index as u16, 10, 1);
            app.geometry.hits[index] = view::Hit {
                rect,
                content: rect,
                target: Target::Task(0, index),
            };
        }
        app.refresh_pending = true;
        left_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 5, 11);
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 7,
                    tasks: app.tasks.clone(),
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        left_mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 5, 10);
        left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 5, 10);
        let Work::Reorder(order) = requests.try_recv().unwrap() else {
            panic!("adjacent insertion expected")
        };
        assert_eq!(order.task_ids, [task(2).id, task(1).id, task(3).id]);
    }

    #[test]
    fn task_drag_cancels_on_stale_state_escape_or_outside_drop() {
        for reason in 0..6 {
            let (mut app, requests) = app(false);
            drag_board(&mut app, DashboardView::Dag);
            left_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 45, 10);
            left_mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 5, 10);
            match reason {
                0 => {
                    app.update_sender
                        .send(Update::Snapshot(
                            Ok(TaskList {
                                managed_agents: Vec::new(),
                                default_model: None,
                                ordering_version: 8,
                                tasks: app.tasks.clone(),
                                afk_deletions: Vec::new(),
                            }),
                            Ok(QueueState::default()),
                        ))
                        .unwrap();
                    app.receive();
                }
                1 => app.project_id = Some(uuid::Uuid::from_u128(99)),
                2 => app.busy = true,
                3 => app.resize(),
                4 => {
                    assert!(!app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
                }
                _ => {}
            }
            let x = if reason == 5 { 79 } else { 5 };
            left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x, 10);
            assert!(app.task_drag.is_none());
            assert!(app.form.is_none());
            assert!(!app.connections.picking);
            assert!(requests.try_recv().is_err());
            assert_eq!(
                app.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
                [task(1).id, task(2).id, task(3).id]
            );
        }
    }

    #[test]
    fn scrolled_text_clicks_edit_the_visible_line_and_keyboard_restores_focus_visibility() {
        let (mut app, _requests) = app(false);
        app.form.as_mut().unwrap().focus = Field::Description;
        app.paste("zero\none\ntwo\nthree\nfour\nfive\nsix");
        render(&mut app, 50, 18);
        let hit = app
            .geometry
            .hits
            .iter()
            .find(|hit| {
                matches!(
                    hit.target,
                    Target::Input {
                        field: Field::Description,
                        ..
                    }
                )
            })
            .unwrap()
            .clone();
        let Target::Input { first_row, .. } = hit.target else {
            unreachable!()
        };
        assert!(first_row > 0);
        click(&mut app, hit.rect.x + 1, hit.rect.y);
        app.paste("X");
        let text = &app.form.as_ref().unwrap().description.text;
        let expected = ["zero", "one", "two", "three", "four", "five", "six"][first_row];
        assert_eq!(
            text.lines().nth(first_row).unwrap(),
            format!("{}X{}", &expected[..1], &expected[1..])
        );
        key(&mut app, KeyCode::PageDown);
        render(&mut app, 50, 18);
        assert!(!app.form.as_ref().unwrap().follow_focus);
        key(&mut app, KeyCode::Left);
        render(&mut app, 50, 18);
        assert!(app.geometry.hits.iter().any(|hit| {
            matches!(
                hit.target,
                Target::Input {
                    field: Field::Description,
                    ..
                }
            )
        }));
        app.form.as_mut().unwrap().focus = Field::Title;
        app.paste(&"界".repeat(100));
        render(&mut app, 50, 18);
        let hit = app
            .geometry
            .hits
            .iter()
            .find(|hit| {
                matches!(
                    hit.target,
                    Target::Input {
                        field: Field::Title,
                        ..
                    }
                )
            })
            .unwrap()
            .clone();
        let Target::Input { left, .. } = hit.target else {
            unreachable!()
        };
        click(&mut app, hit.rect.x + 1, hit.rect.y);
        app.paste("X");
        assert_eq!(
            app.form.as_ref().unwrap().title.text,
            format!(
                "{}X{}",
                "界".repeat((left + 1) / 2),
                "界".repeat(100 - (left + 1) / 2)
            )
        );
    }

    #[test]
    fn asynchronous_models_do_not_lose_discovery_or_leave_stale_notices_after_failed_save() {
        let (mut app, requests) = app(true);
        app.models.clear();
        app.model_error = "Discovery failed".into();
        let form = app.form.as_mut().unwrap();
        form.model = None;
        app.message = app.model_error.clone();
        app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.paste("Draft");
        app.save();
        let Work::Save(snapshot) = requests.try_recv().unwrap() else {
            panic!("save expected")
        };
        app.update_sender
            .send(Update::Models(app.project_id.unwrap(), app.catalog_request, Ok(models::Catalog {
                models: vec![Model { selector: "new/model".into(), name: "New model".into() }],
                roster_order: Default::default(),
            })))
            .unwrap();
        app.receive();
        assert!(app.message.is_empty());
        app.update_sender
            .send(Update::Saved(snapshot, Err("Rejected".into())))
            .unwrap();
        app.receive();
        assert!(app.model_error.is_empty());
        assert_eq!(
            app.form.as_ref().unwrap().model.as_deref(),
            Some("new/model")
        );
        assert_eq!(app.form.as_ref().unwrap().title.text, "Draft");
        app.update_sender
            .send(Update::Hierarchy(app.focus_sync.epoch, Err("Offline".into())))
            .unwrap();
        app.receive();
        assert_eq!(app.form.as_ref().unwrap().error, "Rejected");
    }
    #[test]
    fn mouse_drag_selects_only_the_requested_range_for_clipboard_edits() {
        let (mut app, _requests) = app(false);
        let form = app.form.as_mut().unwrap();
        form.focus = Field::Title;
        form.title = input::Input::new("abcdef");
        render(&mut app, 70, 25);
        let rect = app
            .geometry
            .hits
            .iter()
            .find_map(|hit| match hit.target {
                Target::Input {
                    field: Field::Title,
                    ..
                } => Some(hit.rect),
                _ => None,
            })
            .unwrap();
        app.dashboard_view = DashboardView::Dag;
        app.geometry.dag = rect;

        click(&mut app, rect.x + 1, rect.y);
        app.mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: rect.x + 4,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        });
        app.mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: rect.x + 4,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.dag_drag, None);
        assert_eq!(
            app.form.as_ref().unwrap().title.selected_text().as_deref(),
            Some("bcd")
        );

        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(matches!(&app.clipboard, Clipboard::Memory(value) if value == "bcd"));
        app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(app.form.as_ref().unwrap().title.text, "aef");
        app.key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        assert_eq!(app.form.as_ref().unwrap().title.text, "abcdef");
    }

    #[test]
    fn clipboard_shortcuts_cut_copy_and_paste_every_text_input() {
        for field in [Field::Title, Field::Description] {
            let (mut app, _requests) = app(false);
            let source = if field == Field::Description {
                "copy\n界"
            } else {
                "copy界"
            };
            let form = app.form.as_mut().unwrap();
            form.focus = field;
            *form.input_mut(field).unwrap() = input::Input::new(source);

            app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
            assert!(matches!(&app.clipboard, Clipboard::Memory(value) if value.is_empty()));

            app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
            app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
            assert!(matches!(&app.clipboard, Clipboard::Memory(value) if value == source));
            assert_eq!(
                app.form.as_ref().unwrap().input(field).unwrap().text,
                source
            );

            app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
            assert_eq!(app.form.as_ref().unwrap().input(field).unwrap().text, "");
            app.key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
            assert_eq!(
                app.form.as_ref().unwrap().input(field).unwrap().text,
                source
            );
        }
    }

    #[test]
    fn clicking_any_column_box_selects_that_column() {
        let (mut app, _requests) = app(false);
        app.form = None;
        render(&mut app, 90, 24);

        for column in 0..3 {
            app.column = (column + 1) % 3;
            app.detail_scroll = 5;
            let rect = app.geometry.columns[column];
            click(&mut app, rect.x + rect.width / 2, rect.y + rect.height / 2);

            assert_eq!(app.column, column);
            assert_eq!(app.detail_scroll, 0);
        }
    }

    #[test]
    fn task_transitions_animate_once_on_the_corresponding_column() {
        let (mut app, _requests) = app(false);
        app.form = None;
        let mut doing = task(1);
        doing.status = Status::Doing;
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![doing.clone()],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        assert!(app.transition_started[0].is_some());
        assert!(app.transition_started[2].is_none());

        app.transition_started[0] = Some(Instant::now() - Duration::from_millis(500));
        render(&mut app, 70, 24);
        assert!(app.transition_started[0].is_none());

        let mut done = doing;
        done.status = Status::Done;
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![done],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        assert!(app.transition_started[2].is_some());
    }

    #[test]
    fn only_doing_tasks_require_delete_confirmation() {
        for (status, column) in [(Status::Todo, 0), (Status::Done, 2)] {
            let (mut app, requests) = app(false);
            app.form = None;
            app.tasks[0].status = status;
            app.column = column;
            key(&mut app, KeyCode::Delete);
            assert!(app.busy);
            assert!(app.deleting.is_none());
            assert!(matches!(requests.try_recv().unwrap(), Work::Delete(_)));
        }

        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks[0].status = Status::Doing;
        app.column = 1;
        key(&mut app, KeyCode::Delete);
        assert!(!app.busy);
        assert!(app.deleting.is_some());
        assert!(requests.try_recv().is_err());
        render(&mut app, 90, 24);
        key(&mut app, KeyCode::Enter);
        assert!(app.busy);
        assert!(matches!(requests.try_recv().unwrap(), Work::Delete(_)));
    }

    #[test]
    fn form_scrollbar_thumb_reaches_the_end_at_maximum_scroll() {
        let (mut app, _requests) = app(false);
        let form = app.form.as_mut().unwrap();
        form.scroll = u16::MAX;
        form.follow_focus = false;
        let mut terminal = Terminal::new(TestBackend::new(50, 18)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();

        let maximum = app
            .geometry
            .body_height
            .saturating_sub(app.geometry.body.height);
        assert!(maximum > 0);
        assert_eq!(app.form.as_ref().unwrap().scroll, maximum);
        let x = app.geometry.body.right() + 1;
        let y = app.geometry.body.bottom() - 2;
        let cell = &terminal.backend().buffer()[(x, y)];
        assert_eq!(cell.symbol(), "█");
        assert_eq!(cell.fg, view::MAUVE);
    }

    #[test]
    fn refresh_keeps_selected_identity_and_disables_actions_for_removed_selection() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.tasks = vec![task(1), task(2)];
        app.selected[0] = 1;
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(2), task(1)],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        assert_eq!(app.selected_task().unwrap().id, task(2).id);
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(1)],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        app.open(true);
        assert!(
            app.form.is_none(),
            "Edit cannot silently open another task after selected work disappears"
        );
    }

    #[test]
    fn refresh_follows_selected_todo_into_doing_for_details_and_actions() {
        let (mut app, requests) = app(false);
        app.form = None;
        let selected_id = task(2).id;
        let selected_id_text = selected_id.to_string();
        app.tasks = vec![task(1), task(2), {
            let mut task = task(3);
            task.status = Status::Doing;
            task
        }];
        app.selected[0] = 1;
        app.selected[1] = 0;
        let mut moved = task(2);
        moved.status = Status::Doing;
        moved.description = Some("Details for the selected moved task".into());
        let mut other_doing = task(3);
        other_doing.status = Status::Doing;
        other_doing.description = Some("Details for another doing task".into());

        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(1), other_doing, moved],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();

        assert_eq!(app.column, 1);
        assert_eq!(app.selected[1], 1);
        assert_eq!(app.selected_task().unwrap().id, selected_id);
        let mut terminal = Terminal::new(TestBackend::new(90, 32)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let surface = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(surface.contains("Details for the selected moved task"));
        assert!(!surface.contains("Details for another doing task"));

        app.request_delete();
        assert_eq!(app.deleting.as_deref(), Some(selected_id_text.as_str()));
        app.delete();
        let Work::Delete(id) = requests.try_recv().unwrap() else {
            panic!("delete expected");
        };
        assert_eq!(id, selected_id_text);
    }
    #[test]
    fn dashboard_view_toggles_map_selection_by_task_identity_without_work() {
        let (mut app, requests) = app(false);
        app.form = None;
        let mut done = task(2);
        done.status = Status::Done;
        app.tasks = vec![task(1), done, task(3)];
        app.selected[0] = 1;
        app.selected[2] = 0;
        app.detail_scroll = 7;
        app.toolbar_selected = Some(ToolbarHover::Refresh);
        app.hovered_task_id = Some(task(1).id);
        app.dag_zoom = 4;
        app.dag_pan_x = 7;
        app.dag_pan_y = 9;
        app.dag_drag = Some(DagDrag {
            start_x: 1,
            start_y: 1,
            start_pan_x: 7,
            start_pan_y: 9,
            panning: false,
        });
        app.set_menu_hover(Some(MenuHover::Toolbar(ToolbarHover::Refresh)));

        key(&mut app, KeyCode::Char('V'));
        assert_eq!(app.dashboard_view, DashboardView::Dag);
        assert_eq!(app.dag_selected, 2);
        assert_eq!(app.selected_task().unwrap().id, task(3).id);
        assert_eq!(app.detail_scroll, 0);
        assert_eq!(app.toolbar_selected, None);
        assert_eq!(app.hovered_task_id, None);
        assert_eq!(app.dag_drag, None);
        assert_eq!((app.dag_zoom, app.dag_pan_x, app.dag_pan_y), (4, 7, 9));
        assert_eq!(app.menu_hovered, None);

        app.dag_selected = 1;
        key(&mut app, KeyCode::Char('v'));
        assert_eq!(app.dashboard_view, DashboardView::Kanban);
        assert_eq!(app.column, 2);
        assert_eq!(app.selected[2], 0);
        assert_eq!(app.selected_task().unwrap().id, task(2).id);

        key(&mut app, KeyCode::Char('v'));
        assert_eq!(app.dag_selected, 1);
        assert_eq!(app.selected_task().unwrap().id, task(2).id);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn dag_keyboard_navigation_follows_fifo_across_column_wraps() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks = (1..=11).map(task).collect();
        app.dashboard_view = DashboardView::Dag;
        for next in [KeyCode::Down, KeyCode::Right, KeyCode::Tab] {
            app.dag_selected = 4;
            key(&mut app, next);
            assert_eq!(app.dag_selected, 5);
            assert_eq!(app.dag_camera_request, DagCameraRequest::RevealSelected);
        }
        for previous in [KeyCode::Up, KeyCode::Left, KeyCode::BackTab] {
            app.dag_selected = 5;
            key(&mut app, previous);
            assert_eq!(app.dag_selected, 4);
            assert_eq!(app.dag_camera_request, DagCameraRequest::RevealSelected);
        }
        app.dag_selected = 0;
        app.queue_dag_camera(DagCameraRequest::CenterSelected);
        render(&mut app, 160, 50);
        key(&mut app, KeyCode::Up);
        assert!(app.toolbar_selected.is_some() || app.selection_hidden, "canvas edge enters the neighboring control");
        app.graph_lanes.clear();
        app.toolbar_selected = None;
        app.selection_hidden = false;
        for _ in 0..10 {
            key(&mut app, KeyCode::Tab);
        }
        assert_eq!(app.dag_selected, 10, "FIFO traversal can run ahead of the last paint");
        key(&mut app, KeyCode::Down);
        assert_eq!(app.dag_selected, 10);
        render(&mut app, 160, 50);
        key(&mut app, KeyCode::Down);
        assert_eq!(app.dag_selected, 10, "leaving the last visible card must not wrap the FIFO");
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn unchanged_dag_refresh_preserves_armed_and_panning_gestures() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.dashboard_view = DashboardView::Dag;
        app.tasks = vec![task(1), task(2), task(3)];
        let armed = DagDrag {
            start_x: 1,
            start_y: 2,
            start_pan_x: 3,
            start_pan_y: 4,
            panning: false,
        };
        app.dag_drag = Some(armed);

        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(1), task(2), task(3)],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        assert_eq!(app.dag_drag, Some(armed));

        let panning = DagDrag {
            panning: true,
            ..armed
        };
        app.dag_drag = Some(panning);
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(1), task(2), task(3)],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        assert_eq!(app.dag_drag, Some(panning));
    }

    #[test]
    fn unchanged_poll_preserves_visible_task_hover() {
        let (mut dag, _requests) = app(false);
        dag.form = None;
        dag.dashboard_view = DashboardView::Dag;
        dag.tasks = vec![task(1), task(2), task(3)];
        render(&mut dag, 120, 40);
        let hovered = dag
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::DagTask(1)))
            .unwrap()
            .content;
        move_mouse(&mut dag, hovered.x, hovered.y);
        assert_eq!(dag.hovered_task_id, Some(task(2).id));

        dag.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(1), task(2), task(3)],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        dag.receive();
        render(&mut dag, 120, 40);

        assert_eq!(dag.hovered_task_id, Some(task(2).id));

        dag.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(1), task(2), task(3), task(4)],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        dag.receive();
        render(&mut dag, 120, 40);
        assert_eq!(dag.hovered_task_id, None);

        let (mut kanban, _requests) = app(false);
        kanban.form = None;
        kanban.tasks = vec![task(1), task(2), task(3)];
        render(&mut kanban, 120, 40);
        let hovered = kanban
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, 1)))
            .unwrap()
            .content;
        move_mouse(&mut kanban, hovered.x, hovered.y);
        assert_eq!(kanban.hovered_task_id, Some(task(2).id));
        assert!(view::continuous_animation_active(&kanban));

        kanban
            .update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(1), task(2), task(3)],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        kanban.receive();
        render(&mut kanban, 120, 40);
        assert_eq!(kanban.hovered_task_id, Some(task(2).id));
        assert!(view::continuous_animation_active(&kanban));

        let mut moved = task(2);
        moved.status = Status::Doing;
        kanban
            .update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(1), moved, task(3)],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        kanban.receive();
        assert_eq!(kanban.hovered_task_id, None);
    }

    #[test]
    fn stationary_graph_hover_uses_shared_animation_timer_until_pointer_leaves() {
        for selected in [false, true] {
            for rotation in [false, true] {
                let (mut app, requests) = app(false);
                app.form = None;
                app.dashboard_view = DashboardView::Dag;
                app.selection_hidden = !selected;
                render(&mut app, 160, 60);
                let content = app
                    .geometry
                    .hits
                    .iter()
                    .find(|hit| {
                        if rotation {
                            matches!(hit.target, Target::DagDirection)
                        } else {
                            matches!(hit.target, Target::DagTask(0))
                        }
                    })
                    .unwrap()
                    .content;
                move_mouse(&mut app, content.x, content.y);
                assert!(
                    redraw_due(
                        false,
                        view::continuous_animation_active(&app),
                        Duration::from_millis(MENU_REPAINT_MS),
                    ),
                    "stationary hover must repaint without another input or API poll"
                );
                move_mouse(&mut app, 0, 0);
                assert!(!view::continuous_animation_active(&app));
                assert!(requests.try_recv().is_err());
            }
        }
    }

    #[test]
    fn kanban_navigation_preserves_hover_until_selection_scrolls_tasks() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.tasks = (1..=30).map(task).collect();
        render(&mut app, 120, 40);

        let stationary_hover = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, 2)))
            .unwrap()
            .content;
        move_mouse(&mut app, stationary_hover.x, stationary_hover.y);
        key(&mut app, KeyCode::Down);

        assert_eq!(app.selected[0], 1);
        assert_eq!(app.offsets[0], 0);
        assert_eq!(app.hovered_task_id, Some(task(3).id));
        assert!(view::continuous_animation_active(&app));

        app.hovered_task_id = None;
        let visible = app
            .geometry
            .hits
            .iter()
            .filter(|hit| matches!(hit.target, Target::Task(0, _)))
            .count();
        assert!(visible > 0 && visible < app.tasks.len());
        app.selected[0] = visible - 1;
        render(&mut app, 120, 40);
        assert_eq!(app.offsets[0], 0);
        let shifted_hover = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, 0)))
            .unwrap()
            .content;
        move_mouse(&mut app, shifted_hover.x, shifted_hover.y);
        assert_eq!(app.hovered_task_id, Some(task(1).id));

        key(&mut app, KeyCode::Down);

        assert_eq!(app.selected[0], visible);
        assert_eq!(app.hovered_task_id, None);
        render(&mut app, 120, 40);
        assert_eq!(app.offsets[0], 1);
    }

    #[test]
    fn kanban_task_click_clears_only_hover_relocated_by_selection() {
        let (mut unchanged, _requests) = app(false);
        unchanged.form = None;
        unchanged.tasks = vec![task(1), task(2), task(3)];
        render(&mut unchanged, 120, 40);
        let clicked = unchanged
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, 1)))
            .unwrap()
            .content;
        move_mouse(&mut unchanged, clicked.x, clicked.y);
        click(&mut unchanged, clicked.x, clicked.y);

        assert_eq!(unchanged.selected_task().unwrap().id, task(2).id);
        assert_eq!(unchanged.hovered_task_id, Some(task(2).id));

        let (mut shifted, _requests) = app(false);
        shifted.form = None;
        shifted.tasks = (1..=30).map(task).collect();
        render(&mut shifted, 120, 40);
        let visible = shifted
            .geometry
            .hits
            .iter()
            .filter(|hit| matches!(hit.target, Target::Task(0, _)))
            .count();
        assert!(visible >= 8);

        let mut leading = task(100);
        leading.task_kind = TaskKind::Standard;
        leading.subtasks = (0..4).map(|index| format!("Leading {index}")).collect();
        let middle_count = visible - 7;
        let hovered_row = middle_count + 1;
        let hovered_id = task(200).id;
        let mut hovered_meta = task(200);
        hovered_meta.task_kind = TaskKind::Standard;
        hovered_meta.subtasks = (0..3).map(|index| format!("Hovered {index}")).collect();
        let trailing_id = task(300).id;
        shifted.tasks = vec![leading];
        shifted
            .tasks
            .extend((0..middle_count).map(|index| task(1_000 + index as u128)));
        shifted.tasks.extend([hovered_meta, task(300)]);
        render(&mut shifted, 120, 40);

        let hovered_hit = shifted
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, row) if row == hovered_row))
            .unwrap()
            .clone();
        assert_eq!(hovered_hit.rect.height, 2);
        move_mouse(&mut shifted, hovered_hit.content.x, hovered_hit.content.y);
        assert_eq!(shifted.hovered_task_id, Some(hovered_id));
        assert!(view::continuous_animation_active(&shifted));

        click(&mut shifted, hovered_hit.content.x, hovered_hit.content.y);

        assert_eq!(shifted.selected_task().unwrap().id, hovered_id);
        assert_eq!(shifted.hovered_task_id, None);
        render(&mut shifted, 120, 40);
        assert_eq!(shifted.offsets[0], 1);

        let trailing = shifted
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, row) if row == hovered_row + 1))
            .unwrap()
            .content;
        click(&mut shifted, trailing.x, trailing.y);
        render(&mut shifted, 120, 40);

        assert_eq!(shifted.selected_task().unwrap().id, trailing_id);
        assert_eq!(shifted.hovered_task_id, None);
    }

    #[test]
    fn resize_clears_task_hover_in_each_dashboard_view_and_refollows_form_focus() {
        for dashboard_view in [DashboardView::Kanban, DashboardView::Dag] {
            let (mut app, _requests) = app(false);
            let mut form = app.form.take().unwrap();
            form.follow_focus = false;
            app.dashboard_view = dashboard_view;
            app.tasks = vec![task(1), task(2), task(3)];
            render(&mut app, 120, 40);
            let hovered = app
                .geometry
                .hits
                .iter()
                .find(|hit| match dashboard_view {
                    DashboardView::Kanban => matches!(hit.target, Target::Task(0, 1)),
                    DashboardView::Dag => matches!(hit.target, Target::DagTask(1)),
                })
                .unwrap()
                .content;
            move_mouse(&mut app, hovered.x, hovered.y);
            assert_eq!(app.hovered_task_id, Some(task(2).id));

            app.form = Some(form);
            app.resize();

            assert_eq!(app.hovered_task_id, None);
            assert!(app.form.as_ref().unwrap().follow_focus);
        }
    }

    #[test]
    fn retract_after_resize_keeps_the_focused_multiline_editor_visible() {
        let (mut app, _requests) = app(true);
        let form = app.form.as_mut().unwrap();
        form.description = input::Input::new("FOCUS_AFTER_RESIZE");
        form.focus = Field::Description;
        render(&mut app, 160, 50);
        app.form
            .as_mut()
            .unwrap()
            .toggle_input_expansion(Field::Description);
        render(&mut app, 160, 50);

        app.resize();
        render(&mut app, 40, 16);
        app.form
            .as_mut()
            .unwrap()
            .toggle_input_expansion(Field::Description);
        let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();

        assert!(screen.contains("FOCUS_AFTER_RESIZE"), "{screen}");
    }

    #[test]
    fn selected_driven_kanban_offset_reconciles_visible_placement() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.tasks = (1..=30).map(task).collect();
        app.selected[0] = 29;
        render(&mut app, 120, 40);
        let hovered = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, 28)))
            .unwrap()
            .content;
        move_mouse(&mut app, hovered.x, hovered.y);
        assert_eq!(app.hovered_task_id, Some(task(29).id));
        assert!(view::continuous_animation_active(&app));
        let previous_offset = app.offsets[0];

        let mut tasks = vec![task(31)];
        tasks.extend((1..=30).map(task));
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks,
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();

        assert_eq!(app.offsets[0], previous_offset);
        assert_eq!(app.hovered_task_id, Some(task(29).id));
        render(&mut app, 120, 40);
        assert_eq!(app.offsets[0], previous_offset + 1);
        assert!(view::continuous_animation_active(&app));

        let mut tasks = vec![task(31)];
        tasks.extend((1..=29).map(task));
        tasks.push(task(32));
        tasks.push(task(30));
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks,
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();

        assert_eq!(app.offsets[0], previous_offset + 1);
        assert_eq!(app.hovered_task_id, None);
        render(&mut app, 120, 40);
        assert_eq!(app.offsets[0], previous_offset + 2);
    }

    #[test]
    fn meta_row_height_change_clears_shifted_kanban_hover_animation() {
        let (mut app, _requests) = app(false);
        app.form = None;
        let mut meta = task(2);
        meta.task_kind = TaskKind::Standard;
        meta.subtasks = vec!["First step".into()];
        app.tasks = vec![task(1), meta.clone(), task(3)];
        render(&mut app, 120, 40);
        let hovered = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, 2)))
            .unwrap()
            .content;
        move_mouse(&mut app, hovered.x, hovered.y);
        assert_eq!(app.hovered_task_id, Some(task(3).id));
        assert!(view::continuous_animation_active(&app));

        meta.subtasks.push("Second step".into());
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(1), meta, task(3)],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        render(&mut app, 120, 40);

        assert_eq!(app.hovered_task_id, None);
    }

    #[test]
    fn clipped_meta_height_change_preserves_same_visible_hover_animation() {
        let (mut app, _requests) = app(false);
        app.form = None;
        let mut meta = task(2);
        meta.task_kind = TaskKind::Standard;
        meta.subtasks = (0..100).map(|index| format!("Step {index}")).collect();
        app.tasks = vec![task(1), meta.clone()];
        render(&mut app, 120, 40);
        let hovered = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, 1)))
            .unwrap()
            .content;
        move_mouse(&mut app, hovered.x, hovered.y);
        assert_eq!(app.hovered_task_id, Some(task(2).id));
        assert!(view::continuous_animation_active(&app));

        meta.subtasks.push("Offscreen step".into());
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(1), meta],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        render(&mut app, 120, 40);

        assert_eq!(app.hovered_task_id, Some(task(2).id));
        assert!(view::continuous_animation_active(&app));
    }

    #[test]
    fn deleting_hovered_task_clears_stale_hover_id_and_animation() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.tasks = vec![task(1), task(2)];
        render(&mut app, 120, 40);
        let hovered = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, 1)))
            .unwrap()
            .content;
        move_mouse(&mut app, hovered.x, hovered.y);
        assert_eq!(app.hovered_task_id, Some(task(2).id));
        assert!(view::continuous_animation_active(&app));

        app.update_sender
            .send(Update::Deleted(task(2).id.to_string(), Ok(())))
            .unwrap();
        app.receive();
        render(&mut app, 120, 40);

        assert_eq!(app.hovered_task_id, None);
    }

    #[test]
    fn dag_refresh_hides_removed_selection() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.dashboard_view = DashboardView::Dag;
        app.tasks = vec![task(1), task(2), task(3)];
        app.dag_selected = 1;

        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    managed_agents: Vec::new(),
                    default_model: None,
                    ordering_version: 0,
                    tasks: vec![task(3), task(1)],
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        assert!(app.selected_task().is_none());
    }

    #[test]
    fn dag_tabs_and_node_release_update_only_local_selection() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks = vec![task(1), task(2), task(3)];
        app.selected[0] = 1;
        let rect = ratatui::layout::Rect::new(2, 2, 8, 3);
        app.geometry.hits = vec![view::Hit {
            rect,
            content: rect,
            target: Target::DagTab,
        }];
        app.toolbar_selected = Some(ToolbarHover::New);
        app.set_menu_hover(Some(MenuHover::Toolbar(ToolbarHover::New)));

        click(&mut app, rect.x, rect.y);
        assert_eq!(app.dashboard_view, DashboardView::Dag);
        assert_eq!(app.dag_selected, 1);
        assert_eq!(app.toolbar_selected, Some(ToolbarHover::Header(HeaderControl::View(DashboardView::Dag))));
        assert_eq!(app.menu_hovered, None);

        app.geometry.dag = rect;
        app.geometry.hits = vec![view::Hit {
            rect,
            content: rect,
            target: Target::DagTask(2),
        }];
        click(&mut app, rect.x, rect.y);
        assert_eq!(app.dag_selected, 2);
        assert_eq!(app.task_drag.as_ref().unwrap().source, task(3).id);
        left_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            rect.x,
            rect.y,
        );
        assert_eq!(app.dag_selected, 2);
        assert_eq!(app.selected_task().unwrap().id, task(3).id);

        app.geometry.dag = ratatui::layout::Rect::new(20, 10, 30, 10);
        app.geometry.hits[0].target = Target::KanbanTab;
        click(&mut app, rect.x, rect.y);
        assert_eq!(app.dashboard_view, DashboardView::Kanban);
        assert_eq!(app.column, 0);
        assert_eq!(app.selected[0], 2);
        assert_eq!(app.selected_task().unwrap().id, task(3).id);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn task_hover_uses_stable_identity_without_changing_selection() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.tasks.push(task(2));
        app.selected[0] = 0;
        app.dag_selected = 0;
        let rect = ratatui::layout::Rect::new(2, 2, 8, 3);
        app.geometry.hits = vec![view::Hit {
            rect,
            content: rect,
            target: Target::Task(0, 1),
        }];

        move_mouse(&mut app, rect.x, rect.y);
        assert_eq!(app.hovered_task_id, Some(task(2).id));
        assert_eq!(app.selected[0], 0);
        assert_eq!(app.dag_selected, 0);
        assert!(view::continuous_animation_active(&app));

        move_mouse(&mut app, rect.right() + 1, rect.bottom() + 1);
        assert_eq!(app.hovered_task_id, None);
        assert_eq!(app.selected[0], 0);

        app.dashboard_view = DashboardView::Dag;
        app.geometry.hits[0].target = Target::DagTask(1);
        move_mouse(&mut app, rect.x, rect.y);
        assert_eq!(app.hovered_task_id, Some(task(2).id));
        assert_eq!(app.dag_selected, 0);
    }

    #[test]
    fn dag_wheel_applies_half_rate_step_cadence_without_selecting() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.dashboard_view = DashboardView::Dag;
        app.connections.scene.enabled = true;
        app.dag_zoom = 5;
        app.tasks = vec![task(1), task(2), task(3)];
        app.dag_selected = 1;
        app.geometry.dag = ratatui::layout::Rect::new(20, 10, 30, 10);
        let x = app.geometry.dag.x + 4;
        let y = app.geometry.dag.y + 3;
        app.hovered_task_id = Some(task(3).id);
        app.toolbar_selected = Some(ToolbarHover::New);
        app.set_menu_hover(Some(MenuHover::Toolbar(ToolbarHover::New)));

        scroll_mouse(&mut app, MouseEventKind::ScrollUp, x, y);
        assert_eq!(app.dag_zoom, 6);
        assert_eq!(app.dag_selected, 1);
        assert_eq!(app.hovered_task_id, None);
        assert_eq!(app.toolbar_selected, None);
        assert_eq!(app.menu_hovered, None);
        assert_eq!(
            app.dag_camera_request,
            DagCameraRequest::ZoomAt {
                screen_x: x,
                screen_y: y,
                old_zoom: 5,
            }
        );
        app.dag_camera_request = DagCameraRequest::None;
        scroll_mouse(&mut app, MouseEventKind::ScrollUp, x, y);
        assert_eq!(app.dag_zoom, 6);
        assert_eq!(app.dag_camera_request, DagCameraRequest::None);
        scroll_mouse(&mut app, MouseEventKind::ScrollUp, x, y);
        assert_eq!(app.dag_zoom, 7);
        assert_eq!(
            app.dag_camera_request,
            DagCameraRequest::ZoomAt {
                screen_x: x,
                screen_y: y,
                old_zoom: 6,
            }
        );
        app.dag_camera_request = DagCameraRequest::None;
        app.hovered_task_id = Some(task(2).id);
        scroll_mouse(&mut app, MouseEventKind::ScrollUp, x, y);
        assert_eq!(app.dag_zoom, 7);
        assert_eq!(app.dag_camera_request, DagCameraRequest::None);
        assert_eq!(app.hovered_task_id, Some(task(2).id));

        for _ in 0..13 {
            scroll_mouse(&mut app, MouseEventKind::ScrollDown, x, y);
        }
        assert_eq!(app.dag_zoom, 0);
        assert_eq!(app.dag_selected, 1);

        app.geometry.details = app.geometry.dag;
        app.inspector.body = app.geometry.details;
        app.detail_scroll = 5;
        app.dag_camera_request = DagCameraRequest::None;
        scroll_mouse(&mut app, MouseEventKind::ScrollUp, x, y);
        assert_eq!(app.detail_scroll, 2);
        assert_eq!(app.dag_zoom, 0);
        assert_eq!(app.dag_camera_request, DagCameraRequest::None);
    }

    #[test]
    fn partially_clipped_dag_click_requests_reveal_but_pan_and_background_do_not() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.dashboard_view = DashboardView::Dag;
        app.tasks = vec![task(1), task(2), task(3)];
        app.geometry.dag = ratatui::layout::Rect::new(12, 8, 50, 30);
        app.geometry.dag_max_pan_x = 20;
        app.geometry.dag_max_pan_y = 20;
        let node = ratatui::layout::Rect::new(10, 10, 8, 3);
        let visible_node_x = app.geometry.dag.x;
        app.geometry.hits = vec![view::Hit {
            rect: node,
            content: node,
            target: Target::DagTask(2),
        }];
        app.hovered_task_id = Some(task(1).id);
        app.toolbar_selected = Some(ToolbarHover::New);
        app.set_menu_hover(Some(MenuHover::Toolbar(ToolbarHover::New)));

        left_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            visible_node_x,
            node.y,
        );
        assert_eq!(app.hovered_task_id, Some(task(1).id));
        assert_eq!(app.toolbar_selected, None);
        assert_eq!(app.menu_hovered, None);
        left_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            visible_node_x + 1,
            node.y + 1,
        );
        assert!(!app.task_drag.as_ref().unwrap().moved);
        left_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            visible_node_x + 1,
            node.y + 1,
        );
        assert_eq!(app.dag_selected, 2);
        assert_eq!(app.dag_camera_request, DagCameraRequest::RevealSelected);
        assert_eq!(app.hovered_task_id, None);
        assert_eq!(app.toolbar_selected, None);
        assert_eq!(app.menu_hovered, None);

        app.geometry.hits.clear();
        app.dag_pan_x = 5;
        app.dag_pan_y = 6;
        app.hovered_task_id = Some(task(2).id);
        app.dag_camera_request = DagCameraRequest::None;
        left_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            visible_node_x,
            node.y,
        );
        left_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            visible_node_x + 2,
            node.y + 1,
        );
        assert!(app.dag_drag.unwrap().panning);
        assert_eq!((app.dag_pan_x, app.dag_pan_y), (3, 5));
        assert_eq!(app.hovered_task_id, None);
        left_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            visible_node_x + 20,
            node.y + 20,
        );
        assert_eq!((app.dag_pan_x, app.dag_pan_y), (0, 0));
        left_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            visible_node_x + 2,
            node.y + 1,
        );
        assert_eq!(app.dag_selected, 2);
        assert_eq!(app.dag_drag, None);
        assert_eq!(app.dag_camera_request, DagCameraRequest::None);

        let background_x = app.geometry.dag.right() - 1;
        let background_y = app.geometry.dag.bottom() - 1;
        left_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            background_x,
            background_y,
        );
        left_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            background_x,
            background_y,
        );
        assert_eq!(app.dag_selected, 2);
        assert_eq!(app.dag_camera_request, DagCameraRequest::None);
    }

    #[test]
    fn dag_drag_moves_a_centered_layout_that_already_fits_the_viewport() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.dashboard_view = DashboardView::Dag;
        app.dag_zoom = view::DAG_ZOOM_LEVELS - 1;
        app.tasks = vec![task(1), task(2), task(3), task(4)];
        render(&mut app, 120, 40);

        assert!(app.geometry.dag_min_pan_x < 0);
        assert!(app.geometry.dag_max_pan_x > 0);
        let before = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::DagTask(0)))
            .unwrap()
            .rect;
        let start_x = app.geometry.dag.x + 1;
        let start_y = (app.geometry.dag.y..app.geometry.dag.bottom())
            .find(|&y| {
                !app.geometry
                    .dag_headings
                    .iter()
                    .any(|(rect, _)| rect.contains(ratatui::layout::Position::new(start_x, y)))
                    && app.geometry.target(start_x, y).is_none()
            })
            .expect("visible blank canvas outside the fixed lane header");

        left_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            start_x,
            start_y,
        );
        left_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            start_x + 3,
            start_y,
        );

        assert!(app.dag_drag.unwrap().panning);
        assert_eq!(app.dag_pan_x, -3);
        render(&mut app, 120, 40);
        let after = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::DagTask(0)))
            .unwrap()
            .rect;
        assert_eq!(after.x, before.x + 3);

        left_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            start_x + 3,
            start_y,
        );
        assert_eq!(app.dag_drag, None);
        assert_eq!(app.dag_selected, 0);
        assert_eq!(app.dag_camera_request, DagCameraRequest::None);
    }

    #[test]
    fn cleanup_control_owns_its_full_hit_box_and_submits_only_one_scoped_write() {
        for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
            for (width, height) in [(40, 18), (70, 24), (140, 62)] {
                let (mut app, requests) = app(false);
                app.form = None;
                app.dashboard_view = dashboard;
                app.tasks[0].status = Status::Done;
                let mut ansi = Terminal::new(TestBackend::new(width, height)).unwrap();
                ansi.draw(|frame| view::draw(frame, &mut app)).unwrap();
                let control = app.geometry.hits.iter().find(|h| matches!(h.target, Target::CleanCompleted)).unwrap().rect;
                assert!((control.y..control.bottom()).any(|y| {
                    let text: String = (control.x..control.right()).map(|x| ansi.backend().buffer()[(x, y)].symbol()).collect();
                    text.contains("🧹") && (width == 40 || text.contains("Clean-up"))
                }), "ANSI broom and its label must fit inside {control:?}");
                app.connections.scene.enabled = true;
                let mut sixel = Terminal::new(TestBackend::new(width, height)).unwrap();
                sixel.draw(|frame| view::draw(frame, &mut app)).unwrap();
                let rect = app.geometry.hits.iter().find(|h| matches!(h.target, Target::CleanCompleted)).unwrap().rect;
                assert!(!rect.is_empty());
                assert_eq!(rect, control, "ANSI and SIXEL must use the same hit box");
                if dashboard == DashboardView::Dag {
                    let rotate = app.geometry.hits.iter().find(|h| matches!(h.target, Target::DagDirection)).unwrap().rect;
                    let zoom = app.geometry.hits.iter().find(|h| matches!(h.target, Target::DagZoom)).unwrap().rect;
                    for control in [zoom, rotate, rect] {
                        assert_eq!(control.intersection(app.geometry.dag), control);
                    }
                    assert!(!zoom.intersects(rotate) && !zoom.intersects(rect) && !rotate.intersects(rect),
                        "responsive graph controls must remain separate click targets");
                } else {
                    let column = app.geometry.columns[2];
                    let play = app.geometry.hits.iter().find(|h| matches!(h.target, Target::Play)).unwrap().rect;
                    assert_eq!(rect.bottom(), column.bottom() - 1);
                    assert!((rect.x..rect.right()).contains(&(play.x + play.width / 2)));
                    let rule = rect.y + rect.height / 2;
                    assert_eq!(ansi.backend().buffer()[(column.x, column.y)].symbol(), "╭");
                    let row = |y| (column.x..column.right()).map(|x| ansi.backend().buffer()[(x, y)].symbol()).collect::<String>();
                    assert!(row(column.y).contains("Done ["), "Done count must remain on the shared top border");
                    if width >= 70 {
                        let ink: String = (rect.x..rect.right()).map(|x| sixel.backend().buffer()[(x, rule)].symbol()).collect();
                        assert!(ink.contains("Clean-up"), "Kanban uses terminal-native toolbar text even with SIXEL enabled");
                    }
                }
                // Even pinned lane chrome and route hits must not steal any part of this control.
                app.geometry.dag_headings.push((rect, KanbanAgent::Unassigned));
                app.connections.arrow_hits.push((rect, "covered-edge".into()));
                for x in rect.x..rect.right() {
                    for y in rect.y..rect.bottom() {
                        assert!(matches!(app.geometry.target(x, y), Some((Target::CleanCompleted, _))));
                    }
                }
                click(&mut app, rect.x, rect.y);
                key(&mut app, KeyCode::Char('U'));
                assert!(matches!(requests.try_recv().unwrap(), Work::CleanCompleted(id, epoch) if Some(id) == app.project_id && epoch == app.project_request));
                assert!(requests.try_recv().is_err());
                assert!(app.connections.selected.is_none());
                assert!(app.task_drag.is_none());
            }
        }
    }

    #[test]
    fn cleanup_shortcut_receipt_and_failure_stay_in_the_originating_project() {
        let (mut app, requests) = app(false);
        app.form = None;
        let project = app.project_id.take().unwrap();
        key(&mut app, KeyCode::Char('U'));
        app.project_id = Some(project);
        assert!(requests.try_recv().is_err());
        let deleted = task(2).id;
        app.tasks.push(Task { status: Status::Done, agent_id: Some(uuid::Uuid::from_u128(3)), ..task(2) });
        let epoch = app.project_request;
        key(&mut app, KeyCode::Char('U'));
        assert!(matches!(requests.try_recv().unwrap(), Work::CleanCompleted(id, e) if id == project && e == epoch));
        let receipt = || Ok(herdr_trackr::types::CleanupCompletedResponse { deleted_ids: vec![deleted] });
        app.project_id = Some(uuid::Uuid::from_u128(78));
        app.update_sender.send(Update::Cleaned(project, epoch, receipt())).unwrap();
        app.receive();
        assert_eq!(app.tasks.len(), 2);
        assert!(!app.busy);
        app.project_id = Some(project);
        app.clean_completed();
        app.update_sender.send(Update::Cleaned(project, epoch, receipt())).unwrap();
        app.receive();
        assert_eq!(app.tasks.len(), 1);
        assert_eq!(app.tasks[0].id, task(1).id);
        app.project_loading = false;
        app.clean_completed();
        app.update_sender.send(Update::Cleaned(project, app.project_request, Err(network::Failure {
            message: "Project is under maintenance.".into(), uncertain: false,
        }))).unwrap();
        app.receive();
        assert!(app.inspector.modal());
        assert!(app.message.contains("maintenance"));
    }

    #[test]
    fn graph_direction_click_and_key_reflow_without_task_mutations() {
        fn capture(app: &mut App) -> ratatui::buffer::Buffer {
            let mut terminal = Terminal::new(TestBackend::new(180, 70)).unwrap();
            terminal.draw(|frame| view::draw(frame, app)).unwrap();
            terminal.backend().buffer().clone()
        }
        let (mut app, requests) = app(false);
        app.form = None;
        app.dashboard_view = DashboardView::Dag;
        app.tasks = vec![task(1), task(2), task(3)];
        app.dag_selected = 1;
        app.connections.scene.reset(true);
        app.header_scene.reset(false);
        app.dag_zoom = 4;
        let before_hover = capture(&mut app);
        let vertical = app
            .geometry
            .routing
            .anchors
            .iter()
            .map(|anchor| anchor.rect)
            .collect::<Vec<_>>();
        let button = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::DagDirection))
            .unwrap()
            .rect;
        let zoom = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::DagZoom))
            .unwrap()
            .rect;
        assert_eq!(
            (button.x, button.y, button.width),
            (zoom.x, zoom.bottom(), zoom.width)
        );
        left_mouse(&mut app, MouseEventKind::Moved, button.x + 1, button.y + 1);
        let hovered = capture(&mut app);
        for y in 0..70 {
            for x in 0..180 {
                if !button.contains(ratatui::layout::Position::new(x, y)) {
                    assert_eq!(
                        hovered.cell((x, y)).unwrap().symbol(),
                        before_hover.cell((x, y)).unwrap().symbol(),
                        "hovering rotation must not add a message outside its button"
                    );
                }
            }
        }
        left_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            button.x + 1,
            button.y + 1,
        );
        app.connections.scene.reset(true);
        capture(&mut app);
        let horizontal = app
            .geometry
            .routing
            .anchors
            .iter()
            .map(|anchor| anchor.rect)
            .collect::<Vec<_>>();
        assert!(vertical.windows(2).all(|pair| pair[0].y < pair[1].y));
        assert!(
            horizontal
                .windows(2)
                .all(|pair| pair[0].right() < pair[1].x && pair[0].y == pair[1].y)
        );
        assert_eq!(app.selected_task().unwrap().id, task(2).id);
        assert_eq!(app.dag_zoom, 4);
        key(&mut app, KeyCode::Char('g'));
        app.connections.scene.reset(true);
        render(&mut app, 180, 70);
        assert_eq!(
            app.geometry
                .routing
                .anchors
                .iter()
                .map(|anchor| anchor.rect)
                .collect::<Vec<_>>(),
            vertical
        );
        assert_eq!(
            app.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
            vec![task(1).id, task(2).id, task(3).id]
        );
        assert!(
            requests.try_recv().is_err(),
            "view navigation must not submit backend work"
        );
    }

    #[test]
    fn dag_reset_centers_selected_and_keyboard_selection_requests_reveal() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.dashboard_view = DashboardView::Dag;
        app.tasks = vec![task(1), task(2), task(3)];
        app.dag_selected = 1;
        app.dag_zoom = 4;
        app.dag_pan_x = 12;
        app.dag_pan_y = 9;
        app.hovered_task_id = Some(task(1).id);
        app.toolbar_selected = Some(ToolbarHover::New);

        key(&mut app, KeyCode::Char('0'));
        assert_eq!(app.dag_selected, 1);
        assert_eq!(
            (app.dag_zoom, app.dag_pan_x, app.dag_pan_y),
            (view::DAG_DEFAULT_ZOOM, 0, 0)
        );
        assert_eq!(app.dag_camera_request, DagCameraRequest::CenterSelected);
        assert_eq!(app.hovered_task_id, None);
        assert_eq!(app.toolbar_selected, Some(ToolbarHover::New));
        assert_eq!(app.menu_hovered, None);

        app.dag_camera_request = DagCameraRequest::None;
        app.hovered_task_id = Some(task(1).id);
        app.toolbar_selected = None;
        key(&mut app, KeyCode::Right);
        assert_eq!(app.dag_selected, 2);
        assert_eq!(app.dag_camera_request, DagCameraRequest::RevealSelected);
        assert_eq!(app.hovered_task_id, None);
        assert_eq!(app.toolbar_selected, None);
        assert_eq!(app.menu_hovered, None);
    }

    #[test]
    fn compact_detail_scrolling_never_skips_a_viewport() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.tasks[0].description = Some((0..20).map(|line| format!("Line {line}\n")).collect());
        render(&mut app, 70, 24);
        let viewport = app.inspector.body.height.max(1);
        key(&mut app, KeyCode::PageDown);
        assert_eq!(app.detail_scroll, viewport);
        app.mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: app.geometry.details.x,
            row: app.geometry.details.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.detail_scroll, viewport + viewport.min(3));
        key(&mut app, KeyCode::PageUp);
        assert_eq!(app.detail_scroll, viewport.min(3));
    }
    #[test]
    fn board_up_enters_toolbar_only_at_the_top_or_in_an_empty_column() {
        let (mut app, _requests) = app(false);
        app.form = None;
        app.tasks.push(task(2));
        app.selected[0] = 1;
        render(&mut app, 140, 40);

        key(&mut app, KeyCode::Up);
        assert_eq!(app.selected[0], 0);
        assert_eq!(app.toolbar_selected, None);
        key(&mut app, KeyCode::Up);
        assert!(app.toolbar_selected.is_some());
        assert_eq!(app.selected[0], 0);

        app.toolbar_selected = None;
        app.activate_board_selection();
        assert_eq!(app.toolbar_selected, None);
        key(&mut app, KeyCode::Right);
        assert_eq!(app.column, 1);
        key(&mut app, KeyCode::Up);
        assert!(app.toolbar_selected.is_some());
        assert_eq!(app.column, 1);
    }

    #[test]
    fn toolbar_arrows_follow_rendered_neighbors_skipping_disabled_actions_without_work() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks.clear();
        render(&mut app, 140, 40);
        app.focus_toolbar(ToolbarHover::New);
        key(&mut app, KeyCode::Right);
        assert_eq!(app.toolbar_selected, Some(ToolbarHover::Connect));
        key(&mut app, KeyCode::Right);
        assert!(!matches!(app.toolbar_selected, Some(ToolbarHover::Connect | ToolbarHover::Edit |
            ToolbarHover::Duplicate | ToolbarHover::Delete | ToolbarHover::Decisions)));
        assert!(app.dashboard_stops().all(|(_, stop)| !matches!(stop, DashboardStop::Toolbar(
            ToolbarHover::Edit | ToolbarHover::Duplicate | ToolbarHover::Delete | ToolbarHover::Decisions))));
        app.focus_toolbar(ToolbarHover::Connect);
        key(&mut app, KeyCode::Up);
        assert!(matches!(app.toolbar_selected, Some(ToolbarHover::Header(_))));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn window_buttons_focus_without_acting_and_enter_activates_the_exact_window_action() {
        use herdr_trackr::window_control::WindowAction;
        for width in [100, 180] {
            let (mut app, requests) = app(false);
            app.form = None;
            app.project_files.window_available = true;
            render(&mut app, width, 40);
            let window = |action| ToolbarHover::Header(HeaderControl::Window(action));
            app.focus_toolbar(window(WindowAction::Maximize));
            key(&mut app, KeyCode::Right);
            assert_eq!(app.toolbar_selected, Some(window(WindowAction::Close)));
            assert!(requests.try_recv().is_err(), "moving toward Close cannot close the window");
            key(&mut app, KeyCode::Enter);
            assert!(matches!(requests.try_recv(), Ok(Work::Window(WindowAction::Close))));
        }
    }

    #[test]
    fn toolbar_enter_dispatches_every_available_action() {
        let (mut test_app, _requests) = app(false);
        test_app.form = None;
        test_app.toolbar_selected = Some(ToolbarHover::New);
        render(&mut test_app, 140, 40);
        key(&mut test_app, KeyCode::Enter);
        assert!(!test_app.form.as_ref().unwrap().is_list_maker());

        let (mut test_app, _requests) = app(false);
        test_app.form = None;
        test_app.toolbar_selected = Some(ToolbarHover::Edit);
        render(&mut test_app, 140, 40);
        key(&mut test_app, KeyCode::Enter);
        assert_eq!(test_app.form.as_ref().unwrap().title.text, "Task 1");

        let (mut test_app, requests) = app(false);
        test_app.form = None;
        test_app.tasks[0].status = Status::Done;
        test_app.column = 2;
        test_app.toolbar_selected = Some(ToolbarHover::Duplicate);
        render(&mut test_app, 140, 40);
        key(&mut test_app, KeyCode::Enter);
        assert!(matches!(requests.try_recv().unwrap(), Work::Duplicate(_)));

        let (mut test_app, requests) = app(false);
        test_app.form = None;
        test_app.toolbar_selected = Some(ToolbarHover::Delete);
        render(&mut test_app, 140, 40);
        key(&mut test_app, KeyCode::Enter);
        assert!(matches!(requests.try_recv().unwrap(), Work::Delete(_)));

        let (mut test_app, _requests) = app(false);
        test_app.form = None;
        test_app.toolbar_selected = Some(ToolbarHover::ListMaker);
        render(&mut test_app, 140, 40);
        key(&mut test_app, KeyCode::Enter);
        assert!(test_app.form.as_ref().unwrap().is_list_maker());

        let (mut test_app, requests) = app(false);
        test_app.form = None;
        test_app.toolbar_selected = Some(ToolbarHover::Play);
        render(&mut test_app, 140, 40);
        key(&mut test_app, KeyCode::Enter);
        assert!(matches!(requests.try_recv().unwrap(), Work::Playback(true)));
    }

    #[test]
    fn toolbar_enter_is_safe_when_the_selected_action_is_unavailable() {
        for selected in [
            ToolbarHover::New,
            ToolbarHover::Connect,
            ToolbarHover::Edit,
            ToolbarHover::Duplicate,
            ToolbarHover::Delete,
            ToolbarHover::ListMaker,
            ToolbarHover::Refresh,
            ToolbarHover::Play,
        ] {
            let (mut app, requests) = app(false);
            app.form = None;
            app.busy = true;
            app.toolbar_selected = Some(selected);
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.toolbar_selected, Some(selected));
            assert!(app.form.is_none());
            assert!(app.deleting.is_none());
            assert!(requests.try_recv().is_err());
        }

        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks.clear();
        for selected in [
            ToolbarHover::Edit,
            ToolbarHover::Duplicate,
            ToolbarHover::Delete,
        ] {
            app.toolbar_selected = Some(selected);
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.toolbar_selected, Some(selected));
            assert!(app.form.is_none());
            assert!(app.deleting.is_none());
            assert!(requests.try_recv().is_err());
        }
        app.playback_ready = false;
        app.toolbar_selected = Some(ToolbarHover::Play);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.toolbar_selected, Some(ToolbarHover::Play));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn direct_shortcuts_remain_independent_of_toolbar_focus() {
        let (mut test_app, _requests) = app(false);
        test_app.form = None;
        test_app.toolbar_selected = Some(ToolbarHover::Delete);
        key(&mut test_app, KeyCode::Char('n'));
        assert!(!test_app.form.as_ref().unwrap().is_list_maker());
        assert!(test_app.deleting.is_none());

        let (mut test_app, _requests) = app(false);
        test_app.form = None;
        test_app.toolbar_selected = Some(ToolbarHover::Play);
        key(&mut test_app, KeyCode::Char('e'));
        assert_eq!(test_app.form.as_ref().unwrap().title.text, "Task 1");

        let (mut test_app, requests) = app(false);
        test_app.form = None;
        test_app.tasks[0].status = Status::Done;
        test_app.column = 2;
        test_app.toolbar_selected = Some(ToolbarHover::New);
        key(&mut test_app, KeyCode::Char('d'));
        assert!(matches!(requests.try_recv().unwrap(), Work::Duplicate(_)));

        let (mut test_app, _requests) = app(false);
        test_app.form = None;
        test_app.toolbar_selected = Some(ToolbarHover::Edit);
        key(&mut test_app, KeyCode::Char('o'));
        assert!(test_app.form.as_ref().unwrap().is_list_maker());

        let (mut test_app, requests) = app(false);
        test_app.form = None;
        test_app.toolbar_selected = Some(ToolbarHover::ListMaker);
        key(&mut test_app, KeyCode::Delete);
        assert!(matches!(requests.try_recv().unwrap(), Work::Delete(_)));

        let (mut test_app, requests) = app(false);
        test_app.form = None;
        test_app.toolbar_selected = Some(ToolbarHover::Refresh);
        key(&mut test_app, KeyCode::Char(' '));
        assert!(matches!(requests.try_recv().unwrap(), Work::Playback(true)));
    }

    #[test]
    fn mouse_hover_never_changes_toolbar_focus_and_board_clicks_restore_columns() {
        let (mut app, _requests) = app(false);
        app.form = None;
        render(&mut app, 140, 30);
        let new_task = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::New))
            .unwrap()
            .rect;
        let task = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, 0)))
            .unwrap()
            .rect;

        move_mouse(&mut app, new_task.x, new_task.y);
        assert_eq!(app.toolbar_selected, None);
        assert_eq!(
            app.menu_hovered,
            Some(MenuHover::Toolbar(ToolbarHover::New))
        );

        app.toolbar_selected = Some(ToolbarHover::Edit);
        move_mouse(&mut app, new_task.x, new_task.y);
        assert_eq!(app.toolbar_selected, Some(ToolbarHover::Edit));
        move_mouse(&mut app, task.x, task.y);
        assert_eq!(app.toolbar_selected, Some(ToolbarHover::Edit));

        click(&mut app, task.x, task.y);
        assert_eq!(app.toolbar_selected, None);
        assert_eq!(app.column, 0);

        app.toolbar_selected = Some(ToolbarHover::Play);
        let empty_column = app.geometry.columns[1];
        click(
            &mut app,
            empty_column.x + empty_column.width / 2,
            empty_column.bottom().saturating_sub(2),
        );
        assert_eq!(app.toolbar_selected, None);
        assert_eq!(app.column, 1);

        app.toolbar_selected = None;
        click(&mut app, new_task.x, new_task.y);
        assert_eq!(app.toolbar_selected, Some(ToolbarHover::New));
        assert!(app.form.is_some());
    }
    #[test]
    fn connection_enter_and_mouse_picks_share_the_committed_board_selection() {
        for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
            let (mut app, requests) = app(false);
            app.form = None;
            app.tasks = vec![task(1), task(2)];
            app.dashboard_view = dashboard;
            app.select_task_in_view(task(2).id, dashboard);
            render(&mut app, 120, 40);
            let connect = app
                .geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::Connect))
                .unwrap()
                .rect;
            move_mouse(&mut app, connect.x, connect.y);
            click(&mut app, connect.x, connect.y);
            key(&mut app, KeyCode::Enter);
            assert_eq!(
                app.connections.source,
                Some(connection::task_ref(task(2).id))
            );
            key(&mut app, KeyCode::Esc);

            key(&mut app, KeyCode::F(8));
            render(&mut app, 120, 40);
            let first = app
                .geometry
                .hits
                .iter()
                .find(|hit| app.task_id_for_target(&hit.target) == Some(task(1).id))
                .unwrap()
                .rect;
            click(&mut app, first.x, first.y);
            assert_eq!(
                app.board_reference(),
                Some(connection::task_ref(task(1).id))
            );
            assert_eq!(app.connections.source, app.board_reference());
            key(
                &mut app,
                if dashboard == DashboardView::Dag {
                    KeyCode::Right
                } else {
                    KeyCode::Down
                },
            );
            move_mouse(&mut app, connect.x, connect.y);
            assert_eq!(
                app.board_reference(),
                Some(connection::task_ref(task(2).id))
            );
            key(&mut app, KeyCode::Enter);
            assert!(app.connections.modal());
            assert!(requests.try_recv().is_err());
            app.paste("Choose a destination.");
            app.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
            let Work::Connection(request) = requests.try_recv().unwrap() else {
                panic!("connection save");
            };
            let body = request.body.unwrap();
            assert_eq!(
                body["configuration"]["source"],
                connection::task_ref(task(1).id)
            );
            assert_eq!(
                body["configuration"]["options"][0]["target"],
                connection::task_ref(task(2).id)
            );
        }
    }
    #[test]
    fn connect_commits_a_pending_dag_click_before_enter_reads_the_source() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.dashboard_view = DashboardView::Dag;
        app.tasks = vec![task(1), task(2)];
        render(&mut app, 120, 40);
        let second = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::DagTask(1)))
            .unwrap()
            .rect;
        click(&mut app, second.x, second.y);
        key(&mut app, KeyCode::F(8));
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            app.connections.source,
            Some(connection::task_ref(task(2).id))
        );
        assert_eq!(app.board_reference(), app.connections.source);
        assert!(requests.try_recv().is_err());
    }
    #[test]
    fn route_selection_hides_but_preserves_task_cursor_until_returning_to_board() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks = vec![task(1), task(2), task(3)];
        app.connections.connections = vec![
            serde_json::json!({"id":"first","configuration":{"source":connection::task_ref(task(1).id),
                "options":[{"id":"a","target":connection::task_ref(task(2).id)}]}}),
            serde_json::json!({"id":"second","configuration":{"source":connection::task_ref(task(2).id),
                "options":[{"id":"b","target":connection::task_ref(task(3).id)}]}}),
        ];
        render(&mut app, 120, 40);
        key(&mut app, KeyCode::F(6));
        assert_eq!(app.connections.selected.as_deref(), Some("first"));
        key(&mut app, KeyCode::Right);
        assert_eq!(app.connections.selected.as_deref(), Some("second"));
        let route = app
            .connections
            .arrow_hits
            .iter()
            .rev()
            .find(|(_, id)| id == "second")
            .unwrap()
            .0;
        move_mouse(&mut app, route.x, route.y);
        assert_eq!(app.connections.hovered_route.as_deref(), Some("second"));
        assert!(app.selected_task().is_none());
        assert!(app.board_reference().is_none());
        assert_eq!(app.selected[0], 0);
        let connect = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Connect))
            .unwrap()
            .rect;
        move_mouse(&mut app, connect.x, connect.y);
        assert_eq!(app.connections.selected.as_deref(), Some("second"));
        assert!(app.selected_task().is_none());
        key(&mut app, KeyCode::Char('d'));
        assert!(requests.try_recv().is_err());
        key(&mut app, KeyCode::Delete);
        assert!(app.deleting.is_none());
        let Work::Connection(request) = requests.try_recv().unwrap() else {
            panic!("Delete must target the selected connection, not the preserved task cursor");
        };
        assert_eq!(request.method, reqwest::Method::DELETE);
        assert_eq!(request.path, "/api/connections/second");
        key(&mut app, KeyCode::Tab);
        assert!(!app.connections.route_focus);
        assert_eq!(app.selected_task().unwrap().id, task(1).id);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn contextual_edit_mouse_and_keyboard_respect_exclusive_board_selection() {
        for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
            let (mut app, requests) = app(false);
            app.form = None;
            app.dashboard_view = dashboard;
            app.tasks.push(task(2));
            app.connections.connections.push(serde_json::json!({
                "id":"saved","revision":1,
                "configuration":{"source":connection::task_ref(task(1).id), "kind":"human",
                    "description":"Choose", "max_traversals":1, "timeout_seconds":30,
                    "options":[{"id":"choice","label":"Next","target":connection::task_ref(task(2).id)}]}
            }));
            render(&mut app, 120, 40);
            let edit = app
                .geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::Edit))
                .expect("editing is available for the selected task")
                .rect;
            let route = app.connections.arrow_hits.first().unwrap().0;
            click(&mut app, route.x, route.y);
            assert!(app.selected_task().is_none());
            move_mouse(&mut app, edit.x, edit.y);
            assert_eq!(
                app.menu_hovered,
                Some(MenuHover::Toolbar(ToolbarHover::Edit))
            );
            click(&mut app, edit.x, edit.y);
            assert!(app.connections.modal());
            assert!(app.form.is_none());
            render(&mut app, 120, 40);
            key(&mut app, KeyCode::Esc);
            render(&mut app, 120, 40);
            click(&mut app, edit.x, edit.y);
            assert!(app.connections.modal());
            key(&mut app, KeyCode::Esc);
            let task_hit = app
                .geometry
                .hits
                .iter()
                .find(|hit| app.task_id_for_target(&hit.target) == Some(task(2).id))
                .unwrap()
                .rect;
            let x = task_hit.x + 1;
            let y = task_hit.y + task_hit.height / 2;
            click(&mut app, x, y);
            left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
            assert!(app.connections.selected.is_none());
            assert_eq!(app.selected_task().unwrap().id, task(2).id);
            key(&mut app, KeyCode::Char('e'));
            assert_eq!(
                app.form.as_ref().unwrap().task_id.as_deref(),
                Some(task(2).id.to_string().as_str())
            );
            assert!(!app.connections.modal());
            key(&mut app, KeyCode::Esc);
            // Opening the task editor legitimately queued discovery reads.
            requests.try_iter().for_each(drop);
            render(&mut app, 120, 40);
            let board = if dashboard == DashboardView::Dag {
                app.geometry.dag
            } else {
                app.geometry.columns[0]
            };
            let blank = (board.y + 1..board.bottom() - 1)
                .rev()
                .flat_map(|y| (board.x + 1..board.right() - 1).rev().map(move |x| (x, y)))
                .find(|&(x, y)| {
                    app.geometry.target(x, y).is_none()
                        && app
                            .connections
                            .arrow_hits
                            .iter()
                            .all(|(rect, _)| !view::contains(*rect, x, y))
                })
                .unwrap();
            click(&mut app, blank.0, blank.1);
            left_mouse(
                &mut app,
                MouseEventKind::Up(MouseButton::Left),
                blank.0,
                blank.1,
            );
            assert!(app.selected_task().is_none());
            assert!(app.connections.selected.is_none());
            move_mouse(&mut app, edit.x, edit.y);
            assert_eq!(app.menu_hovered, None);
            click(&mut app, edit.x, edit.y);
            key(&mut app, KeyCode::Char('e'));
            key(&mut app, KeyCode::Char('d'));
            key(&mut app, KeyCode::Delete);
            assert!(app.form.is_none());
            assert!(app.deleting.is_none());
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn connect_is_keyboard_reachable_and_mouse_cancellable_while_picking() {
        let (mut app, requests) = app(false);
        app.form = None;
        render(&mut app, 120, 40);
        app.focus_toolbar(ToolbarHover::New);
        key(&mut app, KeyCode::Right);
        key(&mut app, KeyCode::Enter);
        assert!(app.connections.picking);
        render(&mut app, 120, 40);
        let connect = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Connect))
            .unwrap()
            .rect;
        move_mouse(&mut app, connect.x, connect.y);
        assert_eq!(
            app.menu_hovered,
            Some(MenuHover::Toolbar(ToolbarHover::Connect))
        );
        click(&mut app, connect.x, connect.y);
        assert!(!app.connections.picking);
        key(&mut app, KeyCode::Char('c'));
        render(&mut app, 120, 40);
        key(&mut app, KeyCode::Up);
        assert_eq!(app.toolbar_selected, Some(ToolbarHover::Connect));
        key(&mut app, KeyCode::Enter);
        assert!(!app.connections.picking);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn f3_leaves_the_board_and_selection_unchanged() {
        let (mut app, requests) = app(false);
        app.form = None;
        let task = app.selected_task().map(|task| task.id);
        let view = app.dashboard_view;
        key(&mut app, KeyCode::F(3));
        assert_eq!(app.selected_task().map(|task| task.id), task);
        assert_eq!(app.dashboard_view, view);
        assert!(app.form.is_none() && !app.connections.modal() && !app.inspector.modal());
        assert!(requests.try_recv().is_err());
    }
    #[test]
    fn project_activity_includes_connection_execution() {
        let paused_queue = QueueState::default();
        let mut paused_with_active_task = QueueState::default();
        paused_with_active_task.active_task_ids = vec![uuid::Uuid::from_u128(30)];
        assert_eq!(
            App::derived_project_activity(
                &paused_with_active_task,
                &serde_json::json!({"generations":[]}),
                &serde_json::json!({"decisions":[]}),
            ),
            ProjectActivity::Paused
        );
        assert_eq!(
            App::derived_project_activity(
                &paused_queue,
                &serde_json::json!({"generations":[{"status":"running"}]}),
                &serde_json::json!({"decisions":[]}),
            ),
            ProjectActivity::Running
        );
        assert_eq!(
            App::derived_project_activity(
                &paused_queue,
                &serde_json::json!({"generations":[{"status":"succeeded"}]}),
                &serde_json::json!({"decisions":[{"status":"evaluating"}]}),
            ),
            ProjectActivity::Running
        );
        assert_eq!(
            App::derived_project_activity(
                &paused_queue,
                &serde_json::json!({"generations":[{"status":"succeeded"}]}),
                &serde_json::json!({"decisions":[{"status":"resolved"}]}),
            ),
            ProjectActivity::Paused
        );
    }
    #[test]
    fn switching_projects_never_dispatches_queue_playback() {
        let (mut app, requests) = app(false);
        let first = uuid::Uuid::from_u128(11);
        let second = uuid::Uuid::from_u128(12);
        app.projects = vec![
            herdr_trackr::types::Project {
                id: first,
                name: "First".into(),
                max_parallel_tasks: 1,
                max_agents: 16,
                workspace_binding: Default::default(),
            },
            herdr_trackr::types::Project {
                id: second,
                name: "Second".into(),
                max_parallel_tasks: 1,
                max_agents: 16,
                workspace_binding: Default::default(),
            },
        ];
        app.project_id = Some(first);

        app.select_project(1);

        assert_eq!(app.project_id, Some(second));
        assert!(
            requests
                .try_iter()
                .all(|work| !matches!(work, Work::Playback(_)))
        );
    }
    #[test]
    fn stale_project_snapshot_is_discarded() {
        let (mut app, _) = app(false);
        app.project_id = Some(uuid::Uuid::from_u128(21));
        app.update_sender
            .send(Update::ProjectRead(
                uuid::Uuid::from_u128(22),
                0,
                Box::new(Update::Snapshot(
                    Ok(TaskList {
                        managed_agents: Vec::new(),
                        default_model: None,
                        ordering_version: 0,
                        tasks: vec![task(2)],
                        afk_deletions: Vec::new(),
                    }),
                    Ok(QueueState::default()),
                )),
            ))
            .unwrap();

        assert!(!app.receive());
        assert_eq!(app.tasks, vec![task(1)]);
    }

    #[test]
    fn rapid_return_to_a_project_rejects_old_selection_and_snapshot_responses() {
        let (mut app, _requests, first, second) = project_tabs_app();
        let original = app.project_request;
        app.select_project(1);
        let second_request = app.project_request;
        app.select_project(0);
        let latest = app.project_request;
        let snapshot = |id, request, task_id| {
            Update::ProjectRead(
                id,
                request,
                Box::new(Update::Snapshot(
                    Ok(TaskList {
                        managed_agents: Vec::new(),
                        default_model: None,
                        ordering_version: task_id,
                        tasks: vec![task(task_id.into())],
                        afk_deletions: Vec::new(),
                    }),
                    Ok(QueueState::default()),
                )),
            )
        };
        app.update_sender.send(snapshot(first, latest, 3)).unwrap();
        app.update_sender
            .send(Update::ProjectSelected(
                second,
                second_request,
                Ok(herdr_trackr::types::ProjectList {
                    projects: vec![app.projects[1].clone()],
                    selected_project_id: Some(second),
                }),
            ))
            .unwrap();
        app.update_sender
            .send(snapshot(second, second_request, 2))
            .unwrap();
        app.update_sender
            .send(snapshot(first, original, 1))
            .unwrap();

        app.receive();
        assert_eq!(app.project_id, Some(first));
        assert_eq!(app.projects.len(), 2);
        assert_eq!(app.tasks, vec![task(3)]);
        assert_eq!(app.ordering_version, 3);
        assert!(!app.refresh_pending);
    }

    #[test]
    fn a_completed_write_fences_a_concurrent_navigation_snapshot() {
        let (mut app, _requests, _, second) = project_tabs_app();
        app.select_project(1);
        let request = app.project_request;
        app.busy = true;
        let saved = task(7);
        let form = Form::new(TaskKind::Standard, None, None, Default::default(), &[]);
        app.update_sender
            .send(Update::Scoped(
                second,
                Box::new(Update::Saved(Box::new(form), Ok(saved.clone()))),
            ))
            .unwrap();
        app.update_sender
            .send(Update::ProjectRead(
                second,
                request,
                Box::new(Update::Snapshot(
                    Ok(TaskList {
                        managed_agents: Vec::new(),
                        default_model: None,
                        ordering_version: 0,
                        tasks: Vec::new(),
                        afk_deletions: Vec::new(),
                    }),
                    Ok(QueueState::default()),
                )),
            ))
            .unwrap();

        app.receive();
        assert_eq!(app.tasks, vec![saved]);
        assert_eq!(app.project_id, Some(second));
        assert!(!app.busy);
    }

    #[test]
    fn switching_after_a_write_does_not_wait_for_the_old_boards_reconciliation() {
        let (mut app, _requests, first, second) = project_tabs_app();
        app.busy = true;
        app.update_sender
            .send(Update::Scoped(
                first,
                Box::new(Update::Duplicated(Ok(task(9)))),
            ))
            .unwrap();
        app.receive();
        assert!(app.busy);
        app.select_project(1);
        assert_eq!(app.project_id, Some(second));
        assert!(
            !app.busy,
            "only an obsolete read remained, not a pending write"
        );
    }

    #[test]
    fn an_uncertain_save_keeps_its_original_draft_after_navigation() {
        let (mut app, requests, first, second) = project_tabs_app();
        app.open(false);
        let mut submitted = app.form.as_ref().unwrap().clone();
        submitted.title.text = "Original project draft".into();
        submitted.uncertain = true;
        app.busy = true;
        app.select_project(1);
        app.update_sender
            .send(Update::Scoped(
                first,
                Box::new(Update::Saved(
                    Box::new(submitted),
                    Err("Outcome unknown".into()),
                )),
            ))
            .unwrap();
        app.receive();
        assert_eq!(app.project_id, Some(second));
        assert!(app.form.is_none());
        assert!(!app.busy);

        app.select_project(0);
        let restored = app.form.as_ref().unwrap();
        assert_eq!(restored.title.text, "Original project draft");
        assert!(restored.uncertain);
        assert!(
            requests
                .try_iter()
                .all(|work| !matches!(work, Work::Save(_)))
        );
        app.save();
        assert!(
            requests
                .try_iter()
                .all(|work| !matches!(work, Work::Save(_)))
        );
    }

    #[test]
    fn launcher_project_selection_switches_an_open_dashboard() {
        let (mut app, _, first, second) = project_tabs_app();
        let changes = |app: &App, revision, project| ProjectChanges {
            revision: uuid::Uuid::from_u128(revision),
            listing: ProjectList { projects: app.projects.clone(), selected_project_id: Some(project) },
            error: None,
        };
        let initial = changes(&app, 101, first);
        app.receive_project_changes(Ok(initial));
        assert_eq!(app.project_id, Some(first));
        let selected = changes(&app, 102, second);
        app.receive_project_changes(Ok(selected));
        assert_eq!(app.project_id, Some(second));
    }

    #[test]
    fn membership_refresh_keeps_the_locally_selected_project() {
        let (mut app, _) = app(false);
        let local = uuid::Uuid::from_u128(41);
        let remote = uuid::Uuid::from_u128(42);
        app.project_id = Some(local);
        app.update_sender
            .send(Update::ProjectMembership(Ok(ProjectChanges {
                revision: uuid::Uuid::from_u128(62),
                error: None,
                listing: ProjectList {
                    projects: vec![
                        herdr_trackr::types::Project {
                            id: local,
                            name: "Local".into(),
                            max_parallel_tasks: 1,
                            max_agents: 16,
                            workspace_binding: Default::default(),
                        },
                        herdr_trackr::types::Project {
                            id: remote,
                            name: "Added elsewhere".into(),
                            max_parallel_tasks: 1,
                            max_agents: 16,
                            workspace_binding: Default::default(),
                        },
                    ],
                    selected_project_id: Some(remote),
                },
            })))
            .unwrap();

        assert!(app.receive());
        assert_eq!(app.project_id, Some(local));
        assert_eq!(app.projects.len(), 2);
    }

    #[test]
    fn workspace_changes_preserve_navigation_and_tabs_through_source_failure() {
        let (mut app, _requests, first, second) = project_tabs_app();
        let listing = ProjectList {
            projects: app.projects.clone(),
            selected_project_id: Some(first),
        };
        app.receive_project_changes(Ok(ProjectChanges {
            revision: uuid::Uuid::from_u128(101),
            listing: listing.clone(),
            error: None,
        }));
        app.select_project(1);
        let request = app.project_request;
        app.receive_project_changes(Ok(ProjectChanges {
            revision: uuid::Uuid::from_u128(102),
            listing: listing.clone(),
            error: None,
        }));
        assert_eq!(app.project_id, Some(second));
        assert_eq!(app.project_request, request);

        app.receive_project_changes(Err("Disconnected".into()));
        app.receive_project_changes(Ok(ProjectChanges {
            revision: uuid::Uuid::from_u128(103),
            listing: ProjectList {
                projects: Vec::new(),
                selected_project_id: None,
            },
            error: Some("Workspace source unavailable".into()),
        }));
        assert_eq!(app.projects, listing.projects);
        assert_eq!(app.project_id, Some(second));
        assert_eq!(app.project_request, request);
        assert!(app.project_watch_error.is_some());

        // Recovery can change the diagnostic without changing the revision.
        app.receive_project_changes(Ok(ProjectChanges {
            revision: uuid::Uuid::from_u128(103),
            listing,
            error: None,
        }));
        assert!(app.project_watch_error.is_none());
        assert_eq!(app.project_id, Some(second));
        app.receive_project_changes(Ok(ProjectChanges {
            revision: uuid::Uuid::from_u128(104),
            listing: ProjectList {
                projects: Vec::new(),
                selected_project_id: None,
            },
            error: None,
        }));
        assert_eq!(app.project_id, None);
        assert!(app.projects.is_empty());
        render(&mut app, 80, 24);
        assert!(
            !app.geometry
                .hits
                .iter()
                .any(|hit| matches!(hit.target, Target::Project(_)))
        );
        assert!(
            app.geometry
                .hits
                .iter()
                .any(|hit| matches!(hit.target, Target::ProjectCreate))
        );
    }
    fn project_tabs_app() -> (App, Receiver<Work>, uuid::Uuid, uuid::Uuid) {
        let (mut app, requests) = app(false);
        let first = uuid::Uuid::from_u128(51);
        let second = uuid::Uuid::from_u128(52);
        app.form = None;
        app.projects = vec![
            Project {
                id: first,
                name: "Project 1".into(),
                max_parallel_tasks: 1,
                max_agents: 16,
                workspace_binding: Default::default(),
            },
            Project {
                id: second,
                name: "Project 3".into(),
                max_parallel_tasks: 1,
                max_agents: 16,
                workspace_binding: Default::default(),
            },
        ];
        app.project_id = Some(first);
        app.project_source = Some(Ok(ProjectNativeSource {
            source: ProjectSourceKind::Single,
            editor: ProjectEditorCapability::NotInstrumented,
            private_creation_enabled: false,
        }));
        (app, requests, first, second)
    }

    #[test]
    fn pending_writes_keep_control_pixels_without_allowing_dispatch() {
        fn controls(app: &mut App) -> Vec<ratatui::buffer::Cell> {
            let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
            terminal.draw(|frame| view::draw(frame, app)).unwrap();
            let mut cells = Vec::new();
            for hit in &app.geometry.hits {
                if matches!(
                    hit.target,
                    Target::New
                        | Target::Connect
                        | Target::ListMaker
                        | Target::Refresh
                        | Target::Play
                        | Target::ProjectSave
                        | Target::ProjectLoad
                        | Target::UserPresence(_)
                        | Target::KanbanTab
                        | Target::DagTab
                ) {
                    for y in hit.rect.y..hit.rect.bottom() {
                        for x in hit.rect.x..hit.rect.right() {
                            cells.push(terminal.backend().buffer()[(x, y)].clone());
                        }
                    }
                }
            }
            cells
        }
        let (mut app, requests, _, _) = project_tabs_app();
        let before = controls(&mut app);
        let id = app.tasks[0].id.to_string();
        app.begin_delete(id.clone());
        assert!(
            requests
                .try_iter()
                .any(|work| matches!(work, Work::Delete(value) if value == id))
        );
        assert_eq!(controls(&mut app), before);
        assert!(!app.toolbar_available(ToolbarHover::New));
        app.dispatch_toolbar(ToolbarHover::New);
        assert!(app.form.is_none());
        assert!(requests.try_recv().is_err());

        app.busy = false;
        app.tasks.clear();
        let before = controls(&mut app);
        app.create_next_project();
        requests.try_iter().for_each(drop);
        assert_eq!(controls(&mut app), before);
        assert!(!app.toolbar_available(ToolbarHover::New));
        assert!(!app.toolbar_presented(ToolbarHover::Edit));
        for control in [
            ToolbarHover::New,
            ToolbarHover::Connect,
            ToolbarHover::ListMaker,
            ToolbarHover::Play,
        ] {
            app.dispatch_toolbar(control);
        }
        assert!(app.form.is_none());
        assert!(!app.connections.picking);
        assert!(requests.try_recv().is_err());
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        assert!((0..140).all(|x| terminal.backend().buffer()[(x, 3)].fg != view::RED));

        let operation_id = app.project_id.unwrap();
        app.receive_project_creation(
            operation_id,
            Err(network::Failure {
                message: "native service disconnected".into(),
                uncertain: true,
            }),
        );
        assert!(app.inspector.modal());
        assert!(!app.toolbar_presented(ToolbarHover::New));
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("native service disconnected"));
    }

    #[test]
    fn footer_is_message_free_while_diagnostics_retain_errors() {
        let (mut app, _) = app(false);
        app.form = None;
        render(&mut app, 140, 40);
        let mut terminal = Terminal::new(TestBackend::new(140, 1)).unwrap();
        let mut geometry = Geometry::default();
        terminal
            .draw(|frame| inspector::footer(frame, &mut app, frame.area(), &mut geometry))
            .unwrap();
        let before = terminal.backend().buffer().clone();
        app.busy = true;
        app.message = "delete operation failed".into();
        app.queue.error = Some("queue service disconnected".into());
        app.connections.message = "stale connection feedback".into();
        terminal
            .draw(|frame| inspector::footer(frame, &mut app, frame.area(), &mut geometry))
            .unwrap();
        assert_eq!(terminal.backend().buffer(), &before);
        assert!(
            geometry
                .hits
                .iter()
                .any(|hit| matches!(hit.target, Target::Dock(inspector::Action::Todos)))
        );
        assert!(
            !geometry
                .hits
                .iter()
                .any(|hit| matches!(hit.target, Target::Dock(inspector::Action::Status)))
        );
        app.busy = false;
        app.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT));
        assert!(app.inspector.modal());
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("delete operation failed"));
        assert!(screen.contains("queue service disconnected"));
    }

    #[test]
    fn compact_footer_keeps_all_screenshot_hotkeys_visible_with_workspace_status() {
        let (mut app, _, _, _) = project_tabs_app();
        let mut terminal = Terminal::new(TestBackend::new(80, 1)).unwrap();
        let mut geometry = Geometry::default();
        terminal
            .draw(|frame| inspector::footer(frame, &mut app, frame.area(), &mut geometry))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for key in ["Alt⇧Z", "Alt⇧X", "Alt⇧C"] {
            assert!(
                screen.contains(key),
                "Missing usable screenshot control: {screen}"
            );
        }
        for action in [inspector::Action::Todos, inspector::Action::Help] {
            assert!(geometry.hits.iter().any(|hit| {
                matches!(&hit.target, Target::Dock(value) if value == &action)
                    && !hit.rect.is_empty()
            }));
        }
    }

    #[test]
    fn provisional_workspace_footer_renders_only_task_counter() {
        let (mut app, _requests, _, _) = project_tabs_app();
        app.create_next_project();
        let provisional = app.project_id;
        let mut terminal = Terminal::new(TestBackend::new(140, 1)).unwrap();
        let mut geometry = Geometry::default();
        terminal
            .draw(|frame| inspector::footer(frame, &mut app, frame.area(), &mut geometry))
            .unwrap();
        let pending = terminal.backend().buffer().clone();
        app.project_id = None;
        terminal
            .draw(|frame| inspector::footer(frame, &mut app, frame.area(), &mut geometry))
            .unwrap();
        assert_eq!(terminal.backend().buffer(), &pending);
        app.project_id = provisional;
        app.projects.last_mut().unwrap().name = "Workspace creation unresolved".into();
        terminal
            .draw(|frame| inspector::footer(frame, &mut app, frame.area(), &mut geometry))
            .unwrap();
        assert_eq!(terminal.backend().buffer(), &pending);
    }

    #[test]
    fn a_hidden_header_does_not_keep_scheduling_animation_frames() {
        let (mut app, _requests) = app(false);
        app.connections.scene.enabled = true;
        app.project_tab_scroll.maximum = 8;
        app.project_tab_scroll.wheel(true, Instant::now(), true);
        assert!(app.project_tab_scroll.frame_wait(Instant::now()).is_some());
        render(&mut app, 140, 40);
        assert!(app.project_tab_scroll.frame_wait(Instant::now()).is_none());
    }

    #[test]
    fn project_tab_motion_retargets_without_losing_credit_and_settles_after_missed_frames() {
        let start = Instant::now();
        let mut scroll = ProjectTabScroll {
            maximum: 8,
            ..Default::default()
        };
        let mut expected_credit = 0usize;
        for (milliseconds, forward) in [
            (0, true),
            (20, true),
            (35, true),
            (50, false),
            (65, true),
            (80, true),
            (95, true),
            (110, true),
        ] {
            let now = start + Duration::from_millis(milliseconds);
            let before = scroll.position_at(now);
            scroll.wheel(forward, now, true);
            expected_credit = if forward {
                expected_credit.saturating_add(3).min(16)
            } else {
                expected_credit.saturating_sub(3)
            };
            assert!((scroll.position_at(now) - before).abs() < 0.000_001);
            assert_eq!(scroll.offset, expected_credit / 2);
        }
        let expected = scroll.position_at(start + Duration::from_millis(130));
        scroll.wheel(true, start + Duration::from_millis(120), true);
        assert_eq!(
            scroll.position_at(start + Duration::from_millis(130)),
            expected
        );
        let late = start + Duration::from_secs(2);
        assert!(
            scroll.frame_wait(late).is_some(),
            "the final frame must not be lost"
        );
        assert_eq!(scroll.paint_position(late), (expected_credit / 2) as f64);
        assert!(scroll.frame_wait(late).is_none());
        scroll.wheel(true, late, true);
        assert!(
            scroll.frame_wait(late).is_none(),
            "a clamped wheel must not restart motion"
        );
    }

    #[test]
    fn project_tab_reduced_motion_and_text_fallback_keep_exact_wheel_endpoints() {
        for (reduced_motion, graphics) in [(true, true), (false, false)] {
            let mut scroll = ProjectTabScroll {
                maximum: 5,
                reduced_motion,
                ..Default::default()
            };
            let now = Instant::now();
            for (forward, endpoint) in [
                (true, 1),
                (true, 3),
                (true, 4),
                (true, 5),
                (false, 3),
                (false, 2),
                (false, 0),
                (false, 0),
            ] {
                scroll.wheel(forward, now, graphics);
                assert_eq!(scroll.paint_position(now), f64::from(endpoint));
                assert!(scroll.frame_wait(now).is_none());
            }
        }
    }

    #[test]
    fn overflow_project_wheel_browses_both_ends_without_selecting_or_snapping() {
        let (mut app, requests, _, _) = project_tabs_app();
        app.projects = (0..20)
            .map(|index| Project {
                max_agents: 16,
                id: uuid::Uuid::from_u128(index + 1),
                name: format!("Project {index}"),
                max_parallel_tasks: 1,
                workspace_binding: Default::default(),
            })
            .collect();
        let selected = app.projects[0].id;
        app.project_id = Some(selected);
        render(&mut app, 90, 24);
        let strip = app.geometry.project_tabs;
        let mut reached = vec![false; app.projects.len()];
        for direction in [MouseEventKind::ScrollRight, MouseEventKind::ScrollLeft] {
            for step in 0..app.project_tab_scroll.maximum.saturating_mul(2).div_ceil(3) + 1 {
                for hit in &app.geometry.hits {
                    if let Target::Project(index) = hit.target
                        && hit.content.width > 0
                    {
                        reached[index] = true;
                    }
                }
                scroll_mouse(&mut app, direction, strip.x + 1, strip.y + 1);
                let offset = app.project_tab_scroll.offset;
                if direction == MouseEventKind::ScrollRight && step < 2 {
                    assert_eq!(offset, [1, 3][step], "two notches move three cells");
                }
                render(&mut app, 90, 24);
                assert_eq!(app.project_tab_scroll.offset, offset);
                assert_eq!(app.project_id, Some(selected));
            }
            if direction == MouseEventKind::ScrollRight {
                assert_eq!(
                    app.project_tab_scroll.offset,
                    app.project_tab_scroll.maximum
                );
                assert!(
                    !app.geometry
                        .hits
                        .iter()
                        .any(|hit| matches!(hit.target, Target::Project(0)))
                );
                assert!(
                    app.geometry
                        .hits
                        .iter()
                        .any(|hit| matches!(hit.target, Target::Project(19)))
                );
            } else {
                assert_eq!(app.project_tab_scroll.offset, 0);
                assert!(
                    app.geometry
                        .hits
                        .iter()
                        .any(|hit| matches!(hit.target, Target::Project(0)))
                );
            }
        }
        assert!(reached.into_iter().all(|visible| visible));
        assert!(requests.try_recv().is_err());
        scroll_mouse(
            &mut app,
            MouseEventKind::ScrollDown,
            strip.x + 1,
            strip.y + 1,
        );
        assert_eq!(app.project_tab_scroll.offset, 1);
        scroll_mouse(&mut app, MouseEventKind::ScrollUp, strip.x + 1, strip.y + 1);
        assert_eq!(app.project_tab_scroll.offset, 0);

        app.project_id = Some(app.projects[19].id);
        render(&mut app, 90, 24);
        assert!(
            app.geometry
                .hits
                .iter()
                .any(|hit| { matches!(hit.target, Target::Project(19)) && hit.content.width > 0 })
        );
        app.project_id = Some(selected);
        render(&mut app, 90, 24);
        assert_eq!(app.project_tab_scroll.offset, 0);
    }

    #[test]
    fn empty_board_shortcut_and_plus_create_directly_without_a_descriptor() {
        let (mut app, requests, _, _) = project_tabs_app();
        app.reset_project_board();
        app.project_id = None;
        app.projects.clear();
        app.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT));
        assert!(app.project_action.is_none());
        let first = requests.try_iter().find_map(|work| match work {
            Work::CreateProject(body) => Some(body),
            _ => None,
        }).unwrap();
        app.receive_project_creation(first.operation_id, Err(network::Failure {
            message: "Editable source unavailable".into(), uncertain: false,
        }));
        assert!(app.project_id.is_none() && app.project_creation.is_none());
        assert!(!requests.try_iter().any(|work| matches!(work, Work::CreateProject(_))));
        key(&mut app, KeyCode::Esc);
        assert!(!app.inspector.modal());
        render(&mut app, 80, 24);
        let plus = app.geometry.hits.iter().find(|h| matches!(h.target, Target::ProjectCreate)).unwrap().content;
        click(&mut app, plus.x, plus.y);
        assert!(app.project_action.is_none());
        let second = requests.try_iter().find_map(|work| match work {
            Work::CreateProject(body) => Some(body),
            _ => None,
        }).unwrap();
        assert_ne!(first.operation_id, second.operation_id);
    }

    #[test]
    fn paired_workspace_create_retries_the_original_request_after_navigation() {
        let (mut app, requests, _, _) = project_tabs_app();
        app.project_source = Some(Ok(ProjectNativeSource {
            source: ProjectSourceKind::Legacy, editor: ProjectEditorCapability::NotInstrumented,
            private_creation_enabled: true,
        }));
        render(&mut app, 80, 24);
        let plus = app.geometry.hits.iter().find(|h| matches!(h.target, Target::ProjectCreate)).unwrap().content;
        click(&mut app, plus.x, plus.y);
        assert!(app.project_action.is_none());
        let sent = requests.try_iter().find_map(|w| match w {
            Work::CreateProject(body) => Some(body), _ => None,
        }).unwrap();
        app.select_project(1);
        app.receive_project_creation(sent.operation_id, Err(network::Failure { message: "Disconnected".into(), uncertain: true }));
        key(&mut app, KeyCode::Esc);
        app.project_source = Some(Err("Descriptor unavailable".into()));
        app.create_next_project();
        let retry = requests.try_iter().find_map(|w| match w {
            Work::CreateProject(body) => Some(body), _ => None,
        }).unwrap();
        assert_eq!(retry, sent);
    }

    #[test]
    fn only_confirmed_single_profile_polls_global_focus() {
        let (mut app, requests, first, second) = project_tabs_app();
        app.refresh();
        assert!(requests.try_iter().any(|w| matches!(w, Work::Hierarchy { single_source: true, .. })));
        app.select_project(1);
        let epoch = requests.try_iter().find_map(|w| match w {
            Work::Hierarchy { epoch, single_source: false } => Some(epoch), _ => None,
        }).unwrap();
        let mut foreign = HerdrHierarchy::default();
        foreign.focused_agent_id = Some("foreign".into());
        for id in [first, second] {
            app.update_sender.send(Update::Scoped(id, Box::new(Update::SingleSourceHierarchy(
                epoch, Ok(foreign.clone()),
            )))).unwrap();
        }
        app.receive();
        assert_eq!(app.project_id, Some(second));
        assert!(app.hierarchy.focused_agent_id.is_none());
    }

    #[test]
    fn catalog_replies_must_match_current_workspace_and_request() {
        let (mut app, requests, first, second) = project_tabs_app();
        let old = app.catalog_request;
        app.select_project(1);
        let current = requests.try_iter().find_map(|w| match w { Work::ProjectCatalog(n) => Some(n), _ => None }).unwrap();
        let descriptor = |source, editor| Ok(ProjectNativeSource { source, editor, private_creation_enabled: true });
        for (id, serial) in [(first, current), (second, old)] {
            app.update_sender.send(Update::ProjectNativeSource(id, serial, descriptor(
                ProjectSourceKind::PrivateEditor, ProjectEditorCapability::RequiresLiveAttestation))).unwrap();
            app.update_sender.send(Update::Models(id, serial, Ok(models::Catalog {
                models: vec![Model { name: "Foreign".into(), selector: "wrong/model".into() }],
                roster_order: Default::default(),
            }))).unwrap();
        }
        app.receive();
        assert!(app.project_source.is_none() && app.models.is_empty() && app.models_loading);
        app.update_sender.send(Update::ProjectNativeSource(second, current, descriptor(
            ProjectSourceKind::Legacy, ProjectEditorCapability::NotInstrumented))).unwrap();
        app.receive();
        assert!(app.native_source_summary().contains("Legacy · Context editor: not instrumented"));
        app.update_sender.send(Update::ProjectNativeSource(second, current, descriptor(
            ProjectSourceKind::PrivateEditor, ProjectEditorCapability::RequiresLiveAttestation))).unwrap();
        app.receive();
        assert!(app.native_source_summary().contains("Editable · Context editor: requires a verified live connection"));
        app.update_sender.send(Update::ProjectNativeSource(second, current, Ok(ProjectNativeSource {
            source: ProjectSourceKind::Single, editor: ProjectEditorCapability::RequiresLiveAttestation,
            private_creation_enabled: false,
        }))).unwrap();
        app.receive();
        assert!(app.single_source());
        assert!(app.native_source_summary().contains("Single · Context editor: requires a verified live connection"));
    }

    #[test]
    fn project_creation_replays_unknown_request_without_overriding_newer_navigation() {
        let (mut app, requests, _, second) = project_tabs_app();
        render(&mut app, 80, 24);
        let plus = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::ProjectCreate))
            .unwrap()
            .content;
        click(&mut app, plus.x, plus.y);
        let body = requests
            .try_iter()
            .find_map(|work| match work {
                Work::CreateProject(body) => Some(body),
                Work::ProjectScope(None, _) => None,
                _ => panic!("provisional creation must not dispatch project work"),
            })
            .expect("one plus click must immediately create");
        assert_eq!(app.project_id, Some(body.operation_id));
        assert!(!app.busy);
        assert_eq!(app.tasks.len(), 0);
        assert!(!app.toolbar_available(ToolbarHover::New));
        assert_eq!(body.name, None);
        assert_eq!(app.project_action, None);
        app.create_next_project();
        assert!(
            requests.try_recv().is_err(),
            "an in-flight create cannot be duplicated"
        );

        app.select_project(1);
        assert_eq!(app.project_id, Some(second));
        app.update_sender
            .send(Update::ProjectCreated(
                body.operation_id,
                Err(network::Failure {
                    message: "Connection lost".into(),
                    uncertain: true,
                }),
            ))
            .unwrap();
        app.receive();
        assert!(app.project_files.feedback.is_some());
        assert!(app.inspector.modal());
        key(&mut app, KeyCode::Esc);
        assert!(!app.inspector.modal());
        while requests.try_recv().is_ok() {}
        app.begin_project_rename(second);
        key(&mut app, KeyCode::Esc);
        app.create_next_project();
        let Work::CreateProject(retry) = requests.try_recv().unwrap() else {
            panic!("retry expected")
        };
        assert_eq!(retry, body);

        // A rejected retry cannot erase the original unknown outcome.
        app.update_sender
            .send(Update::ProjectCreated(
                body.operation_id,
                Err(network::Failure {
                    message: "Retry rejected".into(),
                    uncertain: false,
                }),
            ))
            .unwrap();
        app.receive();
        while requests.try_recv().is_ok() {}
        app.create_next_project();
        let Work::CreateProject(retry) = requests.try_recv().unwrap() else {
            panic!("same uncertain operation expected")
        };
        assert_eq!(retry, body);

        let created = Project {
            max_agents: 16,
            id: uuid::Uuid::from_u128(90),
            name: "Workspace 3".into(),
            max_parallel_tasks: 1,
            workspace_binding: herdr_trackr::types::WorkspaceBinding {
                operation: Some(herdr_trackr::types::WorkspaceOperation {
                    operation_id: body.operation_id,
                    kind: "create".into(),
                    state: "completed".into(),
                    error: None,
                }),
                ..Default::default()
            },
        };
        app.update_sender
            .send(Update::ProjectCreated(
                uuid::Uuid::from_u128(91),
                Ok(created.clone()),
            ))
            .unwrap();
        app.receive();
        assert!(!app.projects.iter().any(|project| project.id == created.id));
        app.update_sender
            .send(Update::ProjectCreated(
                body.operation_id,
                Ok(created.clone()),
            ))
            .unwrap();
        app.receive();
        assert_eq!(
            app.project_id,
            Some(second),
            "late creation must not steal navigation"
        );
        assert!(app.projects.iter().any(|project| project.id == created.id));
        assert!(
            requests
                .try_iter()
                .all(|work| !matches!(work, Work::SelectProject(id) if id == created.id))
        );
        app.create_next_project();
        let next = requests
            .try_iter()
            .find_map(|work| match work {
                Work::CreateProject(body) => Some(body),
                _ => None,
            })
            .expect("a resolved operation permits a new workspace");
        assert_ne!(next.operation_id, body.operation_id);
        let mut failed = created;
        failed.id = uuid::Uuid::from_u128(92);
        let receipt = failed.workspace_binding.operation.as_mut().unwrap();
        receipt.operation_id = next.operation_id;
        receipt.state = "failed".into();
        let failed_id = failed.id;
        app.update_sender
            .send(Update::ProjectCreated(next.operation_id, Ok(failed)))
            .unwrap();
        key(&mut app, KeyCode::Esc);
        assert!(!app.inspector.modal());
        app.project_files.feedback = None;
        app.receive();
        assert_eq!(app.project_id, Some(second));
        assert!(!app.projects.iter().any(|project| project.id == failed_id));
        assert!(app.project_creation.is_none());
        assert!(app.project_files.feedback.is_some());
        assert!(app.inspector.modal());
    }

    #[test]
    fn provisional_creation_survives_membership_and_reconciles_receipt_once() {
        let (mut app, requests, first, _) = project_tabs_app();
        let existing = app.projects.clone();
        app.create_next_project();
        let operation_id = app.project_id.unwrap();
        requests.try_iter().for_each(drop);
        app.receive_project_membership(ProjectList {
            projects: existing.clone(),
            selected_project_id: Some(first),
        }, false);
        assert_eq!(app.project_id, Some(operation_id));
        assert_eq!(app.projects.len(), existing.len() + 1);
        app.open_kind(false, TaskKind::Standard);
        app.play();
        assert!(app.form.is_none());
        assert!(requests.try_iter().all(|work| !matches!(
            work,
            Work::Save(_) | Work::Playback(_) | Work::ProjectScope(Some(_), _)
        )));
        let created = Project {
            max_agents: 16,
            id: uuid::Uuid::from_u128(90),
            name: "Workspace 3".into(),
            max_parallel_tasks: 1,
            workspace_binding: herdr_trackr::types::WorkspaceBinding {
                operation: Some(herdr_trackr::types::WorkspaceOperation {
                    operation_id,
                    kind: "create".into(),
                    state: "completed".into(),
                    error: None,
                }),
                ..Default::default()
            },
        };
        let mut projects = existing;
        projects.push(created.clone());
        app.receive_project_membership(ProjectList {
            projects,
            selected_project_id: Some(first),
        }, false);
        assert_eq!(app.project_id, Some(created.id));
        assert!(
            !app.projects
                .iter()
                .any(|project| project.id == operation_id)
        );
        app.receive_project_creation(operation_id, Ok(created.clone()));
        assert_eq!(
            app.projects
                .iter()
                .filter(|project| project.id == created.id)
                .count(),
            1
        );
        assert_eq!(app.project_id, Some(created.id));
    }

    #[test]
    fn uncertain_project_rename_preserves_request_and_owner_across_navigation() {
        let (mut app, requests, first, second) = project_tabs_app();
        let second_name = app.projects[1].name.clone();
        app.projects[0].workspace_binding.revision = 7;
        app.begin_project_rename(first);
        app.project_draft.name = input::Input::new("First renamed");
        app.submit_project_rename(first);
        let Work::RenameProject(owner, operation_id, body) = requests.try_recv().unwrap() else {
            panic!("rename expected")
        };
        assert_eq!(owner, first);
        app.select_project(1);
        app.begin_project_rename(second);
        app.project_draft.name = input::Input::new("Second draft");
        app.update_sender
            .send(Update::ProjectRenamed(
                first,
                operation_id,
                Err(network::Failure {
                    message: "Connection lost".into(),
                    uncertain: true,
                }),
            ))
            .unwrap();
        app.receive();
        assert_eq!(app.project_id, Some(second));
        assert_eq!(app.project_draft.name.text, "Second draft");
        assert!(!app.project_draft.uncertain);
        app.projects[0].workspace_binding.revision = 99;
        app.begin_project_rename(first);
        app.paste("must not change uncertain input");
        key(&mut app, KeyCode::F(5));
        while requests.try_recv().is_ok() {}
        app.submit_project_rename(first);
        let Work::RenameProject(retry_owner, retry_operation, retry) = requests.try_recv().unwrap()
        else {
            panic!("same rename expected")
        };
        assert_eq!(
            (retry_owner, retry_operation, retry),
            (first, operation_id, body)
        );

        let mut renamed = app.projects[0].clone();
        renamed.name = "First renamed".into();
        renamed.workspace_binding.operation = Some(herdr_trackr::types::WorkspaceOperation {
            operation_id,
            kind: "rename".into(),
            state: "completed".into(),
            error: None,
        });
        let mut wrong_project = renamed.clone();
        wrong_project.id = second;
        app.update_sender
            .send(Update::ProjectRenamed(
                first,
                operation_id,
                Ok(wrong_project),
            ))
            .unwrap();
        app.receive();
        assert_eq!(app.projects[1].name, second_name);
        assert!(app.project_draft.uncertain);
        app.begin_project_rename(second);
        app.update_sender
            .send(Update::ProjectRenamed(first, operation_id, Ok(renamed)))
            .unwrap();
        app.receive();
        assert_eq!(app.projects[0].name, "First renamed");
        assert_eq!(app.project_id, Some(second));
        assert_eq!(
            app.project_action,
            Some(ProjectAction::Rename { id: second })
        );
        assert_eq!(app.project_draft.name.text, "Second draft");
    }

    #[test]
    fn project_tabs_switch_immediately_by_click_and_shift_arrows_while_busy() {
        let (mut app, requests, first, second) = project_tabs_app();
        app.busy = true;
        render(&mut app, 80, 24);
        let second_tab = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Project(1)))
            .unwrap()
            .content;
        click(&mut app, second_tab.x, second_tab.y);
        assert_eq!(app.project_id, Some(second));
        assert!(
            app.tasks.is_empty(),
            "the previous board must disappear immediately"
        );
        app.key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        assert_eq!(app.project_id, Some(first));
        app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert_eq!(app.project_id, Some(second));
        assert!(
            app.busy,
            "navigation must not release an outstanding mutation guard"
        );
        assert!(
            requests
                .try_iter()
                .all(|work| !matches!(work, Work::Playback(_)))
        );
    }

    #[test]
    fn project_board_reset_preserves_backend_wide_usage_status() {
        let (mut app, _, _, _) = project_tabs_app();
        app.queue.playing = true;
        app.queue.error = Some("project failure".into());
        app.queue.usage.checked_at_ms = Some(42);
        app.queue.usage.error = Some("provider report".into());
        let usage = app.queue.usage.clone();

        app.reset_project_board();

        assert_eq!(app.queue.usage, usage);
        assert!(!app.queue.playing);
        assert_eq!(app.queue.error, None);
    }

    #[test]
    fn project_rename_uses_field_boundaries_and_nearest_footer_without_editing_from_buttons() {
        let (mut app, requests, first, _) = project_tabs_app();
        app.begin_project_rename(first);
        app.project_draft.name = input::Input::new("workspace");
        render(&mut app, 100, 30);
        key(&mut app, KeyCode::End);
        app.key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        assert_eq!(app.project_draft.name.selection(), Some((8, 9)));
        key(&mut app, KeyCode::Left);
        assert_eq!(app.menu_focus, 0);
        assert_eq!(app.project_draft.name.cursor, 8);
        key(&mut app, KeyCode::Down);
        assert_eq!(app.menu_focus, 2, "Cancel is directly beneath the name field");
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Right);
        assert_eq!(app.menu_focus, 2);
        key(&mut app, KeyCode::Left);
        assert_eq!(app.menu_focus, 1);
        app.paste("ignored");
        assert_eq!(app.project_draft.name.text, "workspace");
        key(&mut app, KeyCode::Up);
        assert_eq!(app.menu_focus, 0);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        assert!(app.project_action.is_none());
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn project_and_task_delete_buttons_only_move_horizontally() {
        for project in [true, false] {
            let (mut app, requests, first, _) = project_tabs_app();
            if project {
                app.begin_project_delete(first);
            } else {
                app.deleting = Some(app.tasks[0].id.to_string());
                app.menu_focus = 0;
            }
            render(&mut app, 100, 30);
            key(&mut app, KeyCode::Down);
            key(&mut app, KeyCode::Left);
            assert_eq!(app.menu_focus, 0);
            key(&mut app, KeyCode::Right);
            key(&mut app, KeyCode::Up);
            key(&mut app, KeyCode::Right);
            assert_eq!(app.menu_focus, 1);
            key(&mut app, KeyCode::Enter);
            assert!(app.deleting.is_none() && app.project_action.is_none());
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn file_explorer_arrows_reach_rows_and_both_footer_actions() {
        use herdr_trackr::project_saves::{ProjectSaveList, SavedProject};
        for (count, close) in [(2, false), (2, true), (0, true), (40, false)] {
            let (mut app, requests, _, _) = project_tabs_app();
            app.open_project_files();
            let Work::ProjectSaves(request) = requests.try_recv().unwrap() else { panic!("missing listing") };
            app.project_files.dialog.as_mut().unwrap().listing = Some(ProjectSaveList {
                directory: "saves".into(),
                saves: (0..count).map(|i| SavedProject {
                    filename: format!("save-{i}.json"), project_name: format!("Project {i}"),
                    saved_at_ms: 0, task_count: 2,
                }).collect(),
            });
            app.receive_project_picker(request, project_files::PickerResult::Explorer("test".into()));
            render(&mut app, 120, 40);
            let mut expected = 1;
            if count == 40 {
                let visible = app.geometry.hits.iter().filter(|hit| matches!(hit.target, Target::ProjectFile(_))).count();
                assert!(visible > 0 && visible < count);
                for _ in 0..visible { key(&mut app, KeyCode::Down); }
                key(&mut app, KeyCode::Enter); // Next visible page, not a jump over hidden files
                render(&mut app, 120, 40);
                assert!(app.geometry.hits.iter().any(|hit| matches!(hit.target, Target::ProjectFile(i) if i == visible)));
                expected = visible;
            } else if count != 0 {
                key(&mut app, KeyCode::Down); // second file
                key(&mut app, KeyCode::Down); // Load
                key(&mut app, KeyCode::Right); // Close
                if !close {
                    key(&mut app, KeyCode::Up); // bottom visible file
                    key(&mut app, KeyCode::Down); // Load
                }
            }
            key(&mut app, KeyCode::Enter);
            if close {
                assert!(app.project_files.dialog.is_none());
                assert!(requests.try_recv().is_err());
            } else {
                assert!(matches!(requests.try_recv(), Ok(Work::LoadProject(file)) if file == format!("save-{expected}.json")));
            }
        }
    }

    #[test]
    fn imported_history_pages_skip_disabled_directions_and_activate_focused_action() {
        let (mut app, requests, first, _) = project_tabs_app();
        app.open_project_history(first);
        let Work::ProjectHistory(request, _) = requests.try_recv().unwrap() else { panic!("missing history") };
        app.receive_project_history(request, Ok(herdr_trackr::project_saves::ArchivedProjectHistory {
            archives: (0..80).map(serde_json::Value::from).collect(),
        }));
        render(&mut app, 90, 24);
        let has = |app: &App, down: bool| app.geometry.hits.iter().any(|hit|
            matches!(hit.target, Target::ProjectFilePage(value) if value == down));
        assert!(!has(&app, false) && has(&app, true));
        key(&mut app, KeyCode::Left); // Prev is disabled
        key(&mut app, KeyCode::Enter); // Next
        render(&mut app, 90, 24);
        assert!(has(&app, false) && has(&app, true));
        key(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Enter); // Prev
        render(&mut app, 90, 24);
        assert!(!has(&app, false));
        key(&mut app, KeyCode::End);
        render(&mut app, 90, 24);
        assert!(has(&app, false) && !has(&app, true));
        key(&mut app, KeyCode::Right); // skip disabled Next to Close
        key(&mut app, KeyCode::Enter);
        assert!(app.project_files.dialog.is_none());
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn workspace_goal_decisions_follow_scope_and_bind_both_choices_to_the_review_revision() {
        use herdr_trackr::types::{ProjectGoals, WorkspaceGoalReview};
        let (mut app, requests, first, second) = project_tabs_app();
        let send = app.update_sender.clone();
        let report = |app: &mut App, id, epoch, revision| {
            send.send(Update::ProjectRead(id, epoch, Box::new(Update::GoalsReview(id, Ok(WorkspaceGoalReview {
                revision, decision_required: true, reason: Some("No actionable objective.".into()),
            }))))).unwrap();
            app.receive();
            render(app, 100, 40);
        };
        let epoch = app.project_request;
        report(&mut app, second, epoch, 8);
        assert!(!app.interventions.has_pending());
        report(&mut app, first, epoch, 4);
        assert!(app.interventions.modal());
        key(&mut app, KeyCode::Enter); // Rewrite
        let Work::ReadProjectGoals(id, session) = requests.try_recv().unwrap() else { panic!("missing rewrite GET"); };
        assert_eq!(id, first);
        app.receive_project_goals(id, session, Ok(ProjectGoals { revision: 4, goals: "unclear".into() }));
        assert!(!app.project_goals.can_save(), "unchanged is not a rewrite");
        key(&mut app, KeyCode::Esc);
        render(&mut app, 100, 40);
        assert!(app.interventions.modal(), "canceling the editor leaves the same decision open");
        key(&mut app, KeyCode::Right);
        report(&mut app, first, epoch, 4); // duplicate read must preserve focused choice
        key(&mut app, KeyCode::Enter); // Auto-fill
        let Work::SaveProjectGoals(id, session, body) = requests.try_recv().unwrap() else { panic!("missing clear PUT"); };
        assert_eq!((id, body.expected_revision, body.goals.as_str()), (first, 4, ""));
        key(&mut app, KeyCode::Enter);
        assert!(requests.try_recv().is_err(), "do not resubmit a pending choice");
        app.receive_project_goals(id, session, Err(network::Failure { message: "Goals changed.".into(), uncertain: false }));
        assert!(!app.project_goals.can_save());
        key(&mut app, KeyCode::Esc);
        report(&mut app, first, epoch, 5);
        key(&mut app, KeyCode::Enter);
        let Work::ReadProjectGoals(id, session) = requests.try_recv().unwrap() else { panic!("missing new GET"); };
        app.receive_project_goals(id, session, Ok(ProjectGoals { revision: 6, goals: "newer".into() }));
        assert!(!app.project_goals.editable(), "a newer GET must not silently rebase a decision");
        key(&mut app, KeyCode::Esc);
        report(&mut app, first, epoch, 6);
        key(&mut app, KeyCode::Enter);
        let Work::ReadProjectGoals(id, session) = requests.try_recv().unwrap() else { panic!("missing current GET"); };
        app.receive_project_goals(id, session, Ok(ProjectGoals { revision: 6, goals: "newer".into() }));
        app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.paste("  Build a reproducible test suite.\n");
        app.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let Work::SaveProjectGoals(id, session, body) = requests.try_recv().unwrap() else { panic!("missing rewrite PUT"); };
        assert_eq!((id, body.expected_revision, body.goals.as_str()), (first, 6, "  Build a reproducible test suite.\n"));
        app.receive_project_goals(id, session, Ok(ProjectGoals { revision: 7, goals: body.goals }));
        report(&mut app, first, epoch, 6);
        assert!(!app.interventions.has_pending(), "a poll started before the save cannot resurrect its decision");
        report(&mut app, first, epoch, 8);
        app.select_project(1);
        report(&mut app, first, epoch, 9);
        assert_eq!(app.project_id, Some(second));
        assert!(!app.interventions.modal() && !app.interventions.has_pending());
    }

    #[test]
    fn goals_and_orchestrate_scope_candidate_submission_to_the_displayed_check() {
        use completion::Control;
        use herdr_trackr::types::{CompletionCheckState, CompletionCheckStatus as Verdict};
        for orchestrate in [false, true] {
            let (mut app, requests, active, other) = project_tabs_app();
            let project = if orchestrate { app.orchestrate(); active } else { app.begin_project_goals(other); other };
            let session = match requests.try_recv().unwrap() {
                Work::ReadProjectGoals(id, session) | Work::ReadOrchestrateGoals(id, session) if id == project => session,
                _ => panic!("expected a session-scoped goals read"),
            };
            while requests.try_recv().is_ok() {} // Ordinary board refreshes from opening Orchestrate.
            let read = |app: &mut App, session, state| {
                app.update_sender.send(Update::CompletionCheck(project, session, Ok(state))).unwrap();
                app.receive();
            };
            let mut state = CompletionCheckState { project_id: project, goals_revision: 7, checker_id: None,
                criteria: None, status: Verdict::Unconfigured, candidate_sha256: None, findings: None };
            read(&mut app, session, state.clone());
            render(&mut app, 120, 44);
            assert!(!app.geometry.hits.iter().any(|h| matches!(h.target, Target::Completion(_))));
            state.checker_id = Some("opaque-checker".into());
            state.criteria = Some("Exact criterion".into());
            state.findings = Some("Checker unavailable".into());
            state.status = Verdict::Inconclusive;
            read(&mut app, uuid::Uuid::new_v4(), state.clone());
            render(&mut app, 120, 44);
            assert!(!app.geometry.hits.iter().any(|h| matches!(h.target, Target::Completion(_))));
            let previous = "c".repeat(64);
            if orchestrate { state.candidate_sha256 = Some(previous); }
            read(&mut app, session, state.clone());
            let saved = herdr_trackr::types::ProjectGoals { revision: 7, goals: "Bound goal".into() };
            if orchestrate {
                app.update_sender.send(Update::OrchestrateGoals(project, session, Ok(saved))).unwrap();
            } else {
                app.update_sender.send(Update::ProjectGoals(project, session, Ok(saved))).unwrap();
            }
            app.receive();
            app.paste("unauthorized rewrite");
            if orchestrate {
                assert_eq!(app.form.as_ref().unwrap().goals.as_ref().unwrap().input.text, "Bound goal");
            } else {
                assert_eq!(app.project_goals.input.text, "Bound goal");
                assert!(!app.project_goals.can_save());
            }
            render(&mut app, 120, 44);
            let entry = app.geometry.hits.iter().find(|h| matches!(h.target, Target::Completion(Control::Open))).unwrap().rect;
            if orchestrate { click(&mut app, entry.x, entry.y); } else { key(&mut app, KeyCode::F(6)); }
            let surface = |app: &mut App| {
                let mut terminal = Terminal::new(TestBackend::new(120, 44)).unwrap();
                terminal.draw(|f| view::draw(f, app)).unwrap();
                terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>()
            };
            let text = surface(&mut app);
            for expected in ["Checker: opaque-checker", "Criteria: Exact criterion", "Verdict: inconclusive", "Findings: Checker unavailable"] {
                assert!(text.contains(expected), "missing {expected}");
            }
            app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
            app.paste(&"A".repeat(64));
            key(&mut app, KeyCode::Enter);
            assert!(requests.try_recv().is_err(), "invalid digest cannot mutate the check");
            let next = "b".repeat(64);
            app.paste(&next);
            key(&mut app, KeyCode::Enter);
            let Work::SubmitCompletionCandidate(id, opening, body) = requests.try_recv().unwrap() else { panic!("expected candidate PUT") };
            assert_eq!((id, opening, body.expected_goals_revision, body.expected_candidate_sha256, body.candidate_sha256),
                (project, session, 7, state.candidate_sha256.clone(), next));
            key(&mut app, KeyCode::Enter);
            assert!(requests.try_recv().is_err());
            app.update_sender.send(Update::CompletionCheck(project, session, Err(network::Failure {
                uncertain: false, message: "Candidate changed".into(),
            }))).unwrap();
            app.receive();
            assert!(surface(&mut app).contains("Candidate rejected: Candidate changed"));
            key(&mut app, KeyCode::Enter);
            assert!(requests.try_recv().is_err(), "a rejected write cannot silently rebase");
            key(&mut app, KeyCode::F(5));
            assert!(matches!(requests.try_recv(), Ok(Work::ReadCompletionCheck(id, s)) if (id, s) == (project, session)));
            state.status = Verdict::Failed;
            read(&mut app, session, state);
            assert!(surface(&mut app).contains("Verdict: failed"));
            key(&mut app, KeyCode::Esc);
            render(&mut app, 120, 44);
            assert!(app.geometry.hits.iter().any(|h| matches!(h.target, Target::Completion(Control::Open))));
        }
    }

    #[test]
    fn workspace_goals_field_fills_body_and_keeps_hit_regions_separate() {
        use herdr_trackr::types::ProjectGoals;
        let (mut app, requests, id, _) = project_tabs_app();
        app.begin_project_goals(id);
        let Work::ReadProjectGoals(_, session) = requests.try_recv().unwrap() else { panic!("expected GET"); };
        app.receive_project_goals(id, session, Ok(ProjectGoals { revision: 0, goals: String::new() }));
        for height in [40, 80] {
            let mut terminal = Terminal::new(TestBackend::new(120, height)).unwrap();
            terminal.draw(|f| view::draw(f, &mut app)).unwrap();
            let text = app.geometry.hits.iter().find(|h| matches!(h.target, Target::ProjectGoalsInput { .. })).unwrap().rect;
            let save = app.geometry.hits.iter().find(|h| matches!(h.target, Target::ProjectGoalsSave)).unwrap().rect;
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(text.x - 1, text.y - 2)].symbol(), "W", "label directly above the field border");
            let label: String = (0..buffer.area.width)
                .map(|x| buffer[(x, text.y - 2)].symbol()).collect();
            assert!(label.contains("Workspace Goals (Leave blank to auto-fill): 0/10000"));
            let reference = menu::editor_footer(buffer.area, "Create Task", "", "");
            assert_eq!(buffer[(text.x, text.bottom())].symbol(), "─");
            assert_eq!(save.y - text.bottom(), reference.save.y - reference.divider.y,
                "goals lower border to button upper border matches the Create Task footer");
            assert!(text.intersection(save).is_empty());
            assert_eq!(buffer[(text.right(), text.y)].symbol(), "▲");
            assert_eq!(buffer[(text.right(), text.bottom() - 1)].symbol(), "▼");
            assert!(!app.geometry.hits.iter().any(|h| matches!(h.target, Target::ProjectGoalsRail { .. })));
            key(&mut app, KeyCode::Tab);
            for (x, y) in [(text.x - 1, text.y), (text.x, text.bottom()),
                (text.right(), text.y), (text.right(), text.bottom())] {
                click(&mut app, x, y);
                assert_eq!(app.menu_focus, 1, "inert rail and chrome are not text targets");
            }
            click(&mut app, text.right() - 1, text.bottom() - 1);
            assert_eq!(app.menu_focus, 0);
            app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
            app.key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
            terminal.draw(|f| view::draw(f, &mut app)).unwrap();
            assert!(app.geometry.hits.iter().any(|h| matches!(h.target, Target::ProjectGoalsInput { .. }) && h.rect == text));
        }
        app.paste("1\n2\n3\n4");
        render(&mut app, 20, 8);
        let text = app.geometry.hits.iter().find(|h| matches!(h.target, Target::ProjectGoalsInput { .. })).unwrap().rect;
        assert!(!text.is_empty() && text.height < 3);
        assert!(!app.geometry.hits.iter().any(|h| matches!(h.target, Target::ProjectGoalsRail { .. })));
        let first = app.project_goals.first_row;
        left_mouse(&mut app, MouseEventKind::ScrollUp, text.x, text.y);
        assert!(app.project_goals.first_row < first, "wheel still works without room for arrows");
    }

    #[test]
    fn workspace_goals_scrolls_wrapped_rows_without_moving_the_caret() {
        use herdr_trackr::types::ProjectGoals;
        use ratatui::backend::Backend;
        let (mut app, requests, id, _) = project_tabs_app();
        app.begin_project_goals(id);
        let Work::ReadProjectGoals(_, session) = requests.try_recv().unwrap() else { panic!("expected GET"); };
        let goals = format!("{}\n{}", "w".repeat(145), "line\n".repeat(90));
        app.receive_project_goals(id, session, Ok(ProjectGoals { revision: 0, goals }));
        let mut terminal = Terminal::new(TestBackend::new(96, 38)).unwrap();
        terminal.draw(|f| view::draw(f, &mut app)).unwrap();
        let (text, rows) = app.geometry.hits.iter().find_map(|h| match &h.target {
            Target::ProjectGoalsInput { lines } => Some((h.rect, lines.len())), _ => None,
        }).unwrap();
        let (rail, maximum) = app.geometry.hits.iter().find_map(|h| match h.target {
            Target::ProjectGoalsRail { maximum } => Some((h.rect, maximum)), _ => None,
        }).unwrap();
        assert_eq!((rail.x, rail.y, rail.width, rail.height), (text.right(), text.y, 1, text.height));
        assert!(rows > app.project_goals.input.text.split('\n').count());
        assert_eq!(maximum, rows - usize::from(rail.height));
        left_mouse(&mut app, MouseEventKind::ScrollDown, text.x, text.y);
        assert_eq!(app.project_goals.first_row, 3);
        left_mouse(&mut app, MouseEventKind::ScrollUp, rail.x, rail.y);
        assert_eq!(app.project_goals.first_row, 0);
        click(&mut app, rail.x, rail.bottom() - 1);
        assert_eq!(app.project_goals.first_row, 1);
        click(&mut app, rail.x, rail.y);
        click(&mut app, rail.x, rail.bottom() - 2);
        assert_eq!(app.project_goals.first_row, usize::from(rail.height));
        terminal.draw(|f| view::draw(f, &mut app)).unwrap();
        assert_eq!(app.project_goals.input.cursor, 0);
        assert_eq!(app.project_goals.first_row, usize::from(rail.height));
        let mut hidden = terminal.backend().clone();
        hidden.hide_cursor().unwrap();
        assert!(terminal.backend() == &hidden, "manual scrolling hides an offscreen caret");

        let thumb = (rail.y + 1..rail.bottom() - 1)
            .find(|&y| terminal.backend().buffer()[(rail.x, y)].symbol() == "█").unwrap();
        click(&mut app, rail.x, thumb);
        left_mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), text.x, rail.bottom() + 1);
        assert_eq!(app.project_goals.first_row, maximum, "drag continues outside the rail");
        terminal.draw(|f| view::draw(f, &mut app)).unwrap();
        let last = &terminal.backend().buffer()[(rail.x, rail.bottom() - 2)];
        assert_eq!((last.symbol(), last.fg), ("█", view::MAUVE));
        left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), text.x, rail.bottom() + 1);
        left_mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), rail.x, rail.y);
        assert_eq!(app.project_goals.first_row, maximum, "release ends pointer capture");
        let last_start = app.geometry.hits.iter().find_map(|h| match &h.target {
            Target::ProjectGoalsInput { lines } => Some(lines[maximum].start), _ => None,
        }).unwrap();
        click(&mut app, text.x, text.y);
        assert_eq!(app.project_goals.input.cursor, last_start);
        app.key(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL));
        terminal.draw(|f| view::draw(f, &mut app)).unwrap();
        assert_eq!(app.project_goals.first_row, 0);
        terminal.backend_mut().assert_cursor_position((text.x, text.y));
        key(&mut app, KeyCode::PageDown);
        terminal.draw(|f| view::draw(f, &mut app)).unwrap();
        assert_eq!(app.project_goals.first_row, usize::from(text.height - 1));
        terminal.backend_mut().assert_cursor_position((text.x, text.y));
        app.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::SHIFT));
        terminal.draw(|f| view::draw(f, &mut app)).unwrap();
        assert_eq!((app.project_goals.first_row, app.project_goals.input.cursor), (0, 0));
        assert!(app.project_goals.input.selection().is_some());
        app.key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
        terminal.draw(|f| view::draw(f, &mut app)).unwrap();
        assert_eq!(app.project_goals.first_row, maximum);
        terminal.backend_mut().assert_cursor_position((text.x, text.bottom() - 1));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn workspace_goals_bind_reads_and_writes_to_the_open_editor() {
        use herdr_trackr::types::ProjectGoals;
        let (mut app, requests, first, second) = project_tabs_app();
        let save = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        app.key(KeyEvent::new(KeyCode::F(10), KeyModifiers::SHIFT));
        render(&mut app, 120, 40);
        key(&mut app, KeyCode::End);
        key(&mut app, KeyCode::Enter);
        let Work::ReadProjectGoals(id, old_session) = requests.try_recv().unwrap() else { panic!("expected GET"); };
        assert_eq!(id, first);
        app.paste("not loaded yet");
        app.key(save);
        assert!(requests.try_recv().is_err());
        key(&mut app, KeyCode::Esc);

        // Right-clicking another tab does not change the active board.
        render(&mut app, 120, 40);
        let tab = app.geometry.hits.iter().find(|h| matches!(h.target, Target::Project(1))).unwrap().content;
        app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Right),
            column: tab.x + 1, row: tab.y, modifiers: KeyModifiers::NONE });
        render(&mut app, 120, 40);
        let action = app.geometry.hits.iter().find(|h| matches!(h.target, Target::ProjectGoals)).unwrap().rect;
        click(&mut app, action.x, action.y);
        let Work::ReadProjectGoals(id, session) = requests.try_recv().unwrap() else { panic!("expected GET"); };
        assert_eq!(id, second);
        assert_eq!(app.project_id, Some(first));
        app.receive_project_goals(first, old_session, Ok(ProjectGoals { revision: 3, goals: "wrong".into() }));
        assert!(!app.project_goals.editable());
        app.receive_project_goals(second, session, Ok(ProjectGoals { revision: 7, goals: "saved".into() }));
        for (w, h) in [(120, 40), (38, 16), (20, 8)] {
            render(&mut app, w, h);
            let panel = app.geometry.hits.iter().find(|h| matches!(h.target, Target::ProjectPopup)).unwrap().rect;
            assert!(panel.width < w && panel.width > w / 2 && panel.height > h / 2);
            assert_eq!((panel.x, panel.y), ((w - panel.width) / 2, (h - panel.height) / 2));
            assert!(app.geometry.hits.iter().any(|h| matches!(h.target, Target::ProjectGoalsInput { .. })));
        }
        app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.paste("  café\t雪");
        key(&mut app, KeyCode::Enter);
        app.paste("第二🎯  ");
        let draft = "  café\t雪\n第二🎯  ";
        app.key(save);
        let Work::SaveProjectGoals(id, write_session, body) = requests.try_recv().unwrap() else { panic!("expected PUT"); };
        assert_eq!((id, write_session, body.expected_revision, body.goals.as_str()), (second, session, 7, draft));
        app.key(save);
        key(&mut app, KeyCode::Esc);
        assert!(requests.try_recv().is_err());
        app.receive_project_goals(second, session, Err(network::Failure { uncertain: false, message: "Goals changed.".into() }));
        assert!(app.project_goals.status.contains("Goals changed."));
        assert_eq!(app.project_goals.input.text, draft);
        app.key(save);
        assert!(requests.try_recv().is_err(), "a stale or unconfirmed request cannot be replayed");
        key(&mut app, KeyCode::Esc);
        app.begin_project_goals(second);
        let Work::ReadProjectGoals(_, next_session) = requests.try_recv().unwrap() else { panic!("expected fresh GET"); };
        app.receive_project_goals(second, session, Ok(ProjectGoals { revision: 8, goals: "late".into() }));
        assert!(!app.project_goals.editable());
        app.receive_project_goals(second, next_session, Err(network::Failure { uncertain: false, message: "Unavailable".into() }));
        app.key(save);
        assert!(!app.project_goals.editable() && requests.try_recv().is_err());
    }

    #[test]
    fn workspace_goals_limit_and_clear_use_exact_unicode_text() {
        use herdr_trackr::types::{MAX_PROJECT_GOALS_CHARS, ProjectGoals};
        let (mut app, requests, first, _) = project_tabs_app();
        app.begin_project_goals(first);
        let Work::ReadProjectGoals(_, session) = requests.try_recv().unwrap() else { panic!("expected GET"); };
        app.receive_project_goals(first, session, Ok(ProjectGoals { revision: 1, goals: String::new() }));
        let limit = "🎯".repeat(MAX_PROJECT_GOALS_CHARS);
        app.paste(&limit);
        app.paste("a");
        assert_eq!(app.project_goals.input.text, limit);
        app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        key(&mut app, KeyCode::Backspace);
        render(&mut app, 90, 24);
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Enter);
        let Work::SaveProjectGoals(id, _, body) = requests.try_recv().unwrap() else { panic!("expected clear PUT"); };
        assert_eq!((id, body.expected_revision, body.goals), (first, 1, String::new()));
        app.receive_project_goals(first, session, Ok(ProjectGoals { revision: 2, goals: String::new() }));
        assert!(app.project_action.is_none());
    }

    #[test]
    fn workspace_context_has_three_actions_and_visible_retry_controls() {
        let (mut app, requests, first, _) = project_tabs_app();
        app.open_project_menu(0, None);
        render(&mut app, 120, 40);
        for code in [KeyCode::Char('h'), KeyCode::Char('c')] {
            key(&mut app, code);
            assert_eq!(app.project_action, Some(ProjectAction::Menu { id: first, selected: 0 }));
            assert!(requests.try_recv().is_err());
        }
        key(&mut app, KeyCode::End);
        assert_eq!(app.project_action, Some(ProjectAction::Menu { id: first, selected: 2 }));
        key(&mut app, KeyCode::Down);
        assert_eq!(app.project_action, Some(ProjectAction::Menu { id: first, selected: 2 }));
        key(&mut app, KeyCode::Up);
        assert_eq!(app.project_action, Some(ProjectAction::Menu { id: first, selected: 1 }));
        key(&mut app, KeyCode::Up);
        assert_eq!(app.project_action, Some(ProjectAction::Menu { id: first, selected: 0 }));
        render(&mut app, 120, 40);
        let popup = app.geometry.hits.iter().find(|hit| matches!(hit.target, Target::ProjectPopup)).unwrap().rect;
        assert_eq!(popup.height, 5);
        assert_eq!(app.geometry.hits.iter().filter(|hit|
            matches!(hit.target, Target::ProjectRename | Target::ProjectDelete | Target::ProjectGoals)).count(), 3);
        key(&mut app, KeyCode::Enter);
        for size in [(120, 40), (38, 16), (20, 8)] {
            render(&mut app, size.0, size.1);
            let panel = app.geometry.hits.iter().find(|hit| matches!(hit.target, Target::ProjectPopup)).unwrap().rect;
            assert_eq!(panel.width, size.0.min(56));
            assert!(panel.right() <= size.0 && panel.bottom() <= size.1);
            assert!(app.geometry.hits.iter().any(|hit| matches!(hit.target, Target::ProjectNameInput { .. })));
        }
        app.project_draft.uncertain = true;
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|f| view::draw(f, &mut app)).unwrap();
        let panel = app.geometry.hits.iter().find(|hit| matches!(hit.target, Target::ProjectPopup)).unwrap().rect;
        let buffer = terminal.backend().buffer();
        let visible: String = (panel.y..panel.bottom()).flat_map(|y|
            (panel.x..panel.right()).map(move |x| buffer[(x,y)].symbol())).collect();
        assert!(visible.contains("Outcome unknown.") && visible.contains("same request."));
        for action in [Target::ProjectRenameSave, Target::ProjectCancel] {
            let hit = app.geometry.hits.iter().find(|hit| std::mem::discriminant(&hit.target)
                == std::mem::discriminant(&action)).expect("retry/cancel must be reachable");
            assert!(!hit.rect.is_empty() && hit.rect.intersection(panel) == hit.rect);
        }
    }

    #[test]
    fn workspace_modals_center_and_agent_context_keeps_its_anchor_after_resize() {
        use ratatui::layout::Rect;
        for mouse_activation in [false, true] {
            for deleting in [false, true] {
                let (mut app, requests, _, owner) = project_tabs_app();
                render(&mut app, 146, 21);
                let tab = app.geometry.hits.iter()
                    .find(|hit| matches!(hit.target, Target::Project(1))).unwrap().content;
                let origin = (tab.x, tab.y);
                app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Right),
                    column: origin.0, row: origin.1, modifiers: KeyModifiers::NONE });
                render(&mut app, 146, 21);
                let panel = app.geometry.hits.iter()
                    .find(|hit| matches!(hit.target, Target::ProjectPopup)).unwrap().rect;
                assert_eq!((panel.x, panel.y), origin);
                let point = if mouse_activation {
                    let action = app.geometry.hits.iter().find(|hit| if deleting {
                        matches!(hit.target, Target::ProjectDelete)
                    } else { matches!(hit.target, Target::ProjectRename) }).unwrap().rect;
                    click(&mut app, action.x, action.y);
                    (action.x, action.y)
                } else {
                    key(&mut app, KeyCode::Char(if deleting { 'd' } else { 'r' }));
                    origin
                };
                assert_eq!(app.project_action, Some(if deleting {
                    ProjectAction::Delete { id: owner }
                } else { ProjectAction::Rename { id: owner } }));
                render(&mut app, 146, 21);
                let panel = app.geometry.hits.iter()
                    .find(|hit| matches!(hit.target, Target::ProjectPopup)).unwrap().rect;
                assert_eq!(app.project_context_origin, Some(point));
                assert_eq!((panel.x, panel.y), ((146 - panel.width) / 2, (21 - panel.height) / 2));
                render(&mut app, 20, 8);
                render(&mut app, 146, 21);
                assert_eq!(app.geometry.hits.iter()
                    .find(|hit| matches!(hit.target, Target::ProjectPopup)).unwrap().rect, panel);
                key(&mut app, KeyCode::Esc);
                assert!(requests.try_recv().is_err(), "opening and cancelling never mutates");
            }
        }
        for mouse_activation in [false, true] {
            let (mut app, requests, project, _) = project_tabs_app();
            app.dashboard_view = DashboardView::Dag;
            app.tasks.clear();
            app.hierarchy.agents.clear();
            app.managed_agents = vec![roster_agent(project, 901)];
            render(&mut app, 146, 21);
            let band = app.geometry.dag_context_headers[0].0;
            let origin = (band.x, band.y);
            app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Right),
                column: origin.0, row: origin.1, modifiers: KeyModifiers::NONE });
            render(&mut app, 146, 21);
            let menu = app.geometry.hits.iter()
                .find(|hit| matches!(hit.target, Target::ProjectPopup)).unwrap().rect;
            let point = if mouse_activation {
                let point = (menu.x + 2, menu.y + 1);
                click(&mut app, point.0, point.1);
                point
            } else {
                key(&mut app, KeyCode::Enter);
                origin
            };
            assert_eq!(app.roster.context_origin, Some(point));
            render(&mut app, 146, 21);
            let panel = app.popup_scene.clip;
            assert_eq!(panel, view::project_popup_rect(Rect::new(point.0, point.1, 0, 0),
                38, 10, Rect::new(0, 0, 146, 21)));
            render(&mut app, 20, 8);
            render(&mut app, 146, 21);
            assert_eq!(app.popup_scene.clip, panel);
            key(&mut app, KeyCode::Esc);
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn keyboard_lane_popup_stops_at_edge_and_targets_the_focused_lane() {
        let (mut app, requests, project, _) = project_tabs_app();
        app.dashboard_view = DashboardView::Dag;
        app.tasks.clear();
        app.hierarchy.agents.clear();
        app.managed_agents = vec![roster_agent(project, 901), roster_agent(project, 902)];
        render(&mut app, 120, 40);
        let (rect, owner) = app.geometry.dag_context_headers.last().unwrap().clone();
        app.graph_lanes.set_keyboard_lane(&owner);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Up); // Already on Rename; must not wrap to Delete.
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.roster.context_origin, Some((rect.x, rect.bottom())));
        assert!(requests.try_recv().is_err(), "opening an editor must not mutate the owner");
    }

    #[test]
    fn graph_title_context_targets_exact_idle_owner_and_rejects_stale_geometry() {
        for rename in [true, false] {
            let (mut app, requests, project, _) = project_tabs_app();
            app.dashboard_view = DashboardView::Dag;
            app.tasks.clear();
            app.hierarchy.agents.clear();
            app.managed_agents = vec![roster_agent(project, 901), roster_agent(project, 902)];
            render(&mut app, 120, 40);
            let title = app.geometry.dag_context_headers.last().expect("idle owner title").0;
            app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Right),
                column: title.x, row: title.y, modifiers: KeyModifiers::NONE });
            assert!(requests.try_recv().is_err());
            render(&mut app, 120, 40);
            let panel = app.geometry.hits.iter().find(|hit| matches!(hit.target, Target::ProjectPopup)).unwrap().rect;
            assert_eq!((panel.width, panel.height), (28, 4));
            click(&mut app, panel.x + 2, panel.y + if rename { 1 } else { 2 });
            if rename {
                render(&mut app, 120, 40); // Focus/activation is scoped to the newly rendered rename dialog.
                app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
                key(&mut app, KeyCode::Char('X'));
                key(&mut app, KeyCode::Enter);
                let Work::ManagedAgent(roster::Request::Edit(id, body)) = requests.try_recv().unwrap() else {
                    panic!("context rename must update its exact owner")
                };
                assert_eq!(id, uuid::Uuid::from_u128(902));
                assert_eq!(body["name"], "X");
            } else {
                assert!(matches!(requests.try_recv(),
                    Ok(Work::ManagedAgent(roster::Request::Delete(id))) if id == uuid::Uuid::from_u128(902)));
            }
        }
        let (mut app, requests, project, _) = project_tabs_app();
        app.dashboard_view = DashboardView::Dag;
        app.tasks.clear();
        app.hierarchy.agents.clear();
        app.managed_agents = vec![roster_agent(project, 901)];
        render(&mut app, 120, 40);
        let band = app.geometry.dag_context_headers[0].0;
        let title = band;
        app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Right),
            column: band.x, row: band.y, modifiers: KeyModifiers::NONE });
        assert!(app.graph_lane_menu_key(KeyEvent::from(KeyCode::Null)));
        key(&mut app, KeyCode::Esc);
        let right_click = MouseEvent { kind: MouseEventKind::Down(MouseButton::Right),
            column: title.x, row: title.y, modifiers: KeyModifiers::NONE };
        app.mouse(right_click);
        app.managed_agents.clear();
        key(&mut app, KeyCode::Char('d'));
        assert!(requests.try_recv().is_err());
        app.mouse(right_click);
        assert!(!app.graph_lane_menu_key(KeyEvent::from(KeyCode::Null)));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn graph_native_context_rejects_reused_occupancy_before_and_after_open() {
        use herdr_trackr::types::{AvailableAgent, AvailableSpace, WorkspaceBinding, WorkspaceBindingStatus};
        let (mut app, requests, project, _) = project_tabs_app();
        app.dashboard_view = DashboardView::Dag;
        app.tasks.clear();
        app.managed_agents.clear();
        app.projects[0].workspace_binding = WorkspaceBinding {
            status: WorkspaceBindingStatus::Ready,
            endpoint: Some("http://isolated-native".into()),
            workspace_id: Some("isolated-workspace".into()),
            server_incarnation: Some("isolated-incarnation".into()),
            durable_id: Some(uuid::Uuid::from_u128(990)),
            ..Default::default()
        };
        app.hierarchy.workspaces = vec![AvailableSpace {
            id: "isolated-workspace".into(), name: "Isolated workspace".into(),
            endpoint: "http://isolated-native".into(), server_incarnation: "isolated-incarnation".into(),
            native_durable_id: None,
        }];
        app.hierarchy.agents = vec![AvailableAgent {
            id: "native-context".into(), pane_id: "focus-pane-differs".into(),
            workspace_id: "isolated-workspace".into(), tab_id: "native-context-tab".into(),
            name: "Context fixture".into(), managed_agent_id: None, native_mutable: true,
            context_eligible: false,
            occupancy_id: Some(uuid::Uuid::from_u128(991)), native_session_file: None,
        }];
        render(&mut app, 120, 40);
        let title = app.geometry.dag_context_headers[0].0;
        let right_click = MouseEvent { kind: MouseEventKind::Down(MouseButton::Right),
            column: title.x, row: title.y, modifiers: KeyModifiers::NONE };
        app.mouse(right_click);
        app.hierarchy.agents[0].occupancy_id = Some(uuid::Uuid::from_u128(992));
        key(&mut app, KeyCode::Char('d'));
        assert!(requests.try_recv().is_err());
        app.mouse(right_click);
        assert!(!app.graph_lane_menu_key(KeyEvent::from(KeyCode::Null)));
        click(&mut app, title.x, title.y);
        key(&mut app, KeyCode::Delete);
        assert!(requests.try_recv().is_err(), "stale rendered lane cannot select a replacement for deletion");
        render(&mut app, 120, 40);
        let title = app.geometry.dag_context_headers[0].0;
        app.mouse(MouseEvent { column: title.x, row: title.y, ..right_click });
        key(&mut app, KeyCode::End);
        key(&mut app, KeyCode::Enter);
        let Work::NativeAgent(id, roster::NativeRequest::Delete(pane, target, occupancy)) =
            requests.try_recv().unwrap() else { panic!("current native context must delete exact occupancy") };
        assert_eq!(id, project);
        assert_eq!(pane, "native-context");
        assert_eq!(target.tab_id, "native-context-tab");
        assert_eq!(target.expected_name, "Context fixture");
        assert_eq!(occupancy, uuid::Uuid::from_u128(992));
    }

    #[test]
    fn project_context_actions_rename_and_confirm_delete_before_mutating() {
        let (mut app, requests, _, second) = project_tabs_app();
        render(&mut app, 80, 24);
        let second_tab = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Project(1)))
            .unwrap()
            .content;
        app.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: second_tab.x,
            row: second_tab.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            app.project_action,
            Some(ProjectAction::Menu {
                id: second,
                selected: 0
            })
        );
        render(&mut app, 80, 24);
        let rename = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::ProjectRename))
            .unwrap()
            .rect;
        click(&mut app, rename.x, rename.y);
        assert_eq!(
            app.project_action,
            Some(ProjectAction::Rename { id: second })
        );
        app.project_draft.name = input::Input::new("Rosa's space");
        render(&mut app, 80, 24);
        key(&mut app, KeyCode::Enter);
        let Work::RenameProject(id, _, name) = requests.try_recv().unwrap() else {
            panic!("rename confirmation must send the mutation")
        };
        assert_eq!(id, second);
        assert_eq!(name["name"], "Rosa's space");
        assert_eq!(name["expected_binding_revision"], 0);
        assert!(uuid::Uuid::parse_str(name["operation_id"].as_str().unwrap()).is_ok());

        let (mut app, requests, first, _) = project_tabs_app();
        app.key(KeyEvent::new(KeyCode::Delete, KeyModifiers::ALT));
        assert_eq!(
            app.project_action,
            Some(ProjectAction::Delete { id: first })
        );
        assert!(
            requests.try_recv().is_err(),
            "opening confirmation must not delete"
        );
        key(&mut app, KeyCode::Char('n'));
        assert_eq!(app.project_action, None);
        assert!(requests.try_recv().is_err());

        app.key(KeyEvent::new(KeyCode::Delete, KeyModifiers::ALT));
        render(&mut app, 80, 24);
        key(&mut app, KeyCode::Enter);
        let Work::DeleteProject(id) = requests.try_recv().unwrap() else {
            panic!("explicit confirmation must send delete")
        };
        assert_eq!(id, first);
    }

    #[test]
    fn focused_inspector_preserves_project_shortcuts() {
        for tab in [
            inspector::Tab::Details,
            inspector::Tab::Connections,
            inspector::Tab::Activity,
        ] {
            let (mut app, requests, _, second) = project_tabs_app();
            app.inspector.tab = tab;
            app.inspector.focused = true;
            app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
            assert_eq!(app.project_id, Some(second));
            assert!(
                requests
                    .try_iter()
                    .all(|work| !matches!(work, Work::Playback(_)))
            );
            assert_eq!(app.inspector.tab, tab);
        }
    }

    #[test]
    fn disabled_context_shortcut_preserves_inspector_and_project_actions() {
        for focused in [false, true] {
            let (mut app, requests, first, _) = project_tabs_app();
            app.inspector.tab = inspector::Tab::Activity;
            app.inspector.focused = focused;
            app.key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT));
            assert_eq!(app.inspector.tab, inspector::Tab::Activity);
            assert_eq!(app.inspector.focused, focused);
            assert!(!app.inspector.modal());
            assert!(requests.try_recv().is_err());

            app.key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT));
            assert_eq!(
                app.project_action,
                Some(ProjectAction::Rename { id: first })
            );
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn operation_failure_is_not_hidden_by_playback_or_old_connection_feedback() {
        let (mut app, _) = app(false);
        app.queue.playing = true;
        app.connections.message = "Previous connection operation completed".into();
        app.message = "Pause request rejected by the server".into();
        assert_eq!(inspector::status(&app), app.message);
    }

    #[test]
    fn usage_hover_works_in_both_presence_modes_and_board_views() {
        use herdr_trackr::usage::{UsageWindow, UsageWindowKind};
        for mode in [UserMode::Afk, UserMode::Active] {
            for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
                let (mut app, requests) = app(false);
                app.form = None;
                app.dashboard_view = dashboard;
                app.queue.user_presence.mode = mode;
                app.queue.usage.windows = vec![UsageWindow {
                    provider: "openai-codex".into(),
                    account: "hover-account".into(),
                    scope: "hover-scope".into(),
                    window: UsageWindowKind::FiveHour,
                    used_percent: 42.0,
                    reset_at_ms: Some(usage_display::now_ms() + 3_600_000),
                    duration_ms: Some(18_000_000),
                    window_label: None,
                    limit_label: Some("Hover quota details".into()),
                    reset_label: None,
                    observed_at_ms: usage_display::now_ms(),
                    blocking: false,
                }];
                let mut terminal = Terminal::new(TestBackend::new(150, 30)).unwrap();
                terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
                let meter = terminal
                    .backend()
                    .buffer()
                    .content
                    .windows(3)
                    .position(|cells| {
                        cells[0].symbol() == "5"
                            && cells[1].symbol() == "h"
                            && cells[2].symbol() == " "
                    })
                    .expect("visible 5h meter");
                left_mouse(
                    &mut app,
                    MouseEventKind::Moved,
                    (meter % 150) as u16,
                    (meter / 150) as u16,
                );
                terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(text.contains("5h usage"), "{mode:?} {dashboard:?}");
                assert!(text.contains("Codex"));
                assert!(text.contains("Hover quota details"));
                assert!(text.contains("Resets in"));

                left_mouse(&mut app, MouseEventKind::Moved, 0, 29);
                terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(!text.contains("Hover quota details"));
                assert!(requests.try_recv().is_err(), "hover is display-only");
            }
        }
    }

    #[test]
    fn usage_updates_keep_both_groups_and_board_on_the_same_rows() {
        use herdr_trackr::usage::{UsageWindow, UsageWindowKind};
        let (mut app, _) = app(false);
        app.form = None;
        app.queue.usage.windows = [UsageWindowKind::FiveHour, UsageWindowKind::Weekly]
            .map(|window| UsageWindow {
                provider: "fixture".into(),
                account: "account".into(),
                scope: "scope".into(),
                window,
                used_percent: 9.9,
                reset_at_ms: None,
                duration_ms: None,
                window_label: None,
                limit_label: None,
                reset_label: None,
                observed_at_ms: 1,
                blocking: false,
            })
            .into();
        for width in [40, 60, 100, 150] {
            render(&mut app, width, 30);
            let before = app.geometry.columns[0].y;
            for window in &mut app.queue.usage.windows {
                window.used_percent = 100.0;
                window.blocking = true;
            }
            app.queue.usage.paused = true;
            render(&mut app, width, 30);
            assert_eq!(app.geometry.columns[0].y, before);
            for window in &mut app.queue.usage.windows {
                window.used_percent = 9.9;
                window.blocking = false;
            }
            app.queue.usage.paused = false;
        }
    }
    #[test]
    fn connection_inspector_links_do_not_extend_into_blank_content() {
        let (mut app, _) = app(false);
        app.form = None;
        app.tasks.push(task(2));
        app.inspector.tab = inspector::Tab::Connections;
        app.connections.connections = vec![serde_json::json!({
            "id":"saved", "configuration":{"kind":"human",
                "source":connection::task_ref(task(1).id),
                "options":[{"id":"next","label":"Next","target":connection::task_ref(task(2).id)}]}})];
        render(&mut app, 100, 30);
        let body = app.inspector.body;
        click(&mut app, body.x + 2, body.bottom() - 1);
        assert_eq!(app.selected_task().unwrap().id, task(1).id);
        let link = app.geometry.hits.iter().find(|hit| {
            matches!(hit.target, Target::Dock(inspector::Action::Link(id)) if id == task(2).id)
        }).expect("the destination card is navigable").rect;
        click(&mut app, link.x, link.y);
        assert_eq!(app.selected_task().unwrap().id, task(2).id);
    }

    fn roster_agent(project_id: uuid::Uuid, owner: u128) -> herdr_trackr::types::ManagedAgent {
        herdr_trackr::types::ManagedAgent {
            id: uuid::Uuid::from_u128(owner),
            project_id,
            name: "Same name".into(),
            model: "provider/model".into(),
            color: "#89b4fa".into(),
            paused: false,
        }
    }

    fn assigned_task(id: u128, owner: u128) -> Task {
        let mut task = task(id);
        let agent = roster_agent(task.project_id, owner);
        task.agent_id = Some(agent.id);
        task.assigned_agent = Some(agent);
        task
    }

    #[test]
    fn task_numbers_follow_each_owner_fifo_across_status_and_connection_modes() {
        let (mut app, _) = app(false);
        app.form = None;
        app.managed_agents = vec![
            roster_agent(app.project_id.unwrap(), 41),
            roster_agent(app.project_id.unwrap(), 42),
        ];
        app.tasks = [41, 42, 41, 42, 41, 42, 41].into_iter().enumerate()
            .map(|(index, owner)| assigned_task(index as u128 + 1, owner)).collect();
        app.tasks[2].status = Status::Doing;
        app.tasks[3].status = Status::Doing;
        app.tasks[4].status = Status::Done;
        app.tasks[5].trigger_mode = herdr_trackr::types::TaskTriggerMode::ConnectionOnly;
        let before = app.tasks.clone();
        assert_eq!(app.task_numbers(), &[1, 1, 2, 2, 3, 3, 4]);
        assert_eq!(app.task_numbers().as_ptr(), app.task_numbers().as_ptr(), "reuse between frames");
        assert_eq!(app.tasks, before, "display labels never alter identity or scheduling");
        assert_eq!(
            inspector::task_label(&app, &connection::task_ref(app.tasks[3].id)),
            "#2 Task 4"
        );
        let mut dependent = task(100);
        dependent.prerequisite_ids = vec![app.tasks[3].id];
        assert!(inspector::prerequisite_details(&app, &dependent).contains("Task 2 · Task 4"));

        app.tasks.push(task(8));
        app.tasks.push(task(9));
        app.task_numbers.take();
        assert_eq!(app.task_numbers(), &[1, 1, 2, 2, 3, 3, 4, 1, 2]);
    }

    #[test]
    fn task_number_cache_refreshes_after_reorder_reassignment_and_hierarchy_loss() {
        use herdr_trackr::types::TaskList;
        let (mut app, _) = app(false);
        app.form = None;
        app.managed_agents = vec![
            roster_agent(app.project_id.unwrap(), 41),
            roster_agent(app.project_id.unwrap(), 42),
        ];
        app.tasks = vec![assigned_task(1, 41), assigned_task(2, 42), assigned_task(3, 41)];
        assert_eq!(app.task_numbers(), &[1, 1, 2]);
        let mut reordered = vec![app.tasks[2].clone(), app.tasks[1].clone(), app.tasks[0].clone()];
        let list = |tasks, managed_agents, ordering_version| TaskList {
            tasks, managed_agents, ordering_version, default_model: None, afk_deletions: Vec::new(),
        };
        app.update_sender.send(Update::Reordered(None, Ok(list(
            reordered.clone(), app.managed_agents.clone(), 7,
        )))).unwrap();
        app.receive();
        assert_eq!(app.tasks[0].id, uuid::Uuid::from_u128(3));
        assert_eq!(app.task_numbers(), &[1, 1, 2]);
        assert_eq!(app.ordering_version, 7);
        reordered[0].agent_id = reordered[1].agent_id;
        reordered[0].assigned_agent = reordered[1].assigned_agent.clone();
        app.update_sender.send(Update::Snapshot(
            Ok(list(reordered, app.managed_agents.clone(), 7)), Ok(app.queue.clone()),
        )).unwrap();
        app.receive();
        assert_eq!(app.task_numbers(), &[1, 2, 1]);
        assert_eq!(app.ordering_version, 7);

        let (mut app, _) = completed_owner_followup_app();
        app.tasks.insert(1, task(10));
        assert_eq!(app.task_numbers(), &[1, 1, 2], "native observation shares its managed owner");
        app.hierarchy_unavailable();
        assert_eq!(app.task_numbers(), &[1, 1, 2], "unavailable observation joins unassigned");
        app.tasks.push(task(11));
        app.task_numbers.take();
        assert_eq!(app.task_numbers(), &[1, 1, 2, 3]);
        let hierarchy = app.hierarchy.clone();
        app.accept_hierarchy(hierarchy, false);
        assert_eq!(app.task_numbers(), &[1, 1, 2, 2]);
    }

    #[test]
    fn prerequisite_authoring_and_blockers_include_other_agent_lanes() {
        let (mut app, requests) = app(false);
        app.form = None;
        let prerequisite = assigned_task(1, 41);
        let mut dependent = assigned_task(2, 42);
        dependent.prerequisite_ids = vec![prerequisite.id];
        dependent.blocked_by = vec![prerequisite.id];
        app.tasks = vec![prerequisite.clone(), dependent.clone(), observed_task(3)];
        app.managed_agents = app
            .tasks
            .iter()
            .filter_map(|task| task.assigned_agent.clone())
            .collect();
        app.set_kanban_agent(Some(KanbanAgent::Managed(uuid::Uuid::from_u128(42))));
        app.select_task_in_view(dependent.id, DashboardView::Kanban);
        let details = inspector::prerequisite_details(&app, &dependent);
        assert!(details.contains(&format!(
            "Task 1 · {} · {}",
            prerequisite.title, prerequisite.id
        )));
        assert!(details.contains("UNRESOLVED"));
        app.open_kind(true, TaskKind::Standard);
        let form = app.form.as_mut().unwrap();
        assert_eq!(
            form.prerequisite_choices
                .iter()
                .map(|choice| choice.id)
                .collect::<Vec<_>>(),
            vec![prerequisite.id]
        );
        form.focus = Field::TogglePrerequisite;
        render(&mut app, 80, 30);
        app.form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.form_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        app.save();
        let saved = requests
            .try_iter()
            .find_map(|request| match request {
                Work::Save(form) => Some(form),
                _ => None,
            })
            .expect("ordinary save dispatches the complete draft");
        assert_eq!(saved.prerequisite_ids, vec![prerequisite.id]);
    }

    #[test]
    fn agent_playback_response_preserves_project_intent_and_scoped_roster_identity() {
        let (mut app, _requests, first, second) = project_tabs_app();
        let mut owner = assigned_task(1, 41).assigned_agent.unwrap();
        owner.project_id = first;
        app.managed_agents = vec![owner.clone()];
        app.tasks = vec![assigned_task(1, 41)];
        app.tasks[0].project_id = first;
        app.queue.playing = true;
        owner.paused = true;
        app.update_sender
            .send(Update::Scoped(
                first,
                Box::new(Update::ManagedAgent(Ok(roster::Change::Saved(owner.clone())))),
            ))
            .unwrap();
        app.receive();
        assert!(app.queue.playing, "agent pause cannot pause the project");
        assert!(app.managed_agents[0].paused);
        assert!(app.tasks[0].assigned_agent.as_ref().unwrap().paused);
        app.select_project(1);
        let mut other_owner = assigned_task(2, 42).assigned_agent.unwrap();
        other_owner.project_id = second;
        app.managed_agents = vec![other_owner.clone()];
        owner.paused = false;
        app.update_sender
            .send(Update::Scoped(
                first,
                Box::new(Update::ManagedAgent(Ok(roster::Change::Saved(owner)))),
            ))
            .unwrap();
        app.receive();
        assert_eq!(app.project_id, Some(second));
        assert_eq!(app.managed_agents, vec![other_owner]);
        assert!(
            !app.queue.playing,
            "a late agent Play cannot play another project"
        );
    }

    #[test]
    fn agents_project_control_uses_queue_guards_and_confirmation_without_saving_a_draft() {
        let (mut app, requests) = app(false);
        let draft = format!("{:?}", app.form);
        app.queue.playing = false;
        app.roster.open();
        let click_playback = |app: &mut App| {
            let label = if app.queue.playing {
                "Pause project"
            } else {
                "Play project"
            };
            let width = 140;
            let height = 40;
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| view::draw(frame, app)).unwrap();
            let point = {
                let buffer = terminal.backend().buffer();
                (0..height)
                    .find_map(|y| {
                        (0..=width.saturating_sub(label.len() as u16)).find_map(|x| {
                            label
                                .bytes()
                                .enumerate()
                                .all(|(offset, _)| {
                                    buffer[(x + offset as u16, y)].symbol()
                                        == &label[offset..offset + 1]
                                })
                                .then_some((x, y))
                        })
                    })
                    .expect("visible project playback action")
            };
            click(app, point.0, point.1);
        };

        app.playback_ready = false;
        click_playback(&mut app);
        assert!(
            requests.try_recv().is_err(),
            "startup pause must be confirmed"
        );
        app.playback_ready = true;
        app.project_loading = true;
        click_playback(&mut app);
        assert!(
            requests.try_recv().is_err(),
            "a loading project cannot receive playback"
        );
        app.project_loading = false;
        app.tasks[0].task_kind = TaskKind::PromptUserToCompleteTask;
        app.tasks[0].status = Status::Doing;
        app.queue.active_task_ids = vec![app.tasks[0].id];
        click_playback(&mut app);
        assert!(
            requests.try_recv().is_err(),
            "project prompt guards still apply in Agents"
        );
        app.tasks[0].status = Status::Done;
        click_playback(&mut app);
        assert!(matches!(requests.try_recv(), Ok(Work::Playback(true))));
        assert!(
            !app.queue.playing,
            "a submitted request is not a confirmed project state"
        );
        assert_eq!(format!("{:?}", app.form), draft);
        click_playback(&mut app);
        assert!(
            requests.try_recv().is_err(),
            "pending playback cannot duplicate the request"
        );
        let mut confirmed = app.queue.clone();
        confirmed.playing = true;
        app.update_sender
            .send(Update::Scoped(
                app.project_id.unwrap(),
                Box::new(Update::Playback(Ok(confirmed))),
            ))
            .unwrap();
        app.receive();
        assert!(app.queue.playing);
        // Confirmation schedules background reads before another activation.
        assert!(requests.try_iter().all(|work| !matches!(
            work,
            Work::Playback(_) | Work::Save(_) | Work::GenerateList(_) | Work::ManagedAgent(_)
        )));
        click_playback(&mut app);
        assert!(matches!(requests.try_recv(), Ok(Work::Playback(false))));
        assert!(
            app.queue.playing,
            "Pause also waits for the scoped queue response"
        );
        assert_eq!(format!("{:?}", app.form), draft);
    }

    #[test]
    fn owner_navigation_filters_kanban_order_and_follows_graph_pointer_and_keyboard_selection() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks = vec![
            assigned_task(1, 41),
            assigned_task(2, 42),
            assigned_task(3, 41),
            assigned_task(4, 41),
        ];
        app.managed_agents = [41, 42].map(|id| roster_agent(app.project_id.unwrap(), id)).into();
        app.tasks[3].status = Status::Doing;
        let before = app.tasks.clone();
        app.select_task_in_view(before[0].id, DashboardView::Kanban);
        render(&mut app, 150, 40);
        assert_eq!(
            app.geometry
                .hits
                .iter()
                .filter_map(|hit| app.task_id_for_target(&hit.target))
                .collect::<Vec<_>>(),
            vec![before[0].id, before[2].id, before[3].id],
        );
        key(&mut app, KeyCode::Down);
        assert_eq!(app.selected_task().unwrap().id, before[2].id);
        key(&mut app, KeyCode::Right);
        assert_eq!(app.selected_task().unwrap().id, before[3].id);
        assert_eq!(
            app.kanban_agent,
            Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41)))
        );
        let old_hit = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Task(0, 0)))
            .unwrap()
            .rect;
        app.set_kanban_agent(Some(KanbanAgent::Managed(uuid::Uuid::from_u128(42))));
        click(&mut app, old_hit.x, old_hit.y);
        assert_eq!(
            app.selected_task().unwrap().id,
            before[1].id,
            "old geometry cannot retarget selection"
        );
        render(&mut app, 150, 40);
        assert_eq!(
            app.geometry
                .routing
                .anchors
                .iter()
                .map(|anchor| anchor.reference.clone())
                .collect::<Vec<_>>(),
            vec![connection::task_ref(before[1].id)],
        );
        key(&mut app, KeyCode::Char('v'));
        render(&mut app, 180, 60);
        let first = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::DagTask(0)))
            .unwrap()
            .rect;
        click(&mut app, first.x + 1, first.y + 1);
        assert_eq!(app.selected_task().unwrap().id, before[0].id);
        assert_eq!(
            app.kanban_agent,
            Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41)))
        );
        key(&mut app, KeyCode::Down);
        assert_eq!(app.selected_task().unwrap().id, before[1].id);
        assert_eq!(
            app.kanban_agent,
            Some(KanbanAgent::Managed(uuid::Uuid::from_u128(42)))
        );
        key(&mut app, KeyCode::Char('v'));
        assert_eq!(app.selected_task().unwrap().id, before[1].id);
        assert_eq!(app.tasks, before);
        assert!(requests.try_recv().is_err());
    }

    fn completed_owner_followup_app() -> (App, Receiver<Work>) {
        let (mut app, requests) = app(false);
        app.form = None;
        let mut completed = assigned_task(1, 41);
        completed.status = Status::Done;
        completed.execution_state = ExecutionState::Succeeded;
        completed.assigned_agent.as_mut().unwrap().name = "Trackr Dev Orchestrator".into();
        completed.assigned_agent.as_mut().unwrap().color = "#a6e3a1".into();
        let live = &mut app.hierarchy.agents[0];
        live.pane_id = live.id.clone();
        live.name = "Trackr Dev.Trackr Dev Orchestrator 1".into();
        live.managed_agent_id = completed.agent_id;
        live.occupancy_id = Some(uuid::Uuid::from_u128(901));
        completed.agent_binding = Some(herdr_trackr::types::TaskAgentBinding {
            agent_id: live.id.clone(),
            tab_id: live.tab_id.clone(),
            name: live.name.clone(),
            model: "provider/model".into(),
        });
        let binding = &mut app.projects[0].workspace_binding;
        binding.endpoint = Some(app.hierarchy.workspaces[0].endpoint.clone());
        binding.server_incarnation = Some(app.hierarchy.workspaces[0].server_incarnation.clone());
        binding.durable_id = Some(uuid::Uuid::from_u128(900));
        let mut followup = observed_task(2);
        let source = followup.native_source.as_mut().unwrap();
        source.endpoint = binding.endpoint.clone().unwrap();
        source.agent_id = live.id.clone();
        source.tab_id = live.tab_id.clone();
        source.agent_name = live.name.clone();
        app.managed_agents = vec![completed.assigned_agent.clone().unwrap()];
        app.tasks = vec![completed, followup];
        (app, requests)
    }

    #[test]
    fn live_picks_sync_header_and_open_roster_only_on_explicit_input() {
        let (mut app, requests) = completed_owner_followup_app();
        let managed = app.hierarchy.agents[0].clone();
        let mut native = managed.clone();
        native.id = "pane-direct".into();
        native.managed_agent_id = None;
        native.occupancy_id = Some(uuid::Uuid::from_u128(902));
        native.pane_id = native.id.clone();
        native.tab_id = "tab-direct".into();
        native.name = "Direct test session".into();
        app.hierarchy.agents.push(native.clone());
        let original_tasks = app.tasks.clone();
        key(&mut app, KeyCode::Char('a'));
        render(&mut app, 160, 60);
        assert!(app.roster.active);
        assert!(requests.try_iter().all(|work| !matches!(work, Work::NativeAgent(..))));
        let mut hierarchy = app.hierarchy.clone();
        hierarchy.focused_agent_id = Some(native.id.clone());
        app.update_sender.send(Update::Hierarchy(app.focus_sync.epoch, Ok(hierarchy.clone()))).unwrap();
        app.receive();
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Native(native.id.clone())));
        assert!(requests.try_recv().is_err(), "Herdr focus is never echoed");
        render(&mut app, 160, 60);
        // Up must start from the externally selected native row, not from the
        // initially highlighted managed row, and target the actual runtime name.
        key(&mut app, KeyCode::Up);
        assert!(requests.try_recv().is_err(), "arrows only focus the roster row");
        key(&mut app, KeyCode::Enter);
        let expect_pick = |expected: &herdr_trackr::types::AvailableAgent| {
            let mut picks = requests.try_iter().filter_map(|work| match work {
                Work::NativeAgent(project, roster::NativeRequest::Focus(epoch, pane, target)) =>
                    Some((project, epoch, pane, target)),
                _ => None,
            });
            let (project, epoch, pane, target) = picks.next().expect("explicit agent pick");
            assert!(picks.next().is_none());
            assert_eq!(project, original_tasks[0].project_id);
            assert_eq!(pane, expected.pane_id);
            assert_eq!(target.workspace_id, expected.workspace_id);
            assert_eq!(target.tab_id, expected.tab_id);
            assert_eq!(target.expected_name, expected.name);
            assert_eq!(Some(target.expected_occupancy_id), expected.occupancy_id);
            epoch
        };
        let epoch = expect_pick(&managed);
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Managed(app.managed_agents[0].id)));
        // A stale pre-click poll cannot undo the new header selection.
        app.update_sender.send(Update::Hierarchy(epoch - 1, Ok(hierarchy.clone()))).unwrap();
        app.receive();
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Managed(app.managed_agents[0].id)));
        let mut terminal = Terminal::new(TestBackend::new(160, 60)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let (x, y) = (0..60u16).find_map(|y| {
            (0..160u16).find(|x| {
                native.name.chars().enumerate().all(|(offset, ch)| {
                    let xx = *x + offset as u16;
                    xx < 160 && buffer[(xx, y)].symbol().chars().next() == Some(ch)
                })
            }).map(|x| (x, y))
        }).expect("native roster row");
        move_mouse(&mut app, x, y);
        assert!(requests.try_recv().is_err());
        click(&mut app, x, y);
        let later = expect_pick(&native);
        assert!(later > epoch);
        click(&mut app, x, y);
        assert!(expect_pick(&native) > later, "same-row click is explicit");
        hierarchy.focused_agent_id = Some(managed.id.clone());
        app.update_sender.send(Update::AgentFocused(epoch, Ok(hierarchy))).unwrap();
        app.receive();
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Native(native.id)));
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Char('b'));
        expect_pick(&managed);
        assert_eq!(app.tasks, original_tasks);
    }

    #[test]
    fn external_focus_changes_projects_once_and_stale_reads_cannot_reverse_navigation() {
        let (mut app, requests) = completed_owner_followup_app();
        let first = app.projects[0].id;
        let mut other = app.projects[0].clone();
        other.id = uuid::Uuid::from_u128(98);
        other.workspace_binding.workspace_id = Some("workspace-b".into());
        other.workspace_binding.durable_id = Some(uuid::Uuid::from_u128(980));
        let second = other.id;
        app.projects.push(other);
        app.roster.open();
        let mut hierarchy = app.hierarchy.clone();
        let mut workspace = hierarchy.workspaces[0].clone();
        workspace.id = "workspace-b".into();
        hierarchy.workspaces.push(workspace);
        let mut live = hierarchy.agents[0].clone();
        live.id = "pane-b".into();
        live.pane_id = live.id.clone();
        live.managed_agent_id = None;
        live.tab_id = "tab-b".into();
        live.workspace_id = "workspace-b".into();
        hierarchy.focused_agent_id = Some(live.id.clone());
        hierarchy.agents.push(live);
        let old = app.focus_sync.epoch;
        app.update_sender.send(Update::Hierarchy(old, Ok(hierarchy.clone()))).unwrap();
        app.receive();
        assert_eq!(app.project_id, Some(second));
        assert!(app.roster.active);
        let navigation: Vec<_> = requests.try_iter().filter_map(|work| match work {
            Work::SelectProject(id) => Some(id),
            Work::NativeAgent(..) => panic!("incoming focus must not issue a focus write"),
            _ => None,
        }).collect();
        assert_eq!(navigation, [second]);
        app.update_sender.send(Update::ProjectRead(second, app.project_request, Box::new(Update::Snapshot(
            Ok(TaskList { tasks: vec![], managed_agents: vec![], default_model: None, ordering_version: 0, afk_deletions: vec![] }),
            Ok(QueueState::default()),
        )))).unwrap();
        app.receive();
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Native("pane-b".into())));
        let previous_epoch = app.focus_sync.epoch;
        app.select_project(0);
        for epoch in [previous_epoch, app.focus_sync.epoch] {
            app.update_sender.send(Update::Hierarchy(epoch, Ok(hierarchy.clone()))).unwrap();
        }
        app.receive();
        assert_eq!(app.project_id, Some(first));
        hierarchy.focused_agent_id = None;
        app.update_sender.send(Update::Hierarchy(app.focus_sync.epoch, Ok(hierarchy.clone()))).unwrap();
        app.receive();
        assert_eq!(app.project_id, Some(first), "no navigation to a shell or dashboard");
        hierarchy.focused_agent_id = Some("pane-b".into());
        hierarchy.workspaces[1].server_incarnation = "different server".into();
        app.update_sender.send(Update::Hierarchy(app.focus_sync.epoch, Ok(hierarchy))).unwrap();
        app.receive();
        assert_eq!(app.project_id, Some(first), "no navigation using a recycled workspace ID");
    }

    #[test]
    fn completed_managed_owner_keeps_native_prompts_and_steering_in_one_read_only_lane() {
        let (mut app, requests) = completed_owner_followup_app();
        let mut steering = app.tasks[1].clone();
        steering.id = uuid::Uuid::from_u128(3);
        steering.native_source.as_mut().unwrap().steering = true;
        app.tasks.push(steering);
        assert_eq!(app.task_numbers(), &[1, 2, 3]);
        let before = app.tasks.clone();
        let owner = app.managed_agents[0].clone();
        for followup in &app.tasks[1..] {
            let display = app.task_display_agent(followup).unwrap();
            assert_eq!(
                (display.id, display.name.as_str(), display.color.as_str()),
                (owner.id, "Trackr Dev Orchestrator", "#a6e3a1")
            );
        }
        let choices = view::kanban_agent_choices(&app);
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.agent.clone())
                .collect::<Vec<_>>(),
            vec![Some(KanbanAgent::Managed(owner.id))]
        );
        app.set_kanban_agent(Some(KanbanAgent::Managed(owner.id)));
        assert!(app.tasks.iter().all(|task| app.kanban_matches(task)));
        app.kanban_agent = None;
        app.sync_task_owner(app.tasks[2].id);
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Managed(owner.id)));
        assert_eq!(
            app.tasks, before,
            "display association never assigns or adopts native observations"
        );
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn native_display_owner_rejects_identity_conflicts_and_history_without_live_evidence() {
        for boundary in [0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 11] {
            let (mut app, _) = completed_owner_followup_app();
            match boundary {
                0 => app.tasks[1].native_source.as_mut().unwrap().endpoint = "http://other".into(),
                1 => {
                    app.tasks[1]
                        .native_source
                        .as_mut()
                        .unwrap()
                        .workspace_durable_id = uuid::Uuid::from_u128(999)
                }
                2 => app.tasks[1].native_source.as_mut().unwrap().agent_id = "other-pane".into(),
                3 => app.tasks[1].native_source.as_mut().unwrap().tab_id = "other-tab".into(),
                5 => {
                    app.projects[0].workspace_binding.server_incarnation =
                        Some("old-incarnation".into())
                }
                6 => app.hierarchy.agents[0].workspace_id = "other-workspace".into(),
                7 => app.hierarchy.agents.clear(),
                8 => app.hierarchy.agents[0].managed_agent_id = None,
                9 => app.managed_agents[0].project_id = uuid::Uuid::from_u128(999),
                10 => app.hierarchy.agents[0].managed_agent_id = Some(uuid::Uuid::from_u128(999)),
                11 => app.hierarchy.agents[0].pane_id = "other-pane".into(),
                _ => unreachable!(),
            }
            assert!(
                app.task_display_agent(&app.tasks[1]).is_none(),
                "identity boundary {boundary}"
            );
        }
        // Explicit current mapping wins over an older completed task's owner.
        let (mut app, _) = completed_owner_followup_app();
        let other = assigned_task(4, 42).assigned_agent.unwrap();
        app.hierarchy.agents[0].managed_agent_id = Some(other.id);
        app.managed_agents.push(other.clone());
        assert_eq!(app.task_display_agent(&app.tasks[1]).unwrap().id, other.id);
    }

    #[test]
    fn retired_managed_owner_cannot_claim_a_reused_native_pane() {
        let (mut app, requests) = completed_owner_followup_app();
        let retired = app.managed_agents[0].id;
        let task = app.tasks[0].id;
        app.select_task_in_view(task, DashboardView::Kanban);
        app.hierarchy.agents[0].managed_agent_id = None; // independent replacement
        app.update_sender.send(Update::Snapshot(Ok(TaskList {
            managed_agents: vec![], tasks: app.tasks.clone(), ordering_version: 1,
            default_model: None, afk_deletions: vec![],
        }), Ok(QueueState::default()))).unwrap();
        app.receive();
        let live = KanbanAgent::Native(app.hierarchy.agents[0].id.clone());
        let owners = view::kanban_agent_choices(&app);
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].agent.as_ref(), Some(&live));
        assert_eq!(app.kanban_agent, None);
        assert_eq!(app.selected_task().unwrap().id, task);
        assert_eq!(app.tasks[0].agent_id, Some(retired));
        app.set_kanban_agent(Some(live));
        assert!(!app.kanban_matches(&app.tasks[0]));
        assert!(app.kanban_matches(&app.tasks[1]));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn agent_choices_distinguish_idle_roster_native_and_missing_identities_without_writes() {
        let (mut app, requests) = app(false);
        app.form = None;
        let managed = assigned_task(1, 41);
        let idle = assigned_task(2, 42).assigned_agent.unwrap();
        app.managed_agents = vec![managed.assigned_agent.clone().unwrap(), idle.clone()];
        let mut native = observed_task(3);
        native.native_source.as_mut().unwrap().agent_name = "Same name".into();
        native.agent_binding = Some(herdr_trackr::types::TaskAgentBinding {
            agent_id: "not-the-native-source".into(),
            tab_id: "tab".into(),
            name: "Same name".into(),
            model: "provider/model".into(),
        });
        app.tasks = vec![managed.clone(), native, task(4)];
        let choices = view::kanban_agent_choices(&app);
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.agent.clone())
                .collect::<Vec<_>>(),
            vec![
                Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41))),
                Some(KanbanAgent::Managed(idle.id)),
            ]
        );
        key(&mut app, KeyCode::Char('b'));
        assert_eq!(app.selected_task().unwrap().id, managed.id);
        key(&mut app, KeyCode::Char('b'));
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Managed(idle.id)));
        assert!(app.selected_task().is_none());
        key(&mut app, KeyCode::Char('B'));
        assert_eq!(app.selected_task().unwrap().id, managed.id);
        app.key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::SHIFT));
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Managed(idle.id)));
        assert!(app.selected_task().is_none());
        key(&mut app, KeyCode::Delete);
        key(&mut app, KeyCode::Char('d'));
        key(&mut app, KeyCode::Char('e'));
        assert!(app.form.is_none());
        app.managed_agents.retain(|agent| agent.id != idle.id);
        let choices = view::kanban_agent_choices(&app);
        assert!(
            !choices
                .iter()
                .any(|choice| choice.agent == app.kanban_agent)
        );
        app.reconcile_kanban_agent();
        assert_eq!(
            app.kanban_agent,
            Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41)))
        );
        render(&mut app, 32, 20);
        assert!(app.selected_task().is_none());
        let button = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::KanbanAgent))
            .unwrap()
            .rect;
        click(&mut app, button.x, button.y);
        assert_eq!(
            app.kanban_agent,
            Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41)))
        );
        let history = app.tasks.clone();
        app.kanban_agent = Some(KanbanAgent::Native("observed-agent".into()));
        app.reconcile_kanban_agent();
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Managed(managed.agent_id.unwrap())));
        app.select_task_in_view(history[1].id, DashboardView::Kanban);
        assert_eq!(app.kanban_agent, None);
        assert_eq!(app.selected_task().unwrap().id, history[1].id);
        assert_eq!(app.tasks, history);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn owner_adjustment_requires_real_selector_focus_and_plain_arrows_only_navigate() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks = vec![assigned_task(1, 41), assigned_task(2, 42)];
        app.managed_agents = app
            .tasks
            .iter()
            .filter_map(|task| task.assigned_agent.clone())
            .collect();
        app.set_kanban_agent(Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41))));
        let first = app.kanban_agent.clone();
        key(&mut app, KeyCode::Right);
        assert_eq!(
            app.kanban_agent, first,
            "board navigation is not owner adjustment"
        );
        render(&mut app, 140, 40);
        let hit = app.geometry.hits.iter().find(|h| matches!(h.target, Target::KanbanAgentFocus)).unwrap().rect;
        click(&mut app, hit.x, hit.y);
        assert_eq!(app.dashboard_stops().filter(|(_, s)| matches!(s, DashboardStop::Toolbar(ToolbarHover::Owner(_)))).count(), 1);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.kanban_agent, first, "the center does not click an arrow");
        app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Managed(uuid::Uuid::from_u128(42))));
        key(&mut app, KeyCode::Char('<'));
        assert_eq!(app.kanban_agent, first);
        render(&mut app, 140, 40);
        key(&mut app, KeyCode::Down);
        assert!(!matches!(app.toolbar_selected, Some(ToolbarHover::Owner(_))));
        key(&mut app, KeyCode::Char('>'));
        assert_eq!(app.kanban_agent, first);
        assert!(requests.try_recv().is_err(), "owner selection never writes");
    }

    #[test]
    fn snapshots_follow_selected_identity_and_owner_without_borrowing_deleted_or_idle_work() {
        for view in [DashboardView::Kanban, DashboardView::Dag] {
            let (mut app, requests) = app(false);
            app.form = None;
            app.dashboard_view = view;
            app.tasks.clear();
            let snapshot = |app: &mut App, tasks: Vec<Task>, version| {
                app.update_sender
                    .send(Update::Snapshot(
                        Ok(TaskList {
                            managed_agents: tasks
                                .iter()
                                .filter_map(|task| task.assigned_agent.clone())
                                .collect(),
                            tasks,
                            ordering_version: version,
                            default_model: None,
                            afk_deletions: Vec::new(),
                        }),
                        Ok(QueueState::default()),
                    ))
                    .unwrap();
                app.receive();
            };
            snapshot(
                &mut app,
                vec![
                    assigned_task(1, 41),
                    assigned_task(2, 42),
                    assigned_task(3, 42),
                ],
                7,
            );
            assert_eq!(app.selected_task().unwrap().id, task(1).id);
            assert_eq!(
                app.kanban_agent,
                Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41)))
            );
            app.select_task_in_view(task(3).id, view);
            let mut moved = assigned_task(3, 42);
            moved.status = Status::Done;
            snapshot(
                &mut app,
                vec![moved, assigned_task(2, 42), assigned_task(1, 41)],
                8,
            );
            assert_eq!(app.selected_task().unwrap().id, task(3).id);
            assert_eq!(app.selected_task().unwrap().status, Status::Done);
            snapshot(
                &mut app,
                vec![
                    assigned_task(3, 41),
                    assigned_task(2, 42),
                    assigned_task(1, 41),
                ],
                9,
            );
            assert_eq!(app.selected_task().unwrap().id, task(3).id);
            assert_eq!(
                app.kanban_agent,
                Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41)))
            );
            snapshot(&mut app, vec![assigned_task(2, 42)], 10);
            assert!(
                app.selected_task().is_none(),
                "a vanished selection cannot silently target a different task"
            );
            assert_eq!(
                app.kanban_agent,
                Some(KanbanAgent::Managed(uuid::Uuid::from_u128(42)))
            );
            snapshot(&mut app, vec![assigned_task(2, 42)], 11);
            assert!(
                app.selected_task().is_none(),
                "polling preserves intentionally empty owner selection"
            );
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn header_delete_never_retargets_a_replacement_or_a_task() {
        let (mut app, requests, project, _) = project_tabs_app();
        let first = roster_agent(project, 41);
        let mut second = roster_agent(project, 42);
        second.name.clone_from(&first.name);
        app.dashboard_view = DashboardView::Dag;
        app.project_loading = false;
        app.managed_agents = vec![first.clone(), second.clone()];
        let rect = ratatui::layout::Rect::new(5, 9, 18, 2);
        let hit = |app: &mut App, owner| {
            app.geometry.dag_headings = vec![(rect, owner)];
            click(app, rect.x + 1, rect.y);
        };
        hit(&mut app, KanbanAgent::Managed(first.id));
        assert!(app.selected_task().is_none());
        app.managed_agents.remove(0);
        key(&mut app, KeyCode::Delete);
        assert!(requests.try_recv().is_err());
        hit(&mut app, KanbanAgent::Unassigned);
        key(&mut app, KeyCode::Delete);
        assert!(requests.try_recv().is_err());
        hit(&mut app, KanbanAgent::Managed(second.id));
        key(&mut app, KeyCode::Delete);
        assert!(matches!(requests.try_recv(), Ok(Work::ManagedAgent(roster::Request::Delete(id))) if id == second.id));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn selected_owner_survives_project_and_graph_navigation() {
        let (mut app, requests, first, second) = project_tabs_app();
        let project_task = |id, owner| {
            let mut task = assigned_task(id, owner);
            task.project_id = first;
            task.assigned_agent.as_mut().unwrap().project_id = first;
            task
        };
        app.tasks = vec![project_task(1, 41), project_task(2, 42)];
        let first_roster: Vec<_> = [41, 42].map(|id| roster_agent(first, id)).into();
        app.managed_agents = first_roster.clone();
        app.set_kanban_agent(Some(KanbanAgent::Managed(uuid::Uuid::from_u128(42))));
        key(&mut app, KeyCode::Char('v'));
        app.select_task_in_view(task(1).id, DashboardView::Dag);
        assert_eq!(
            app.kanban_agent,
            Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41)))
        );
        assert_eq!(app.selected_task().unwrap().id, task(1).id);
        app.cycle_agent(false);
        assert_eq!(app.selected_task().unwrap().id, task(2).id);
        key(&mut app, KeyCode::Char('v'));
        assert_eq!(app.selected_task().unwrap().id, task(2).id);
        assert!(requests.try_recv().is_err());
        app.select_project(1);
        assert_eq!(app.project_id, Some(second));
        assert_eq!(app.kanban_agent, None);
        app.managed_agents = vec![roster_agent(second, 43)];
        app.set_kanban_agent(Some(KanbanAgent::Managed(uuid::Uuid::from_u128(43))));
        app.select_project(0);
        assert_eq!(app.project_id, Some(first));
        assert_eq!(
            app.kanban_agent,
            Some(KanbanAgent::Managed(uuid::Uuid::from_u128(42)))
        );
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    tasks: vec![project_task(2, 42), project_task(1, 41)],
                    managed_agents: first_roster,
                    ordering_version: 0,
                    default_model: None,
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        assert_eq!(app.selected_task().unwrap().id, task(2).id);
        app.select_project(1);
        assert_eq!(
            app.kanban_agent,
            Some(KanbanAgent::Managed(uuid::Uuid::from_u128(43)))
        );
    }

    #[test]
    fn saved_and_duplicated_tasks_select_their_owner_without_reassignment() {
        for duplicate in [false, true] {
            let (mut app, _requests) = app(false);
            app.form = None;
            app.tasks = vec![assigned_task(1, 41)];
            app.managed_agents = [41, 42].map(|id| roster_agent(app.project_id.unwrap(), id)).into();
            app.set_kanban_agent(Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41))));
            let result = assigned_task(2, 42);
            if duplicate {
                app.update_sender
                    .send(Update::Duplicated(Ok(result.clone())))
                    .unwrap();
                app.receive();
                app.update_sender
                    .send(Update::Snapshot(
                        Ok(TaskList {
                            tasks: vec![assigned_task(1, 41), result.clone()],
                            managed_agents: app.managed_agents.clone(),
                            ordering_version: 1,
                            default_model: None,
                            afk_deletions: Vec::new(),
                        }),
                        Ok(QueueState::default()),
                    ))
                    .unwrap();
            } else {
                app.open(false);
                let form = app.form.take().unwrap();
                app.update_sender
                    .send(Update::Saved(Box::new(form), Ok(result.clone())))
                    .unwrap();
            }
            app.receive();
            assert_eq!(
                app.kanban_agent,
                Some(KanbanAgent::Managed(uuid::Uuid::from_u128(42)))
            );
            assert_eq!(app.selected_task(), Some(&result));
            assert_eq!(app.tasks[0].agent_id, Some(uuid::Uuid::from_u128(41)));
        }
    }

    #[test]
    fn connections_follow_exact_cross_owner_endpoint_without_writes() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks = vec![
            assigned_task(1, 41),
            assigned_task(2, 42),
            assigned_task(3, 41),
        ];
        app.managed_agents = [41, 42].map(|id| roster_agent(app.project_id.unwrap(), id)).into();
        app.connections.connections = vec![serde_json::json!({
            "id":"cross-agent", "configuration":{"kind":"llm_judge", "model":"provider/model",
                "source":connection::task_ref(task(1).id),
                "options":[{"id":"next","label":"Next","condition":"The output contains APPROVED.",
                    "target":connection::task_ref(task(2).id)}]}})];
        app.set_kanban_agent(Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41))));
        app.inspector.tab = inspector::Tab::Connections;
        render(&mut app, 140, 40);
        assert!(
            !app.geometry
                .routing
                .anchors
                .iter()
                .any(|anchor| anchor.reference == connection::task_ref(task(2).id))
        );
        let overflow = app
            .geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::Dock(inspector::Action::Overflow(_, _))))
            .unwrap()
            .rect;
        click(&mut app, overflow.x, overflow.y);
        key(&mut app, KeyCode::Enter);
        let mut terminal = Terminal::new(TestBackend::new(140, 60)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let inspected: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(inspected.contains("The output contains APPROVED."));
        assert!(inspected.contains(&task(2).id.to_string()));
        assert_eq!(
            app.kanban_agent,
            Some(KanbanAgent::Managed(uuid::Uuid::from_u128(41)))
        );
        assert!(!app.connections.modal());
        assert!(requests.try_recv().is_err());
        key(&mut app, KeyCode::Esc);
        render(&mut app, 140, 40);
        assert_eq!(app.selected_task().unwrap().id, task(1).id);
        let link = app.geometry.hits.iter().find(|hit| {
            matches!(hit.target, Target::Dock(inspector::Action::Link(id)) if id == task(2).id)
        }).unwrap().rect;
        click(&mut app, link.x, link.y);
        assert_eq!(
            app.kanban_agent,
            Some(KanbanAgent::Managed(uuid::Uuid::from_u128(42)))
        );
        assert_eq!(app.selected_task().unwrap().id, task(2).id);
        assert_eq!(app.tasks[1].agent_id, Some(uuid::Uuid::from_u128(42)));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn renamed_and_deleted_roster_owners_preserve_drafts_without_implicit_reassignment() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks = vec![assigned_task(1, 41)];
        let mut owner = app.tasks[0].assigned_agent.clone().unwrap();
        let other = assigned_task(2, 42).assigned_agent.unwrap();
        app.managed_agents = vec![owner.clone(), other.clone()];
        app.set_kanban_agent(Some(KanbanAgent::Managed(owner.id)));
        app.open(false);
        app.form.as_mut().unwrap().title.text = "Keep this draft".into();
        assert_eq!(app.form.as_ref().unwrap().assignment(), Some(owner.id));
        owner.name = "Renamed owner".into();
        owner.color = "#a6e3a1".into();
        app.update_sender
            .send(Update::ManagedAgent(Ok(roster::Change::Saved(owner.clone()))))
            .unwrap();
        app.receive();
        assert_eq!(app.tasks[0].assigned_agent.as_ref(), Some(&owner));
        assert_eq!(app.form.as_ref().unwrap().assignment(), Some(owner.id));
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Managed(owner.id)));
        app.project_loading = true;
        app.save();
        assert!(
            !requests
                .try_iter()
                .any(|work| matches!(work, Work::Save(_)))
        );
        assert_eq!(app.form.as_ref().unwrap().title.text, "Keep this draft");
        app.update_sender
            .send(Update::Snapshot(
                Ok(TaskList {
                    tasks: Vec::new(),
                    managed_agents: vec![other.clone()],
                    ordering_version: 1,
                    default_model: None,
                    afk_deletions: Vec::new(),
                }),
                Ok(QueueState::default()),
            ))
            .unwrap();
        app.receive();
        assert_eq!(app.kanban_agent, Some(KanbanAgent::Managed(other.id)));
        let form = app.form.as_ref().unwrap();
        assert_eq!(form.title.text, "Keep this draft");
        assert_eq!(form.assignment(), Some(owner.id));
        assert!(form.validation().is_some());
        app.save();
        assert!(
            !requests
                .try_iter()
                .any(|work| matches!(work, Work::Save(_)))
        );
        assert_eq!(app.form.as_ref().unwrap().title.text, "Keep this draft");
        app.form
            .as_mut()
            .unwrap()
            .change(Field::ManagedAgent, true, &app.models);
        app.save();
        assert!(requests.try_iter().any(|work| matches!(work,
            Work::Save(form) if form.assignment() == Some(other.id) && form.title.text == "Keep this draft"
        )));
    }

    #[test]
    fn native_owner_new_task_requires_explicit_assignable_owner_even_after_refresh() {
        let (mut app, requests) = app(false);
        app.form = None;
        app.tasks = vec![observed_task(1)];
        app.managed_agents = vec![assigned_task(2, 42).assigned_agent.unwrap()];
        app.select_task_in_view(app.tasks[0].id, DashboardView::Kanban);
        app.open(false);
        let form = app.form.as_mut().unwrap();
        form.title.text = "Native owner draft".into();
        form.merge_managed_agents(&app.managed_agents);
        assert_eq!(form.assignment(), None);
        assert_eq!(
            form.selector(Field::ManagedAgent, &app.models, false).0,
            "Select agent"
        );
        app.save();
        assert!(
            !requests
                .try_iter()
                .any(|work| matches!(work, Work::Save(_)))
        );
        assert_eq!(app.form.as_ref().unwrap().title.text, "Native owner draft");
        app.form
            .as_mut()
            .unwrap()
            .change(Field::ManagedAgent, true, &app.models);
        app.save();
        assert!(requests.try_iter().any(|work| matches!(work,
            Work::Save(form) if form.assignment() == Some(uuid::Uuid::from_u128(42))
        )));
    }

    #[test]
    fn filtered_kanban_connection_picker_cycles_owners_without_losing_source() {
        for pointer in [false, true] {
            let (mut app, requests) = app(false);
            app.form = None;
            app.tasks = vec![assigned_task(1, 41), assigned_task(2, 42)];
            app.managed_agents = [41, 42].map(|id| roster_agent(app.project_id.unwrap(), id)).into();
            app.select_task_in_view(task(1).id, DashboardView::Kanban);
            key(&mut app, KeyCode::Char('c'));
            key(&mut app, KeyCode::Enter);
            let source = connection::task_ref(task(1).id);
            assert_eq!(app.connections.source, Some(source.clone()));
            if pointer {
                render(&mut app, 140, 40);
                let arrow = app
                    .geometry
                    .hits
                    .iter()
                    .find(|hit| matches!(hit.target, Target::KanbanAgent))
                    .unwrap()
                    .rect;
                click(&mut app, arrow.x + 1, arrow.y);
            } else {
                key(&mut app, KeyCode::Char('b'));
            }
            assert_eq!(app.connections.source, Some(source.clone()));
            assert_eq!(app.selected_task().unwrap().id, task(2).id);
            assert!(app.connections.picking);
            render(&mut app, 140, 40);
            assert!(
                !app.geometry
                    .hits
                    .iter()
                    .any(|hit| app.task_id_for_target(&hit.target) == Some(task(1).id))
            );
            key(&mut app, KeyCode::Enter);
            assert!(app.connections.modal());
            app.paste("Choose a destination.");
            app.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
            let Work::Connection(request) = requests.try_recv().unwrap() else {
                panic!("connection save");
            };
            let body = request.body.unwrap();
            assert_eq!(body["configuration"]["source"], source);
            assert_eq!(
                body["configuration"]["options"][0]["target"],
                connection::task_ref(task(2).id)
            );
        }
    }
}
