use super::{App, DashboardView, Target, ToolbarHover, connection, resize, view};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use herdr_trackr::types::{Status, Task};
use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap},
};
use serde_json::Value;
use std::borrow::Cow;
use unicode_width::UnicodeWidthStr;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum Tab {
    #[default]
    Details,
    Connections,
    Context,
    Activity,
}
impl Tab {
    const ALL: [Self; 4] = [
        Self::Details,
        Self::Connections,
        Self::Context,
        Self::Activity,
    ];
    fn label(self) -> &'static str {
        match self {
            Self::Details => "≡ Details",
            Self::Connections => "↔ Connections",
            Self::Context => "▤ Context",
            Self::Activity => "◷ Activity",
        }
    }
    fn next(self, forward: bool) -> Self {
        match (self, forward) {
            (Self::Details, true) | (Self::Activity, false) => Self::Connections,
            (Self::Connections, true) | (Self::Details, false) => Self::Activity,
            _ => Self::Details,
        }
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Action {
    Tab(Tab),
    Resize,
    Title,
    Edit,
    Link(Uuid),
    RepeatedLink(Uuid, usize),
    Help,
    Todos,
    Screenshot(u8),
    Status,
    CopyId,
    Details,
    Execution,
    ExecutionSummary,
    Routing(connection::Action),
    CloseOverlay,
    OverlayContext,
    ToggleDirection(bool),
    Overflow(String, Option<Uuid>),
    InspectConnection(String),
    EditConnection(String),
    Filter,
    SetFilter(EventFilter),
    Event(usize),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum EventFilter {
    #[default]
    All,
    Errors,
    Output,
    Subtasks,
    Routing,
}
impl EventFilter {
    const ALL: [Self; 5] = [
        Self::All,
        Self::Errors,
        Self::Output,
        Self::Subtasks,
        Self::Routing,
    ];
    fn label(self) -> &'static str {
        match self {
            Self::All => "All Events",
            Self::Errors => "Errors",
            Self::Output => "Output",
            Self::Subtasks => "Subtasks",
            Self::Routing => "Routing",
        }
    }
}
struct Event<'a> {
    kind: EventFilter,
    title: String,
    text: Cow<'a, str>,
}
struct ConnectionRow {
    outgoing: bool,
    kind: String,
    label: String,
    connection: String,
    task: Option<Uuid>,
}
struct Menu {
    viewport: Rect,
    anchor: Action,
    options: Vec<(String, Action)>,
    selected: usize,
}

fn menu_row(viewport: Rect, offset: usize) -> Rect {
    Rect::new(viewport.x, viewport.y.saturating_add(offset as u16), viewport.width, 1.min(viewport.height))
}

struct Overlay {
    context_task: Option<uuid::Uuid>,
    goal_request: Option<(Uuid, usize)>,
    context_focused: bool,
    title: &'static str,
    icon: Option<super::graphics::IconKind>,
    text: String,
    scroll: u16,
    rows_above_center: u16,
}
pub(super) struct State {
    pub tab: Tab,
    pub focused: bool,
    pub scene: super::graphics::Scene,
    preferred_height: u16,
    user_height: bool,
    task: Option<Uuid>,
    project: Option<Uuid>,
    drag: resize::Drag,
    pub area: Rect,
    pub body: Rect,
    pub max_height: u16,
    pub max_scroll: u16,
    overlay: Option<Overlay>,
    pub hovered_tab: Option<Tab>,
    tab_areas: Vec<(Rect, Tab)>,
    pub hovered_control: Option<Action>,
    pub(super) pressed_control: Option<Action>,
    incoming_collapsed: bool,
    outgoing_collapsed: bool,
    filter: EventFilter,
    menu: Option<Menu>,
    focused_control: Option<Action>,
    controls: Vec<(Rect, Action)>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            tab: Tab::Details,
            focused: false,
            preferred_height: 10,
            scene: super::graphics::Scene::default(),
            user_height: false,
            task: None,
            project: None,
            drag: resize::Drag::default(),
            area: Rect::default(),
            body: Rect::default(),
            max_height: 14,
            max_scroll: 0,
            overlay: None,
            hovered_tab: None,
            tab_areas: Vec::with_capacity(4),
            hovered_control: None,
            pressed_control: None,
            incoming_collapsed: false,
            outgoing_collapsed: false,
            filter: EventFilter::All,
            menu: None,
            focused_control: None,
            controls: Vec::new(),
        }
    }
}

impl State {
    pub(super) fn focus_control(&mut self, action: Action) {
        self.focused = true;
        self.focused_control = Some(action);
    }

    pub(super) fn focused_control(&self) -> Option<&Action> {
        self.focused_control.as_ref().filter(|_| self.focused)
    }

    fn record_controls(&mut self, frame: &mut Frame, hits: &[view::Hit], edit_enabled: bool) {
        for hit in hits {
            let Target::Dock(action) = &hit.target else { continue };
            if hit.rect.is_empty() || matches!(action, Action::Resize)
                || (*action == Action::Edit && !edit_enabled) { continue; }
            if self.focused_control() == Some(action) && !matches!(action, Action::Tab(_) | Action::Edit) {
                frame.buffer_mut().set_style(hit.rect, Style::default().bg(super::menu::FOCUSED_FILL));
            }
            self.controls.push((hit.rect, action.clone()));
        }
    }
}
impl State {
    pub fn show_details(&mut self) {
        self.tab = Tab::Details;
    }

    pub fn height(&mut self, total: u16, header: u16) -> u16 {
        self.max_height = total.saturating_sub(header.saturating_add(6));
        if !self.user_height {
            let preferred = if self.tab == Tab::Details { 10 } else { 9 };
            self.preferred_height = preferred.min(total / 3);
        }
        self.preferred_height.min(self.max_height)
    }
    pub fn reset_content(&mut self) {
        self.task = None;
        self.project = None;
        self.focused = false;
        self.drag.cancel();
        self.overlay = None;
        self.hovered_tab = None;
        self.tab_areas.clear();
        self.hovered_control = None;
        self.menu = None;
        self.focused_control = None;
        self.controls.clear();
    }
    fn bind(&mut self, project: Option<Uuid>, task: Option<Uuid>) -> bool {
        if self.task == task && self.project == project {
            return false;
        }
        self.task = task;
        self.project = project;
        self.overlay = None;
        self.menu = None;
        self.focused_control = None;
        self.controls.clear();
        self.filter = EventFilter::All;
        self.incoming_collapsed = false;
        self.outgoing_collapsed = false;
        true
    }
    fn resize(&mut self, height: u16) {
        self.preferred_height = resize::clamp_height(height, 5, self.max_height);
        self.user_height = true;
    }
    pub fn resizing(&self) -> bool {
        self.drag.active()
    }
    pub fn cancel_resize(&mut self) -> bool {
        self.drag.cancel()
    }
    pub(super) fn open(
        &mut self,
        title: &'static str,
        icon: Option<super::graphics::IconKind>,
        text: String,
    ) {
        self.overlay = Some(Overlay {
            context_task: None,
            goal_request: None,
            context_focused: false,
            title,
            icon,
            text,
            scroll: 0,
            rows_above_center: 0,
        });
    }
    pub(super) fn open_raised(
        &mut self,
        title: &'static str,
        icon: Option<super::graphics::IconKind>,
        text: String,
    ) {
        self.overlay = Some(Overlay {
            context_task: None,
            goal_request: None,
            context_focused: false,
            title,
            icon,
            text,
            scroll: 0,
            rows_above_center: 1,
        });
    }
    pub(super) fn receive_goal_attempts(
        &mut self,
        request: Uuid,
        result: Result<herdr_trackr::api::GoalAttemptList, String>,
    ) -> bool {
        use std::fmt::Write;

        let Some(overlay) = self.overlay.as_mut() else { return false };
        let Some((expected, offset)) = overlay.goal_request else { return false };
        if expected != request { return false; }
        overlay.goal_request = None;
        overlay.text.truncate(offset);
        match result {
            Err(error) => { let _ = write!(overlay.text, "History unavailable: {error}"); }
            Ok(list) if list.attempts.is_empty() && list.recoveries.is_empty() =>
                overlay.text.push_str("No recorded goal attempts or worker recovery incidents."),
            Ok(list) => {
                for attempt in list.attempts {
                    use herdr_trackr::types::GoalOutcome::*;
                    let disposition = &attempt.disposition;
                    let execution = if attempt.execution_succeeded { "succeeded" } else { "failed" };
                    let _ = writeln!(overlay.text, "{}\nExecution: {execution}", attempt.attempt_id);
                    if let Some(error) = attempt.execution_error {
                        let _ = writeln!(overlay.text, "Execution error: {error}");
                    }
                    if let Some(parent) = attempt.parent_attempt_id {
                        let _ = writeln!(overlay.text, "Continues attempt: {parent}");
                    }
                    if let Some(checkpoint) = attempt.checkpoint {
                        let _ = writeln!(overlay.text, "Effect checkpoint: {}", checkpoint.as_str());
                    }
                    if let Some(observed) = attempt.diagnostic_readback {
                        let _ = writeln!(overlay.text, "Diagnostic readback: {observed}");
                    }
                    match attempt.report {
                        Some(report) => {
                            let outcome = match report.outcome {
                                Succeeded => "succeeded", Partial => "partial", Failed => "failed", NeedsInput => "needs_input",
                            };
                            let _ = writeln!(overlay.text, "Goal: {outcome} · {disposition}\nReason: {}\nEvidence: {}\nReplay safe: {}",
                                report.reason, report.evidence, report.replay_safe);
                        }
                        None => { let _ = writeln!(overlay.text, "Goal: no structured report · {disposition}\nNo replay permission."); }
                    }
                    match attempt.disposition.as_str() {
                        "retry_scheduled" => overlay.text.push_str("Queue decision: one retry scheduled. This is not proof of dispatch. Reopen Task Details to see the next attempt ID and report.\n"),
                        "repair_scheduled" => overlay.text.push_str("Queue decision: changed-approach repair scheduled for the same owner. It may not have started yet. Compare the linked evidence, then reopen Task Details for the repair attempt ID and result.\n"),
                        "diagnostic_scheduled" => overlay.text.push_str("Queue decision: read-only reconciliation scheduled. Check the linked attempt for the latest result. Do not repeat the original action.\n"),
                        "prerequisite_wait" => {
                            overlay.text.push_str("Queue decision: waiting for prerequisite success. This task can't start and needs no decision yet. Check these tasks in this project:\n");
                            for id in &attempt.wait_prerequisite_ids {
                                let _ = writeln!(overlay.text, "  {id}");
                            }
                            overlay.text.push_str("Neither Play nor waiting longer can bypass these prerequisites. Once they succeed, the original start conditions still apply. Reopen this task's history to see the next attempt and result.\n");
                        }
                        "waiting" | "escalated" => overlay.text.push_str("Queue decision: attempt on hold. Review the recovery details and any decision for this attempt before acting. Play does not release the hold.\n"),
                        _ => {}
                    }
                    overlay.text.push('\n');
                }
                for recovery in list.recoveries {
                    let open = recovery.resolved_ms.is_none();
                    let state = recovery.disposition.as_deref().unwrap_or(if !open {
                        "resolved"
                    } else if recovery.escalated_ms.is_some() { "needs attention" } else { "recovering" });
                    if open {
                        let _ = writeln!(overlay.text, "Recovery-owner handoff: {state} (not a user question)");
                    } else {
                        let _ = writeln!(overlay.text, "Recovery history: {state}");
                    }
                    let _ = writeln!(overlay.text, "Attempt: {}", recovery.attempt_id);
                    for (label, id) in [("Runtime", recovery.runtime_id), ("Run", recovery.run_id)] {
                        match id {
                            Some(id) => { let _ = writeln!(overlay.text, "{label}: {id}"); }
                            None => { let _ = writeln!(overlay.text, "{label}: unverified"); }
                        }
                    }
                    let latest = if open { "Outstanding uncertainty" } else { "Last observation" };
                    let _ = writeln!(overlay.text, "First observation: {}\n{latest} ({}): {}\nCleanup: {}\nProgress: {}",
                        recovery.first_failure, recovery.observation, recovery.detail,
                        recovery.cleanup_phase.as_deref().unwrap_or("not confirmed"), recovery.progress);
                    for (label, values) in [("Recent actions", recovery.recent_actions), ("Reported capabilities", recovery.capabilities)] {
                        let _ = write!(overlay.text, "{label}: ");
                        if values.is_empty() { overlay.text.push_str("none recorded"); }
                        for (index, value) in values.iter().enumerate() {
                            if index != 0 { overlay.text.push_str(", "); }
                            overlay.text.push_str(value);
                        }
                        overlay.text.push('\n');
                    }
                    let _ = writeln!(overlay.text, "Guarded stop: {}\nRetry used: {} · Play generation: {}\nFirst/last/deadline (Unix ms): {}/{}/{}",
                        recovery.stop_state.as_deref().unwrap_or("none recorded"),
                        recovery.retry_spent, recovery.play_generation, recovery.first_ms, recovery.last_ms, recovery.deadline_ms);
                    if recovery.elapsed_ms != 0 || recovery.run_id.is_some() {
                        let _ = writeln!(overlay.text, "Elapsed (ms): {}", recovery.elapsed_ms);
                    }
                    if let Some(time) = recovery.escalated_ms {
                        let _ = writeln!(overlay.text, "Escalated (Unix ms): {time}");
                    }
                    if let Some(time) = recovery.resolved_ms {
                        let _ = writeln!(overlay.text, "Resolved (Unix ms): {time}\n");
                    } else {
                        let next = if recovery.next_readback.is_empty() { "not recorded" } else { &recovery.next_readback };
                        let _ = writeln!(overlay.text, "Next safe readback: {next}\n");
                    }
                }
            }
        }
        true
    }
    pub fn modal(&self) -> bool {
        self.overlay.is_some() || self.menu.is_some()
    }
}

pub(super) fn status_name(status: Status) -> &'static str {
    match status {
        Status::Todo => "To do",
        Status::Doing => "Doing",
        Status::Done => "Done",
    }
}
fn status_color(status: Status) -> Color {
    match status {
        Status::Todo => view::CYAN,
        Status::Doing => view::YELLOW,
        Status::Done => view::GREEN,
    }
}
pub(super) fn task_label(app: &App, reference: &Value) -> String {
    if let Some(id) = reference["task_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
    {
        if let Some((index, task)) = app.tasks.iter().enumerate().find(|(_, t)| t.id == id) {
            return format!("#{} {}", app.task_number(index), task.title);
        }
        return format!("Task {id} (unavailable)");
    }
    "Unavailable task".into()
}
fn connection_count(app: &App, task: &Task) -> usize {
    let reference = connection::task_ref(task.id);
    app.connections
        .connections
        .iter()
        .map(|record| {
            let config = &record["configuration"];
            config["options"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|option| {
                    usize::from(config["source"] == reference)
                        + usize::from(option["target"] == reference)
                })
                .sum::<usize>()
        })
        .sum()
}
fn connection_rows(app: &App, task: &Task) -> Vec<ConnectionRow> {
    let reference = connection::task_ref(task.id);
    let mut rows = vec![];
    for record in &app.connections.connections {
        let config = &record["configuration"];
        for option in config["options"].as_array().into_iter().flatten() {
            for (matches, outgoing, other) in [
                (config["source"] == reference, true, &option["target"]),
                (option["target"] == reference, false, &config["source"]),
            ] {
                if matches {
                    rows.push(ConnectionRow {
                        outgoing,
                        kind: config["kind"].as_str().unwrap_or("unavailable").into(),
                        label: {
                            let mut label = task_label(app, other);
                            if let Some(option_label) =
                                option["label"].as_str().filter(|label| !label.is_empty())
                            {
                                label.push_str(" · ");
                                label.push_str(option_label);
                            }
                            label
                        },
                        connection: record["id"].as_str().unwrap_or("").into(),
                        task: other["task_id"]
                            .as_str()
                            .and_then(|id| Uuid::parse_str(id).ok())
                            .filter(|id| app.tasks.iter().any(|task| task.id == *id)),
                    });
                }
            }
        }
    }
    rows
}
pub(super) fn native_activity(task: &Task) -> Option<&'static str> {
    use herdr_trackr::types::NativeTaskActivity;
    task.native_source
        .as_ref()
        .map(|source| match source.activity {
            NativeTaskActivity::Working => "working",
            NativeTaskActivity::Blocked => "blocked",
            NativeTaskActivity::Idle => "idle",
            NativeTaskActivity::Offline if super::failed_terminal_task(task) => "offline",
            NativeTaskActivity::Offline => "offline · outcome unknown",
            NativeTaskActivity::Archived => "archived · can't run",
        })
}

fn native_status(task: &Task) -> Option<&'static str> {
    if super::failed_terminal_task(task) {
        Some("Done · Failed")
    } else {
        native_activity(task)
    }
}

pub(super) fn native_details(task: &Task) -> Option<String> {
    let source = task.native_source.as_ref()?;
    let mut text = format!(
        "Input kind: {}\nParent prompt ID: {}\nActivity: {}\nAgent: {} ({})\nTab: {}\nWorkspace identity: {}\nSession: {}\nPrompt: {}\nSession file: {}\nEndpoint: {}",
        if source.steering {
            "Steering"
        } else {
            "Prompt"
        },
        source.parent_prompt_id.as_deref().unwrap_or("None"),
        native_activity(task).unwrap(),
        herdr_trackr::model_catalog::agent_display_label(&source.agent_name, task.model.as_deref().unwrap_or("")),
        source.agent_id,
        source.tab_id,
        source.workspace_durable_id,
        source.session_id,
        source.prompt_id,
        source.session_file,
        source.endpoint,
    );
    if super::failed_terminal_task(task) {
        text.push_str("\nOutcome: Done · Failed");
        if let Some(reason) = &task.execution_error {
            text.push_str("\nError: ");
            text.push_str(reason);
        }
    }
    if let Some(diagnostic) = &source.diagnostic {
        text.push_str("\nDiagnostic: ");
        text.push_str(diagnostic);
    }
    Some(text)
}

fn activity<'a>(app: &App, task: &'a Task) -> Vec<Event<'a>> {
    let mut events = vec![];
    if let Some(diagnostic) = task
        .native_source
        .as_ref()
        .and_then(|source| source.diagnostic.as_deref())
    {
        events.push(Event {
            kind: EventFilter::Output,
            title: "Herdr diagnostics".into(),
            text: Cow::Borrowed(diagnostic),
        });
    }
    if let Some(error) = &task.execution_error {
        events.push(Event {
            kind: EventFilter::Errors,
            title: "Execution error".into(),
            text: Cow::Borrowed(error),
        });
    }
    if let Some(output) = &task.execution_output {
        events.push(Event {
            kind: EventFilter::Output,
            title: if task.native_source.is_some() {
                "Observed Herdr output"
            } else {
                "Saved execution output"
            }
            .into(),
            text: Cow::Borrowed(output),
        });
    }
    for child in &task.subagents {
        events.push(Event {
            kind: EventFilter::Subtasks,
            title: format!("OMP child {} · {} · {}", child.id, child.agent, child.status.as_str()),
            text: Cow::Owned(format!("Assignment: {}\nResult: {}", child.task,
                child.result.as_deref().unwrap_or("No result reported."))),
        });
    }
    for (index, subtask) in task.subtasks.iter().enumerate() {
        events.push(Event {
            kind: EventFilter::Subtasks,
            title: format!("Reported subtask {}", index + 1),
            text: Cow::Borrowed(subtask),
        });
    }
    let reference = connection::task_ref(task.id);
    for record in &app.connections.decisions {
        if record["source"] == reference {
            events.push(Event {
                kind: EventFilter::Routing,
                title: "Saved routing decision".into(),
                text: Cow::Owned(
                    serde_json::to_string_pretty(record).unwrap_or_else(|_| record.to_string()),
                ),
            });
        }
    }
    events
}

const BORDER: Color = Color::Rgb(65, 63, 72);
const SECTION_HEADING: Color = Color::Rgb(166, 145, 184);
const CONTENT_PADDING: u16 = 1;
const CARD_GAP: u16 = 1;

fn control(
    buffer: &mut ratatui::buffer::Buffer,
    hits: &mut Vec<view::Hit>,
    app: &App,
    rect: Rect,
    label: &str,
    action: Action,
) {
    if rect.is_empty() {
        return;
    }
    let label = view::clipped_text(label, rect.width as usize);
    let mut line = if app.inspector.hovered_control.as_ref() == Some(&action) {
        view::standard_hover_line(&label, app.started.elapsed().as_millis())
    } else {
        Line::from(label.as_str())
    };
    let focused = app.inspector.focused && app.inspector.focused_control.as_ref() == Some(&action);
    let mut style = view::normal().fg(if focused { view::MAUVE } else { Color::Gray });
    if matches!(action, Action::CopyId | Action::Filter | Action::ToggleDirection(_) | Action::Overflow(_, _)) {
        let pressed = app.inspector.pressed_control.as_ref() == Some(&action)
            || app.inspector.menu.as_ref().is_some_and(|menu| menu.anchor == action);
        style.bg = super::menu::ButtonState::new(focused, pressed).style(true).bg;
        for span in &mut line.spans { span.style.bg = style.bg; }
    }
    Paragraph::new(line).style(style).render(rect, buffer);
    hits.push(view::Hit::plain(rect, Target::Dock(action)));
}

fn overlay_control(
    buffer: &mut ratatui::buffer::Buffer,
    hits: &mut Vec<view::Hit>,
    app: &App,
    rect: Rect,
    label: &str,
    action: Action,
    selected: bool,
) {
    if rect.is_empty() {
        return;
    }
    let label = view::clipped_text(label, rect.width as usize);
    let line = if app.inspector.hovered_control.as_ref() == Some(&action) {
        view::standard_hover_line(&label, app.started.elapsed().as_millis())
    } else {
        Line::from(label.as_str())
    };
    super::menu::buffer_button(
        buffer,
        line,
        rect,
        super::menu::ButtonState::new(selected, matches!(action, Action::SetFilter(filter) if filter == app.inspector.filter)),
        true,
        true,
        view::normal().fg(view::MENU_BORDER),
    );
    hits.push(view::Hit::plain(rect, Target::Dock(action)));
}

fn panel(buffer: &mut ratatui::buffer::Buffer, rect: Rect, title: &str) -> Rect {
    let block = view::rounded()
        .border_style(view::normal().fg(BORDER))
        .title(Span::styled(title, view::normal().fg(SECTION_HEADING)));
    let inner = block.inner(rect);
    block.render(rect, buffer);
    inner
}

fn content_panel(buffer: &mut ratatui::buffer::Buffer, rect: Rect, title: &str) -> Rect {
    panel(buffer, rect, title).inner(Margin::new(CONTENT_PADDING, 0))
}

fn split_body(width: u16, height: u16, percent: u16) -> (Rect, Rect) {
    let left = width.saturating_sub(3) * percent / 100;
    (
        Rect::new(0, 0, left, height),
        Rect::new(left + 3, 0, width.saturating_sub(left + 3), height),
    )
}

fn divider(body: &mut view::Body, right: Rect) {
    if right.x >= 2 && right.y == 0 {
        Block::default()
            .borders(Borders::LEFT)
            .border_style(view::normal().fg(BORDER))
            .render(Rect::new(right.x - 2, 0, 1, body.height), &mut body.buffer);
    }
}

pub(super) fn prerequisite_details(app: &App, task: &Task) -> String {
    if task.native_source.is_some() {
        return String::new();
    }
    let mut text = if task.blocked_by.is_empty() {
        "PREREQUISITES · None blocking this task\n".to_owned()
    } else {
        format!(
            "BLOCKED · Unmet prerequisites: {}. Waiting isn't a failure.\n",
            task.blocked_by.len()
        )
    };
    text.push_str("Each prerequisite must be Done without a failed run. If it has a goal status, the latest status must be achieved. [] means no explicit prerequisites. Moving this task to Doing can't bypass these checks.\n");
    for id in &task.prerequisite_ids {
        let state = if task.blocked_by.contains(id) {
            "UNRESOLVED"
        } else {
            "Not blocking this task"
        };
        if let Some((index, prerequisite)) = app
            .tasks
            .iter()
            .enumerate()
            .find(|(_, candidate)| candidate.id == *id)
        {
            text.push_str(&format!(
                "Task {} · {} · {} · {} · {} · {}\n",
                app.task_number(index),
                prerequisite.title,
                id,
                status_name(prerequisite.status),
                prerequisite.execution_state.as_str(),
                state
            ));
        } else {
            text.push_str(&format!("{id} · unavailable · {state}\n"));
        }
    }
    text
}

fn timing_rows(task: &Task) -> impl Iterator<Item = (&'static str, Cow<'static, str>)> {
    let rows = if task.native_source.is_some() {
        [Some(("Observed span", task.elapsed_ms)), None]
    } else if task.task_kind == herdr_trackr::types::TaskKind::AgenticLoop {
        [Some(("Loop total", task.loop_progress.map(|p| p.elapsed_ms))),
         Some(("This iteration", task.loop_progress.and_then(|p| p.iteration_elapsed_ms)))]
    } else {
        [Some(("Task elapsed", task.elapsed_ms)), None]
    };
    rows.into_iter().flatten().map(|(label, ms)| {
        (label, ms.map_or(Cow::Borrowed("Not recorded"), |ms| Cow::Owned(view::elapsed_duration(ms))))
    })
}

fn details_body(app: &App, task: &Task, width: u16, height: u16) -> view::Body {
    let wide = width >= 72;
    let (left, right) = split_body(width, height, 55);
    let description_width = if wide { left.width } else { width };
    let metadata_width =
        (if wide { right.width } else { width }).saturating_sub(CONTENT_PADDING * 2);
    let description_text: std::borrow::Cow<'_, str> = if task.native_source.is_some() {
        task.description.as_deref().unwrap_or("").into()
    } else if let Some(details) = app.native_todos.details(task) {
        format!(
            "{details}\nTASK DESCRIPTION\n{}",
            task.description.as_deref().unwrap_or("No description.")
        )
        .into()
    } else {
        task.description
            .as_deref()
            .unwrap_or("No description.")
            .into()
    };
    let description_text = if task.native_source.is_none() && !task.prerequisite_ids.is_empty() {
        Cow::Owned(format!(
            "{}\n{}",
            prerequisite_details(app, task),
            description_text
        ))
    } else {
        description_text
    };
    let description = Paragraph::new(
        description_text
            .lines()
            .map(|line| {
                view::user_text_line(line, view::normal(), app.started.elapsed().as_millis())
            })
            .collect::<Vec<_>>(),
    )
    .wrap(Wrap { trim: false });
    let description_height = description
        .line_count(
            description_width
                .saturating_sub(2 + CONTENT_PADDING * 4)
                .max(1),
        )
        .max(1)
        .min(u16::MAX as usize - 8) as u16
        + 2;
    let workspace_name = app
        .projects
        .iter()
        .find(|project| Some(project.id) == app.project_id)
        .map(|project| project.name.as_str());
    let mut workspace = if let Some(name) = workspace_name {
        view::user_text_line(name, view::normal(), app.started.elapsed().as_millis())
    } else {
        Line::raw("Workspace unavailable")
    };
    workspace.spans.extend([
        Span::styled(" · ", view::normal().fg(Color::Gray)),
        Span::styled(
            task.execution_state.as_str(),
            view::normal().fg(Color::Gray),
        ),
    ]);
    let stacked_labels = metadata_width < 28;
    let label_width = if stacked_labels {
        0
    } else if task.native_source.is_some() {
        18
    } else {
        16 // "This iteration" plus a two-cell gutter before its value.
    };
    let value_width = metadata_width.saturating_sub(label_width);
    let row_gap = u16::from(wide && height >= 10);
    let mut fields = Vec::with_capacity(11);
    fields.extend(timing_rows(task).map(|(label, value)| (label, Line::raw(value), false)));
    fields.extend([
        (
            "◇  Model",
            Line::raw(task.model.as_deref().unwrap_or("Not selected")),
            false,
        ),
        ("▱  Workspace", workspace, false),
        (
            "Trigger mode",
            Line::raw(if task.native_source.is_some() {
                "fifo · observed only, can't run"
            } else {
                task.trigger_mode.label()
            }),
            false,
        ),
        (
            "Images",
            Line::raw(format!(
                "{}{}",
                task.images.len(),
                if task.images.is_empty() {
                    String::new()
                } else {
                    format!(
                        " · {}",
                        task.images
                            .iter()
                            .map(|image| image.mime_type.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            )),
            false,
        ),
        (
            "♧  Type",
            Line::raw(if task.native_source.is_some() {
                "Herdr observation"
            } else {
                task.task_kind.label()
            }),
            false,
        ),
    ]);
    if let Some(summary) = view::subagent_summary(task) {
        fields.push(("OMP children", Line::raw(format!("{summary} · Open Details for assignments and results.")), false));
    }
    if let Some(source) = &task.native_source {
        fields.push((
            "Input kind",
            Line::raw(if source.steering {
                "Steering"
            } else {
                "Prompt"
            }),
            false,
        ));
        fields.push((
            "Parent prompt ID",
            Line::raw(source.parent_prompt_id.as_deref().unwrap_or("None")),
            false,
        ));
    }
    fields.push(("▤  Task ID", Line::raw(task.id.to_string()), true));
    let fields: Vec<_> = fields
        .into_iter()
        .map(|(label, value, copy)| {
            let copy_width = if copy {
                3.min(value_width.saturating_sub(1))
            } else {
                0
            };
            let text_width = value_width.saturating_sub(copy_width);
            let value = Paragraph::new(value).wrap(Wrap { trim: false });
            let rows = value
                .line_count(text_width.max(1))
                .max(1)
                .min(u16::MAX as usize / 8) as u16;
            (label, value, rows, text_width, copy_width)
        })
        .collect();
    let metadata_height = fields
        .iter()
        .fold(1u16, |rows, (_, _, value_rows, _, _)| {
            rows.saturating_add(*value_rows + u16::from(stacked_labels))
        })
        .saturating_add(row_gap * fields.len().saturating_sub(1) as u16);
    let content_height = height.max(if wide {
        description_height.max(metadata_height)
    } else {
        description_height
            .saturating_add(metadata_height)
            .saturating_add(CARD_GAP)
    });
    let mut body = view::Body::new(width, content_height);
    let (description_rect, metadata_rect) = if wide {
        split_body(width, content_height, 55)
    } else {
        (
            Rect::new(0, 0, width, description_height),
            Rect::new(0, description_height + CARD_GAP, width, metadata_height),
        )
    };
    divider(&mut body, metadata_rect);
    let mut description_rect = description_rect.inner(Margin::new(CONTENT_PADDING, 0));
    if wide {
        description_rect.height = height.max(description_height);
    }
    let metadata_rect = metadata_rect.inner(Margin::new(CONTENT_PADDING, 0));
    let inner = content_panel(&mut body.buffer, description_rect, " Description ");
    description.render(inner, &mut body.buffer);
    body.hits.push(view::Hit::plain(
        description_rect,
        Target::Dock(Action::Details),
    ));
    Paragraph::new("Task Metadata")
        .style(view::normal().fg(SECTION_HEADING))
        .render(
            Rect::new(metadata_rect.x, metadata_rect.y, metadata_rect.width, 1),
            &mut body.buffer,
        );
    let mut y = metadata_rect.y + 1;
    for (label, value, rows, text_width, copy_width) in fields {
        Paragraph::new(label)
            .style(view::normal().fg(Color::Gray))
            .render(
                Rect::new(
                    metadata_rect.x,
                    y,
                    if stacked_labels {
                        metadata_rect.width
                    } else {
                        label_width
                    },
                    1,
                ),
                &mut body.buffer,
            );
        y += u16::from(stacked_labels);
        value.render(
            Rect::new(metadata_rect.x + label_width, y, text_width, rows),
            &mut body.buffer,
        );
        if copy_width > 0 {
            control(
                &mut body.buffer,
                &mut body.hits,
                app,
                Rect::new(
                    metadata_rect.x + label_width + text_width.min(36),
                    y,
                    copy_width,
                    1,
                ),
                if copy_width == 3 { " ▣ " } else { "▣" },
                Action::CopyId,
            );
        }
        y = y.saturating_add(rows).saturating_add(row_gap);
    }
    body
}

fn connections_body(app: &mut App, task_index: usize, width: u16, height: u16) -> view::Body {
    if app.tasks[task_index].native_source.is_some()
        && connection_count(app, &app.tasks[task_index]) == 0
    {
        let text = Paragraph::new(super::NATIVE_READ_ONLY).wrap(Wrap { trim: false });
        let rows = text
            .line_count(width.saturating_sub(2).max(1))
            .min(u16::MAX as usize - 2) as u16
            + 2;
        let mut body = view::Body::new(width, height.max(rows));
        let inner = content_panel(
            &mut body.buffer,
            Rect::new(0, 0, width, rows),
            " Herdr observed · no dependencies ",
        );
        text.render(inner, &mut body.buffer);
        return body;
    }
    let rows = connection_rows(app, &app.tasks[task_index]);
    let wide = width >= 72;
    let count = |outgoing| rows.iter().filter(|row| row.outgoing == outgoing).count();
    let section_height = |outgoing, collapsed| {
        if collapsed {
            1
        } else {
            let cards = count(outgoing).max(1).min(16000) as u16;
            1 + cards * 3 + cards.saturating_sub(1) * CARD_GAP
        }
    };
    let incoming_height = section_height(false, app.inspector.incoming_collapsed);
    let outgoing_height = section_height(true, app.inspector.outgoing_collapsed);
    let content_height = height.max(if wide {
        incoming_height.max(outgoing_height)
    } else {
        incoming_height
            .saturating_add(outgoing_height)
            .saturating_add(1)
    });
    let mut body = view::Body::new(width, content_height);
    let (incoming, outgoing) = if wide {
        split_body(width, content_height, 50)
    } else {
        (
            Rect::new(0, 0, width, incoming_height),
            Rect::new(0, incoming_height + 1, width, outgoing_height),
        )
    };
    divider(&mut body, outgoing);
    let mut link_ids = std::collections::HashSet::new();
    let mut link_ordinal = 0;
    for (out, section, collapsed) in [
        (false, incoming, app.inspector.incoming_collapsed),
        (true, outgoing, app.inspector.outgoing_collapsed),
    ] {
        let section = section.inner(Margin::new(CONTENT_PADDING, 0));
        if section.is_empty() {
            continue;
        }
        let name = if out { "Outgoing" } else { "Incoming" };
        control(
            &mut body.buffer,
            &mut body.hits,
            app,
            Rect::new(section.x, section.y, section.width, 1),
            &format!(
                "{}  {name} ({})",
                if collapsed { "▸" } else { "▾" },
                count(out)
            ),
            Action::ToggleDirection(out),
        );
        if app.inspector.hovered_control != Some(Action::ToggleDirection(out)) {
            body.buffer.set_style(
                Rect::new(section.x, section.y, section.width, 1),
                Style::default().fg(SECTION_HEADING),
            );
        }
        if collapsed {
            continue;
        }
        if count(out) == 0 {
            let rect = Rect::new(section.x, section.y + 1, section.width, 3);
            let inner = content_panel(&mut body.buffer, rect, "");
            Paragraph::new(format!("No {} connections.", name.to_lowercase()))
                .style(view::normal().fg(Color::DarkGray))
                .render(inner, &mut body.buffer);
        }
        for (index, row) in rows
            .iter()
            .filter(|row| row.outgoing == out)
            .take(16000)
            .enumerate()
        {
            let rect = Rect::new(
                section.x,
                section.y + 1 + index as u16 * (3 + CARD_GAP),
                section.width,
                3,
            );
            let inner = content_panel(&mut body.buffer, rect, "");
            let overflow_width = 3.min(inner.width);
            let id_width = if inner.width >= 32 { 11 } else { 0 };
            let text = Rect::new(
                inner.x,
                inner.y,
                inner.width.saturating_sub(overflow_width + id_width + 1),
                1,
            );
            let short_id: String = row.connection.chars().take(8).collect();
            let label = format!(
                "{} {}  {}  {}",
                if out { "OUT" } else { "IN" },
                if out { "→" } else { "←" },
                row.kind,
                row.label
            );
            if id_width > 0 {
                Paragraph::new(format!("[{short_id}]"))
                    .style(view::normal().fg(view::MAUVE))
                    .alignment(ratatui::layout::Alignment::Right)
                    .render(
                        Rect::new(
                            inner.right() - overflow_width - id_width,
                            inner.y,
                            id_width,
                            1,
                        ),
                        &mut body.buffer,
                    );
            }
            if let Some(id) = row.task {
                let link = if link_ids.insert(id) {
                    Action::Link(id)
                } else {
                    Action::RepeatedLink(id, link_ordinal)
                };
                let selected = app.inspector.focused_control() == Some(&link);
                link_ordinal += 1;
                control(
                    &mut body.buffer,
                    &mut body.hits,
                    app,
                    text,
                    &label,
                    link,
                );
                if selected && app.inspector.focused {
                    body.buffer[(rect.x, rect.y + 1)]
                        .set_symbol("›")
                        .set_fg(view::MAUVE);
                }
            } else {
                Paragraph::new(view::clipped_text(&label, text.width as usize))
                    .render(text, &mut body.buffer);
            }
            let badge_width = 3.min(text.width);
            for x in text.x..text.x + badge_width {
                body.buffer[(x, text.y)]
                    .set_bg(view::PROJECT_TAB_ACTIVE_BACKGROUND)
                    .set_fg(Color::White);
            }
            if !row.connection.is_empty() {
                control(
                    &mut body.buffer,
                    &mut body.hits,
                    app,
                    Rect::new(
                        inner.right().saturating_sub(overflow_width),
                        inner.y,
                        overflow_width,
                        1,
                    ),
                    " ⋮ ",
                    Action::Overflow(row.connection.clone(), row.task),
                );
            }
        }
    }
    body
}

fn activity_body(app: &App, task: &Task, width: u16, height: u16) -> view::Body {
    let events = activity(app, task);
    let wide = width >= 72;
    let (left, right) = split_body(width, height, 31);
    let log_width = (if wide { right.width } else { width }).saturating_sub(CONTENT_PADDING * 2);
    let visible: Vec<_> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| {
            app.inspector.filter == EventFilter::All || app.inspector.filter == event.kind
        })
        .map(|(index, event)| {
            let rows = Paragraph::new(event.text.as_ref())
                .wrap(Wrap { trim: false })
                .line_count(log_width.saturating_sub(2 + CONTENT_PADDING * 2).max(1))
                .max(1)
                .min(u16::MAX as usize - 2) as u16
                + 2;
            (index, event, rows)
        })
        .collect();
    let live_status = app.queue.ask_user_status.as_deref().filter(|_| {
        task.native_source.is_none()
            && app.queue.active_task_ids.len() == 1
            && app.queue.active_task_ids.contains(&task.id)
    });
    let status_width = (if wide { left.width } else { width }).saturating_sub(CONTENT_PADDING * 2);
    let status_height = 2 + live_status.map_or(0, |text| {
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .line_count(status_width.max(1))
            .min(u16::MAX as usize - 4) as u16
            + 1
    });
    let empty = Paragraph::new(if events.is_empty() {
        "No saved activity for this task."
    } else {
        "No saved events match this filter."
    })
    .style(view::normal().fg(Color::DarkGray))
    .wrap(Wrap { trim: false });
    let empty_height = if visible.is_empty() {
        empty
            .line_count(log_width.saturating_sub(2 + CONTENT_PADDING * 2).max(1))
            .max(1)
            .min(u16::MAX as usize - 3) as u16
            + 2
    } else {
        0
    };
    let log_height = if visible.is_empty() {
        1 + empty_height
    } else {
        visible
            .iter()
            .enumerate()
            .fold(1u16, |rows, (index, (_, _, height))| {
                rows.saturating_add(*height)
                    .saturating_add(if index == 0 { 0 } else { CARD_GAP })
            })
    };
    let content_height = height.max(if wide {
        log_height.max(status_height)
    } else {
        log_height.saturating_add(status_height).saturating_add(1)
    });
    let mut body = view::Body::new(width, content_height);
    let (status, log) = if wide {
        split_body(width, content_height, 31)
    } else {
        (
            Rect::new(0, 0, width, status_height),
            Rect::new(0, status_height + 1, width, log_height),
        )
    };
    divider(&mut body, log);
    let status = status.inner(Margin::new(CONTENT_PADDING, 0));
    let log = log.inner(Margin::new(CONTENT_PADDING, 0));
    Paragraph::new("Execution Status")
        .style(view::normal().fg(SECTION_HEADING))
        .render(
            Rect::new(status.x, status.y, status.width, 1),
            &mut body.buffer,
        );
    control(
        &mut body.buffer,
        &mut body.hits,
        app,
        Rect::new(status.x, status.y + 1, status.width, 1),
        &native_status(task).map_or_else(
            || format!("◷ Execution: {}", task.execution_state.as_str()),
            |status| format!("◷ Observed: {status}"),
        ),
        Action::ExecutionSummary,
    );
    if let Some(text) = live_status {
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .style(view::normal().fg(view::CYAN))
            .render(
                Rect::new(
                    status.x,
                    status.y + 3,
                    status.width,
                    status_height.saturating_sub(3),
                ),
                &mut body.buffer,
            );
    }
    Paragraph::new(format!("▤ Activity Log ({})", visible.len()))
        .style(view::normal().fg(SECTION_HEADING))
        .render(Rect::new(log.x, log.y, log.width, 1), &mut body.buffer);
    if visible.is_empty() {
        let inner = content_panel(
            &mut body.buffer,
            Rect::new(log.x, log.y + 1, log.width, empty_height),
            "",
        );
        empty.render(inner, &mut body.buffer);
    }
    let mut y = log.y.saturating_add(1);
    for (index, event, rows) in visible {
        let rows = rows.min(content_height.saturating_sub(y));
        if rows == 0 {
            break;
        }
        let rect = Rect::new(log.x, y, log.width, rows);
        y = y.saturating_add(rows).saturating_add(CARD_GAP);
        let inner = content_panel(&mut body.buffer, rect, &format!(" {} ", event.title));
        Paragraph::new(event.text.as_ref())
            .wrap(Wrap { trim: false })
            .style(view::normal().fg(if event.kind == EventFilter::Errors {
                view::RED
            } else {
                Color::Gray
            }))
            .render(inner, &mut body.buffer);
        body.hits
            .push(view::Hit::plain(rect, Target::Dock(Action::Event(index))));
    }
    body
}

pub(super) fn draw(frame: &mut Frame, app: &mut App, area: Rect, geometry: &mut view::Geometry) {
    let task_id = app.selected_task().map(|t| t.id);
    if app.inspector.bind(app.project_id, task_id) {
        app.detail_scroll = 0;
    }
    app.connections.hide_inspector();
    app.inspector.area = area;
    app.inspector.scene.clip = area;
    app.inspector.body = Rect::default();
    app.inspector.max_scroll = 0;
    geometry.details = area;
    app.inspector.tab_areas.clear();
    app.inspector.controls.clear();
    let first_hit = geometry.hits.len();
    let edit_enabled = app.toolbar_available(ToolbarHover::Edit);
    if area.is_empty() {
        return;
    }
    let border = if app.inspector.focused || app.inspector.resizing() {
        view::button_border(true)
    } else {
        BORDER
    };
    let block = view::rounded().border_style(view::normal().fg(border));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    geometry.hits.push(view::Hit::plain(
        resize::grip(frame.buffer_mut(), area, resize::Edge::Top, border),
        Target::Dock(Action::Resize),
    ));
    if inner.is_empty() {
        return;
    }
    let index = task_id.and_then(|id| app.tasks.iter().position(|t| t.id == id));
    let context_available = task_context_available(app, index);
    let connection_count = index.map_or(0, |index| connection_count(app, &app.tasks[index]));
    let boxed = area.height >= 9 && inner.width >= 21;
    let tab_height = if boxed { 3 } else { 1 };
    // Keep controls below the resize divider: neither disabled tabs nor their
    // separators may fall through to the divider's drag target.
    let tab_y = inner.y;
    let edit_width = if index.is_some() {
        let reserved = if boxed { 16 } else { 8 };
        9.min(inner.width.saturating_sub(reserved))
    } else {
        0
    };
    let tabs_right = inner
        .right()
        .saturating_sub(edit_width + u16::from(edit_width > 0));
    if tab_height > 0 {
        let full_connection = format!("{} ({connection_count})", Tab::Connections.label());
        let short_connection = format!("↔ {connection_count}");
        let short = ["≡ Det", short_connection.as_str(), "▤ Ctx", "◷ Act"];
        let icons = ["≡", "↔", "▤", "◷"];
        let tabs = std::array::from_fn(|i| {
            let tab = Tab::ALL[i];
            let full = if tab == Tab::Connections { full_connection.as_str() } else { tab.label() };
            view::FooterTab {
                labels: [full, short[i], icons[i]],
                state: super::menu::ButtonState::new(
                    app.inspector.focused_control() == Some(&Action::Tab(tab)), app.inspector.tab == tab,
                ),
                available: tab != Tab::Context || context_available,
            }
        });
        let slots = view::footer_tabs::<4>(
            frame, &mut app.inspector.scene, app.started.elapsed().as_millis(),
            Rect::new(inner.x, tab_y, tabs_right.saturating_sub(inner.x), tab_height), tabs,
            |i, _| app.inspector.hovered_tab == Some(Tab::ALL[i]),
        );
        for (rect, tab) in slots.into_iter().zip(Tab::ALL) {
            if (tab != Tab::Context || context_available) && !rect.is_empty() {
                app.inspector.tab_areas.push((rect, tab));
                geometry.hits.push(view::Hit::segment(rect, Target::Dock(Action::Tab(tab))));
            }
        }
    }
    if edit_width > 0 {
        let rect = Rect::new(
            inner.right() - edit_width,
            tab_y,
            edit_width,
            tab_height.max(1).min(inner.height),
        );
        let available = app.toolbar_available(ToolbarHover::Edit);
        let (label_color, _) = view::toolbar_control_colors(&Target::Edit, available);
        let content = if available && app.inspector.hovered_control == Some(Action::Edit) {
            view::standard_hover_line("Edit", app.started.elapsed().as_millis())
        } else {
            Line::from("Edit")
        };
        view::toolbar_button(
            frame,
            content,
            rect,
            view::normal().fg(label_color),
            super::menu::ButtonState::from(
                app.inspector.focused && app.inspector.focused_control == Some(Action::Edit),
            ).style(available),
            0,
            Some((
                &mut app.inspector.scene,
                Some((
                    super::graphics::IconKind::Edit,
                    if available {
                        Color::White
                    } else {
                        view::PLACEHOLDER
                    },
                )),
            )),
        );
        if available
            || app
                .selected_task()
                .is_some_and(|task| task.native_source.is_some())
        {
            geometry.hits.push(if rect.height >= 3 {
                view::Hit::boxed(rect, Target::Dock(Action::Edit))
            } else {
                view::Hit::plain(rect, Target::Dock(Action::Edit))
            });
        }
    }
    app.inspector.record_controls(frame, &geometry.hits[first_hit..], edit_enabled);
    let body_start = geometry.hits.len();
    let heading_height = 1.min(inner.bottom().saturating_sub(tab_y + tab_height));
    let heading = Rect::new(inner.x, tab_y + tab_height, inner.width, heading_height);
    if heading.is_empty() {
        return;
    }
    let divider_y = if app.inspector.tab == Tab::Connections && index.is_some() {
        heading.y
    } else {
        heading.bottom()
    };
    app.inspector.body = Rect::new(
        inner.x,
        divider_y,
        inner.width,
        inner.bottom().saturating_sub(divider_y),
    );
    let heading_y = heading.y + heading.height / 2;
    let Some(index) = index else {
        frame.render_widget(
            Paragraph::new("Select a task, or press N to create one.")
                .style(view::normal().fg(Color::Gray)),
            Rect::new(heading.x, heading_y, heading.width, 1),
        );
        // Preserve routing-decision actions when a connection, not a task, is selected.
        if app.inspector.tab == Tab::Connections
            && app.connections.selected.is_some()
            && !app.inspector.body.is_empty()
        {
            let source = app.board_reference();
            app.connections.draw_inspector(
                frame,
                app.inspector.body,
                source.as_ref(),
                app.detail_scroll,
                &mut geometry.hits,
            );
        }
        app.inspector.record_controls(frame, &geometry.hits[body_start..], edit_enabled);
        return;
    };
    if app.inspector.tab != Tab::Connections {
        let task = &app.tasks[index];
        let filter_width = if app.inspector.tab == Tab::Activity {
            17.min(heading.width / 2)
        } else {
            0
        };
        let status = native_status(task).unwrap_or_else(|| {
            if task.blocked_by.is_empty() {
                status_name(task.status)
            } else {
                "Blocked · prerequisites"
            }
        });
        let status_width = status.width() as u16;
        let text_width = heading
            .width
            .saturating_sub(filter_width + u16::from(filter_width > 0));
        let id = format!("#{} ", app.task_number(index));
        let id_width = (id.width() as u16).min(text_width.saturating_sub(status_width + 3));
        let title_width = (task.title.width().min(u16::MAX as usize) as u16)
            .min(text_width.saturating_sub(id_width + status_width + 3));
        let title = view::clipped_text(&task.title, usize::from(title_width));
        let accent = view::task_accent(app, task);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    view::clipped_text(&id, usize::from(id_width)),
                    view::task_title_style(task, accent, view::normal().fg(view::CYAN)),
                ),
                Span::styled(
                    title,
                    view::task_title_style(task, accent, view::normal().fg(Color::White))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" · {status}"),
                    view::normal().fg(if super::failed_terminal_task(task) {
                        view::RED
                    } else {
                        status_color(task.status)
                    }),
                ),
            ])),
            Rect::new(heading.x, heading_y, text_width, 1),
        );
        geometry.hits.push(view::Hit::plain(
            Rect::new(heading.x, heading_y, (id_width + title_width).min(text_width), 1),
            Target::Dock(Action::Title),
        ));
        let status_x = heading.x + id_width + title_width + 3;
        if status_x < heading.x + text_width {
            geometry.hits.push(view::Hit::plain(
                Rect::new(
                    status_x,
                    heading_y,
                    status_width.min(heading.x + text_width - status_x),
                    1,
                ),
                Target::Dock(Action::Execution),
            ));
        }
        if filter_width > 0 {
            control(
                frame.buffer_mut(),
                &mut geometry.hits,
                app,
                Rect::new(heading.right() - filter_width, heading_y, filter_width, 1),
                &format!("{} ▾", app.inspector.filter.label()),
                Action::Filter,
            );
        }
    }
    app.inspector.record_controls(frame, &geometry.hits[body_start..], edit_enabled);
    let body_start = geometry.hits.len();
    let body = app.inspector.body;
    if body.is_empty() {
        return;
    }
    let width = body.width.saturating_sub(1).max(1);
    let content = match app.inspector.tab {
        Tab::Details => details_body(app, &app.tasks[index], width, body.height),
        Tab::Connections => connections_body(app, index, width, body.height),
        Tab::Activity => activity_body(app, &app.tasks[index], width, body.height),
        Tab::Context => return,
    };
    app.inspector.max_scroll = view::editor_mount(
        frame,
        content,
        Rect::new(body.x, body.y, width, body.height),
        &mut app.detail_scroll,
        &mut false,
        super::form::Field::Title,
        false,
        &mut geometry.hits,
    );
    app.inspector.record_controls(frame, &geometry.hits[body_start..], edit_enabled);
    if app.inspector.max_scroll > 0 {
        view::editor_scrollbar(
            frame,
            Rect::new(body.right() - 1, body.y, 1, body.height),
            app.inspector.max_scroll,
            app.detail_scroll,
        );
    }
}

pub(super) fn action(app: &mut App, action: Action) {
    match action {
        Action::CloseOverlay => app.inspector.overlay = None,
        Action::OverlayContext => {
            if let Some(id) = app.inspector.overlay.as_ref().and_then(|overlay| overlay.context_task) {
                open_task_context(app, id);
            }
        }
        Action::Routing(action) => app.connections.action(action, &app.work, &app.models, &app.hierarchy),
        Action::Todos => app.open_todos(),
        Action::Screenshot(action) => app.screenshot_action(action),
        Action::CopyId => {
            if let Some(task) = app.selected_task() {
                let id = task.id.to_string();
                app.message = match app.clipboard.copy(&id) {
                    Ok(()) => "Task ID copied.".into(),
                    Err(error) => error,
                };
            }
        }
        Action::Details => {
            if let Some(task) = app.selected_task() {
                let mut text = format!("{}\n{}\n\n{}", task.title, task.id, task.description.as_deref().unwrap_or("No description."));
                text.push_str("\n\n");
                for (label, value) in timing_rows(task) {
                    use std::fmt::Write;
                    let _ = writeln!(text, "{label}: {value}");
                }
                text.push('\n');
                text.push_str(&prerequisite_details(app, task));
                text.push('\n');
                if let Some(details) = app.native_todos.details(task) {
                    text.push_str(&details);
                    text.push_str("\n\n");
                }
                for line in view::inspector_details(app, task, app.started.elapsed().as_millis())
                    .into_iter().skip(1 + task.description.as_deref().unwrap_or("No description.").lines().count())
                {
                    for span in line.spans {
                        text.push_str(&span.content);
                    }
                    text.push('\n');
                }
                let id = task.id;
                let managed = task.native_source.is_none();
                if managed {
                    text.push_str("\nGoal attempts and worker recovery (oldest first, separate from run status)\nPlay lets eligible work start. It doesn't change the owner, make decisions or authorize repeating an action whose outcome is unknown.\n");
                }
                app.inspector.open("Task Details", None, text);
                let overlay = app.inspector.overlay.as_mut().unwrap();
                overlay.context_task = Some(id);
                if managed {
                    let request = Uuid::new_v4();
                    overlay.goal_request = Some((request, overlay.text.len()));
                    overlay.text.push_str("Reading goal attempts…");
                    if app.work.send(super::Work::GoalAttempts(request, id)).is_err() {
                        app.inspector.receive_goal_attempts(request, Err("API worker stopped.".into()));
                    }
                }
            }
        }
        Action::Execution | Action::ExecutionSummary => {
            if let Some(task) = app.selected_task() {
                let mut text = native_details(task).unwrap_or_else(|| format!("Execution: {}", task.execution_state.as_str()));
                if task.native_source.is_none() && app.queue.active_task_ids.len() == 1 && app.queue.active_task_ids.contains(&task.id)
                    && let Some(status) = &app.queue.ask_user_status
                {
                    text.push_str(&format!("\n\n{status}"));
                }
                let events = activity(app, task);
                if events.is_empty() {
                    text.push_str("\n\nNo saved activity for this task.");
                }
                for event in events {
                    text.push_str(&format!("\n\n{}\n{}", event.title, event.text));
                }
                app.inspector.open("Retained Activity", None, text);
            }
        }
        Action::Event(index) => {
            if let Some(event) = app.selected_task().and_then(|task| activity(app, task).into_iter().nth(index)) {
                let text = format!("{}\n\n{}", event.title, event.text);
                app.inspector.open("Retained Event", None, text);
            }
        }
        Action::ToggleDirection(outgoing) => {
            if outgoing {
                app.inspector.outgoing_collapsed = !app.inspector.outgoing_collapsed;
            } else {
                app.inspector.incoming_collapsed = !app.inspector.incoming_collapsed;
            }
            app.inspector.focused = true;
            app.detail_scroll = 0;
        }
        Action::Overflow(id, linked) => {
            let mut options = vec![
                ("Inspect connection".into(), Action::InspectConnection(id.clone())),
                (
                    "✎ Edit connection".into(),
                    Action::EditConnection(id.clone()),
                ),
            ];
            if let Some(task) = linked {
                options.push((
                    "→ Open linked task".into(),
                    Action::Link(task),
                ));
            }
            app.inspector.menu = Some(Menu { viewport: Rect::default(), anchor: Action::Overflow(id, linked), options, selected: 0 });
        }
        Action::InspectConnection(id) => {
            if let Some(record) = app.connections.connections.iter().find(|record| record["id"].as_str() == Some(id.as_str())) {
                let text = serde_json::to_string_pretty(record).unwrap_or_else(|_| record.to_string());
                app.inspector.open("Saved Connection · Read-Only", None, text);
            } else {
                app.message = "Saved connection is unavailable. Refresh to inspect the current routes.".into();
            }
        }
        Action::EditConnection(id) => {
            if app.connections.connections.iter().any(|record| record["id"].as_str() == Some(id.as_str())) {
                app.connections.selected = Some(id);
                app.connection_edit();
            }
        }
        Action::Filter => {
            app.inspector.menu = Some(Menu {
                viewport: Rect::default(),
                anchor: Action::Filter,
                options: EventFilter::ALL.into_iter().map(|filter| (filter.label().into(), Action::SetFilter(filter))).collect(),
                selected: EventFilter::ALL.iter().position(|filter| *filter == app.inspector.filter).unwrap_or(0),
            });
        }
        Action::SetFilter(filter) => {
            app.inspector.filter = filter;
            app.detail_scroll = 0;
        }
        Action::Tab(tab) => {
            if tab == Tab::Context {
                if let Some(id) = app.selected_task().map(|t| t.id) {
                    open_task_context(app, id);
                }
                return;
            }
            app.inspector.tab = tab;
            app.inspector.focused = true;
            app.inspector.focused_control = Some(Action::Tab(tab));
            app.detail_scroll = 0;
        }
        Action::Resize => {}
        Action::Edit => {
            if app.selected_task().is_some() {
                app.dispatch_toolbar(ToolbarHover::Edit);
            }
        }
        Action::Link(id) | Action::RepeatedLink(id, _) => {
            if app.tasks.iter().any(|t| t.id == id) {
                app.reveal_task(id);
                app.detail_scroll = 0;
                app.inspector.focused = false;
                app.toolbar_selected = None;
                if app.dashboard_view == DashboardView::Dag {
                    app.queue_dag_camera(super::DagCameraRequest::RevealSelected);
                }
            }
        }
        Action::Title => {
            if let Some(t) = app.selected_task() {
                let text = format!("{}\n{}\n{}", t.title, t.id, native_details(t).unwrap_or_else(|| status_name(t.status).into()));
                app.inspector.open("Task Title", None, text);
            }
        }
        Action::Help => app
            .inspector
            .open("Keyboard Shortcuts", Some(super::graphics::IconKind::Keyboard), format!("SELECTORS\nArrows move focus. Shift+Left/Right or < / > changes the focused option. Enter activates it.\nIn Name and HEX, Shift+arrows selects text. The footer shows available shortcuts.\n\n{HELP}\n\nTODOS\nT / F9 opens Todos for all tasks and observed sources in the project.\nTab cycles through Sources, Lists, Inspector, Draft, History and Outcomes.\nPress Enter to select a source or list. In Sources, O grants read access, E grants edit access and U unbinds. Elsewhere, E opens the native JSON editor.\nF2 refreshes. F5 accepts the latest list identity and revision. Ctrl+S submits the change against that revision.\nH opens history. N shows the next page. PgUp/PgDn scroll. Esc closes Todos and keeps drafts.\nFor pending or uncertain requests, Ctrl+Y in Draft or Y elsewhere retries the same operation with its original ID and checks.\nCLOSED includes abandoned items. Closing the checklist doesn't complete the run.\n\nINSPECTOR CONTROLS\nDetails: Enter opens the full description and settings. I copies the full task ID.\nActivity: F opens the filter. O shows all saved diagnostics and output.\nClick Incoming or Outgoing to collapse a section. Use ⋮ to edit a connection or open a linked task.\nClick an activity record to read it in full.\nDropdowns: Up/Down selects, Enter activates. Press Esc or click outside to close.")),
        Action::Status => {
            let mut text = status(app);
            text.push_str("\n\nWorkspace:\n");
            text.push_str(&app.native_source_summary());
            for (label, value) in [
                ("Task/project operation", app.message.as_str()),
                ("Connection operation", app.connections.message.as_str()),
                ("Queue diagnostic", app.queue.error.as_deref().unwrap_or("")),
                (
                    "Usage diagnostic",
                    app.queue.usage.error.as_deref().unwrap_or(""),
                ),
            ] {
                if !value.is_empty() {
                    text.push_str(&format!("\n\n{label}:\n{value}"));
                }
            }
            if let Some(wait) = &app.queue.idle_wait {
                use std::fmt::Write;
                let _ = write!(text, "\n\nWaiting to start: {}\nTask: {}\nNamed owner: ", wait.stage, wait.task_id);
                match wait.owner_id {
                    Some(id) => { let _ = write!(text, "{id}"); }
                    None => text.push_str("none recorded"),
                }
                let _ = write!(text, "\nSince (Unix ms): {}\nNext check: {}", wait.since_ms, wait.next_readback);
            }
            text.push_str(&format!(
                "\n\nPlayback requested: {} · quota hold: {}",
                app.queue.playing, app.queue.usage.paused
            ));
            if let Some(operation_id) = app.queue.maintenance.operation_id {
                text.push_str(&format!(
                    "\n\nMaintenance: {operation_id}\nCurrent work can finish, but queued work must wait. Play records your request without bypassing the hold. Only this maintenance operation can lift the hold. Lifting it doesn't turn on Play or retry failed tasks. Pause still stops active turns between model or tool calls."
                ));
            }
            app.inspector.open("Application Status", None, text);
        }
    }
}

fn task_context_available(app: &mut App, index: Option<usize>) -> bool {
    if !index.is_some_and(|i| Some(app.tasks[i].project_id) == app.project_id) {
        return false;
    }
    app.sync_roster_inventory();
    app.roster.task_context_available(&app.managed_agents)
}

fn open_task_context(app: &mut App, id: uuid::Uuid) {
    let index = app.tasks.iter().position(|t| t.id == id);
    if let Some(index) = index && task_context_available(app, Some(index)) {
        app.roster.inspect_task(&app.tasks[index]);
    }
}

pub(super) fn key(app: &mut App, key: KeyEvent) -> bool {
    if let Some(menu) = app.inspector.menu.as_mut() {
        match key.code {
            KeyCode::Esc => app.inspector.menu = None,
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down if key.modifiers.is_empty() => {
                // Navigate the same row geometry the popup paints, before clipping.
                // The next frame scrolls the selected row into a short viewport.
                let rows = (0..menu.options.len()).map(|index| menu_row(menu.viewport, index));
                if let Some(index) = view::directional_index(rows, Some(menu.selected), key.code) {
                    menu.selected = index;
                }
            }
            KeyCode::BackTab => {
                menu.selected = menu.selected.saturating_sub(1)
            }
            KeyCode::Tab => {
                menu.selected = (menu.selected + 1).min(menu.options.len().saturating_sub(1))
            }
            KeyCode::Enter => {
                let selected = menu
                    .options
                    .get(menu.selected)
                    .map(|(_, action)| action.clone());
                app.inspector.menu = None;
                if let Some(selected) = selected {
                    action(app, selected);
                }
            }
            _ => {}
        }
        return true;
    }
    if let Some(overlay) = app.inspector.overlay.as_mut() {
        if key.modifiers.is_empty() && matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down) {
            let buttons = app.geometry.hits.iter().filter_map(|hit| match hit.target {
                Target::Dock(Action::CloseOverlay) => Some((hit.rect, false)),
                Target::Dock(Action::OverlayContext) => Some((hit.rect, true)),
                _ => None,
            });
            let current = buttons.clone().position(|(_, context)| context == overlay.context_focused);
            if let Some(index) = view::directional_index(buttons.clone().map(|(r, _)| r), current, key.code)
                && let Some((_, context)) = buttons.clone().nth(index)
            {
                overlay.context_focused = context;
                return true;
            }
        }
        match key.code {
            KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.message = match app.clipboard.copy(&overlay.text) {
                    Ok(()) => "Inspector text copied.".into(),
                    Err(error) => error,
                };
            }
            KeyCode::Char('c' | 'C') if let Some(id) = overlay.context_task => open_task_context(app, id),
            KeyCode::Enter if overlay.context_focused && let Some(id) = overlay.context_task => open_task_context(app, id),
            KeyCode::Esc | KeyCode::F(1) | KeyCode::Enter => app.inspector.overlay = None,
            KeyCode::Up => overlay.scroll = overlay.scroll.saturating_sub(1),
            KeyCode::Down => overlay.scroll = overlay.scroll.saturating_add(1),
            KeyCode::PageUp => overlay.scroll = overlay.scroll.saturating_sub(10),
            KeyCode::PageDown => overlay.scroll = overlay.scroll.saturating_add(10),
            KeyCode::Home => overlay.scroll = 0,
            KeyCode::End => overlay.scroll = u16::MAX,
            _ => {}
        }
        return true;
    }
    if key.code == KeyCode::F(1) || key.code == KeyCode::Char('?') {
        action(app, Action::Help);
        return true;
    }
    if key.code == KeyCode::F(4) {
        app.inspector.focused = !app.inspector.focused;
        if app.inspector.focused {
            app.toolbar_selected = None;
            app.connections.route_focus = false;
            if app.inspector.focused_control.is_none() {
                app.inspector.focused_control = Some(Action::Tab(app.inspector.tab));
            }
        }
        return true;
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        match key.code {
            KeyCode::Char('1' | '2' | '3' | '4') => {
                if let KeyCode::Char(c) = key.code {
                    action(app, Action::Tab(Tab::ALL[(c as u8 - b'1') as usize]));
                }
                return true;
            }
            KeyCode::Char('s' | 'S') => {
                action(app, Action::Status);
                return true;
            }
            KeyCode::Up => {
                app.inspector
                    .resize(app.inspector.area.height.saturating_add(1));
                return true;
            }
            KeyCode::Down => {
                app.inspector
                    .resize(app.inspector.area.height.saturating_sub(1));
                return true;
            }
            _ => {}
        }
    }
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        || (key.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(key.code, KeyCode::Left | KeyCode::Right))
    {
        return false;
    }
    if !app.inspector.focused {
        return false;
    }
    if matches!(key.code, KeyCode::Esc) {
        app.inspector.focused = false;
        app.inspector.focused_control = None;
        return true;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }
    if key.modifiers.is_empty() && app.inspector.focused_control == Some(Action::Resize) {
        match key.code {
            KeyCode::Up => {
                app.inspector
                    .resize(app.inspector.area.height.saturating_add(1));
                return true;
            }
            KeyCode::Down => {
                app.inspector
                    .resize(app.inspector.area.height.saturating_sub(1));
                return true;
            }
            _ => {}
        }
    }
    if key.modifiers.is_empty()
        && matches!(
            key.code,
            KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right
        )
    {
        let current_action = app
            .inspector
            .focused_control
            .as_ref()
            .cloned()
            .unwrap_or(Action::Tab(app.inspector.tab));
        let current = app
            .inspector
            .controls
            .iter()
            .position(|(_, action)| action == &current_action);
        if let Some(index) = view::directional_index(
            app.inspector.controls.iter().map(|(rect, _)| *rect),
            current,
            key.code,
        ) {
            let (_, action) = &app.inspector.controls[index];
            app.inspector.focused_control = Some(action.clone());
        }
        return true;
    }
    if key.code == KeyCode::Enter
        && let Some(selected) = app.inspector.focused_control.clone()
        && app.inspector.controls.iter().any(|(_, action)| *action == selected)
    {
        action(app, selected);
        return true;
    }
    match key.code {
        KeyCode::BackTab => action(app, Action::Tab(app.inspector.tab.next(false))),
        KeyCode::Tab => action(app, Action::Tab(app.inspector.tab.next(true))),
        KeyCode::Char('t' | 'T') => action(app, Action::Title),
        KeyCode::Char('i' | 'I') => action(app, Action::CopyId),
        KeyCode::Char('f' | 'F') if app.inspector.tab == Tab::Activity => {
            action(app, Action::Filter)
        }
        KeyCode::Char('o' | 'O') if app.inspector.tab == Tab::Activity => {
            action(app, Action::Execution)
        }
        KeyCode::Enter => return true,
        KeyCode::PageDown => {
            app.detail_scroll = app
                .detail_scroll
                .saturating_add(app.inspector.body.height.max(1))
        }
        KeyCode::PageUp => {
            app.detail_scroll = app
                .detail_scroll
                .saturating_sub(app.inspector.body.height.max(1))
        }
        KeyCode::Home => app.detail_scroll = 0,
        KeyCode::End => app.detail_scroll = app.inspector.max_scroll,
        _ => return false,
    }
    true
}

pub(super) fn mouse(app: &mut App, mouse: MouseEvent) -> bool {
    if mouse.kind == MouseEventKind::Moved {
        app.inspector.hovered_control = match app.geometry.target(mouse.column, mouse.row) {
            Some((Target::Dock(action), _))
                if !matches!(action, Action::Resize | Action::Tab(_)) =>
            {
                Some(action)
            }
            _ => None,
        };
        app.inspector.hovered_tab = app
            .inspector
            .tab_areas
            .iter()
            .find(|(rect, _)| view::contains(*rect, mouse.column, mouse.row))
            .map(|(_, tab)| *tab);
    }
    if app.inspector.menu.is_some() {
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            let target = app.geometry.target(mouse.column, mouse.row);
            app.inspector.menu = None;
            if let Some((Target::Dock(selected), _)) = target {
                action(app, selected);
            }
        }
        return true;
    }
    if let Some(overlay) = app.inspector.overlay.as_mut() {
        match mouse.kind {
            MouseEventKind::ScrollDown => overlay.scroll = overlay.scroll.saturating_add(3),
            MouseEventKind::ScrollUp => overlay.scroll = overlay.scroll.saturating_sub(3),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some((Target::Dock(selected @ (Action::CloseOverlay | Action::OverlayContext)), _)) =
                    app.geometry.target(mouse.column, mouse.row)
                {
                    action(app, selected);
                }
            }
            _ => {}
        }
        return true;
    }
    if app.inspector.drag.active() {
        if let Some(next) = app
            .inspector
            .drag
            .update(mouse, app.inspector.area.height)
        {
            app.inspector.resize(next);
        }
        return true;
    }
    if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
        if let Some((Target::Dock(action_value), _)) = app.geometry.target(mouse.column, mouse.row)
        {
            if matches!(action_value, Action::Resize) {
                if app.task_drag.is_some() || app.dag_drag.is_some() || app.dragging_input.is_some()
                {
                    return false;
                }
                app.toolbar_selected = None;
                app.connections.route_focus = false;
                app.inspector.focused = true;
                app.inspector.focused_control = Some(Action::Resize);
                app.inspector
                    .drag
                    .begin(mouse.row, app.inspector.area.height, resize::Edge::Top);
            } else {
                if !(action_value == Action::Edit && !app.toolbar_available(ToolbarHover::Edit))
                    && app.inspector.controls.iter().any(|(_, control)| *control == action_value)
                {
                    app.toolbar_selected = None;
                    app.connections.route_focus = false;
                    app.inspector.focused = true;
                    app.inspector.focused_control = Some(action_value.clone());
                }
                if matches!(action_value, Action::CopyId | Action::ToggleDirection(_)) {
                    app.inspector.pressed_control = Some(action_value.clone());
                }
                action(app, action_value);
            }
            return true;
        }
        if !view::contains(app.inspector.area, mouse.column, mouse.row) {
            app.inspector.focused = false;
            app.inspector.focused_control = None;
        }
    }
    false
}

pub(super) fn draw_overlay(frame: &mut Frame, app: &mut App, geometry: &mut view::Geometry) {
    if let Some(menu) = app.inspector.menu.as_ref() {
        let area = frame.area();
        let anchor = geometry
            .hits
            .iter()
            .find_map(|hit| match &hit.target {
                Target::Dock(action) if *action == menu.anchor => Some(hit.rect),
                _ => None,
            })
            .unwrap_or(app.inspector.area);
        let width = 25.min(area.width);
        let height = (menu.options.len() as u16 + 2).min(area.height);
        let x = anchor
            .right()
            .saturating_sub(width)
            .clamp(area.x, area.right().saturating_sub(width));
        let y = if anchor.bottom().saturating_add(height) <= area.bottom() {
            anchor.bottom()
        } else {
            anchor.y.saturating_sub(height).max(area.y)
        };
        let rect = Rect::new(x, y, width, height);
        frame.render_widget(Clear, rect);
        let block = view::rounded().border_style(view::normal().fg(view::button_border(true)));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        geometry.hits.clear();
        geometry
            .hits
            .push(view::Hit::plain(rect, Target::ProjectPopup));
        // Keep the focused option on screen in short terminals.
        let first = (menu.selected + 1).saturating_sub(usize::from(inner.height));
        for (offset, (label, action)) in menu.options.iter().skip(first).take(inner.height as usize).enumerate() {
            let index = first + offset;
            let row = menu_row(inner, offset);
            overlay_control(
                frame.buffer_mut(),
                &mut geometry.hits,
                app,
                row,
                label,
                action.clone(),
                index == menu.selected,
            );
        }
        app.inspector.menu.as_mut().unwrap().viewport = inner;
        return;
    }
    let context_task = app.inspector.overlay.as_ref().and_then(|overlay| overlay.context_task);
    let index = context_task.and_then(|id| app.tasks.iter().position(|task| task.id == id));
    let context_available = task_context_available(app, index);
    let Some(overlay) = app.inspector.overlay.as_mut() else {
        return;
    };
    let area = frame.area();
    let width = area.width.saturating_sub(4).min(100);
    let height = area.height.saturating_sub(4).min(30);
    let panel = Rect::new(
        area.x + (area.width - width) / 2,
        (area.y + (area.height - height) / 2)
            .saturating_sub(overlay.rows_above_center)
            .max(area.y),
        width,
        height,
    );
    frame.render_widget(Clear, panel);
    let inner = super::menu::header_at(
        frame,
        &mut app.popup_scene,
        panel,
        Line::raw(overlay.title),
        // Read-only openers are explicitly iconless unless they have shared artwork (Help).
        overlay.icon,
        None,
    );
    let close = view::menu_close_at(panel);
    let context_label = "C Context";
    let context_row = u16::from(overlay.context_task.is_some() && inner.height > 2 && inner.width >= 3);
    overlay.context_focused &= context_row > 0 && context_available;
    view::window_control_icon(frame, &mut app.popup_scene, close, super::graphics::IconKind::Close,
        "x", !overlay.context_focused, super::menu::ButtonState::from(!overlay.context_focused));
    let hint = "↑↓ / PageUp/PageDown scroll · Ctrl+C copy · Esc close";
    let hint_rows = super::keycaps::hint_rows(hint, inner.width).min(inner.height.saturating_sub(context_row));
    let body = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(hint_rows + context_row),
    );
    let text = Paragraph::new(overlay.text.as_str()).wrap(Wrap { trim: false });
    overlay.scroll = overlay.scroll.min(
        text.line_count(body.width.max(1))
            .saturating_sub(body.height as usize)
            .min(u16::MAX as usize) as u16,
    );
    frame.render_widget(text.scroll((overlay.scroll, 0)), body);
    geometry.hits.clear();
    geometry
        .hits
        .push(view::Hit::plain(panel, Target::ProjectPopup));
    if !close.is_empty() {
        geometry.hits.push(view::Hit::plain(close, Target::Dock(Action::CloseOverlay)));
    }
    if context_row > 0 {
        let width = (context_label.width() as u16 + 2).min(inner.width);
        let rect = Rect::new(inner.right() - width, inner.bottom() - 1, width, 1);
        let label = if context_available { Line::raw(context_label) }
            else { Line::styled(context_label, view::normal().fg(view::PLACEHOLDER)) };
        super::menu::scene_button(frame, &mut app.popup_scene, label, rect,
            overlay.context_focused, context_available, true);
        if context_available {
            geometry.hits.push(view::Hit::plain(rect, Target::Dock(Action::OverlayContext)));
        }
    }
    if hint_rows > 0 {
        let hint_rect = Rect::new(
            inner.x,
            inner.bottom().saturating_sub(hint_rows + context_row),
            inner.width,
            hint_rows,
        );
        if app.popup_scene.enabled {
            super::keycaps::draw_scene_hint(frame, &mut app.popup_scene, hint_rect, hint);
        } else {
            super::keycaps::draw_hint(frame, hint_rect, hint);
        }
    }
}

pub(super) fn status(app: &App) -> String {
    if let Some(notice) = app.project_files.loading_notice() {
        return notice.to_owned();
    }
    if let Some((message, at)) = &app.project_files.feedback
        && at.elapsed() < std::time::Duration::from_secs(15)
    {
        return message.clone();
    }
    if let Some(pair) = app.connections.focused_portal() {
        return format!(
            "Source: {} · column {} / border x {} / row {}\nTarget: {} · column {} / border x {} / row {}\nConnection: {}\n{} endpoints overlap here. Click again or use F6 or the arrow keys to cycle through pairs. Alt+S shows these details.",
            task_label(app, &pair.source),
            pair.source_endpoint.column + 1,
            pair.source_endpoint.border_x,
            pair.source_endpoint.row,
            task_label(app, &pair.target),
            pair.target_endpoint.column + 1,
            pair.target_endpoint.border_x,
            pair.target_endpoint.row,
            pair.key,
            app.connections.portal_overlap_count(pair)
        );
    }
    if app.connections.picking {
        return "Pick source → destination · Enter selects · Esc cancels".into();
    }
    if app.dashboard_view == super::DashboardView::Dag
        && app.task_drag.as_ref().is_some_and(|drag| drag.moved) {
        return app.message.clone();
    }
    if app.task_drag.is_some() {
        return "Dragging task · Esc cancels".into();
    }
    if app.busy {
        return "Working…".into();
    }
    if let Some(error) = &app.queue.error {
        return error.clone();
    }
    if let Some(status) = &app.queue.ask_user_status {
        return status.clone();
    }
    if app.queue.maintenance.operation_id.is_some() {
        return format!(
            "Maintenance · Queued work waits. Current work can finish. Play: {}",
            if app.queue.playing { "on" } else { "off" }
        );
    }
    if !app.message.is_empty() && app.message != "Ready" && app.message != "Playing" {
        return app.message.clone();
    }
    if app.queue.usage.paused {
        return if app.queue.playing {
            "Usage hold · Auto-resume on"
        } else {
            "Usage hold · Playback paused"
        }
        .into();
    }
    if let Some(w) = &app.queue.idle_wait {
        return format!("{} · {} · since {} · {}",w.stage,w.task_id,w.since_ms,w.next_readback);
    }
    if let Some(error) = &app.queue.usage.error
        && !app.refresh_pending
    {
        return format!("Usage lookup: {error}");
    }
    if !app.connections.message.is_empty() {
        return app.connections.message.clone();
    }
    if app.interventions.project_pending(app.project_id) {
        return "Waiting for input · Execution paused".into();
    }
    if app.queue.playing {
        return "Playing".into();
    }
    if app.message.is_empty() || app.message == "Ready" {
        "Ready".into()
    } else {
        app.message.clone()
    }
}

pub(super) fn footer(frame: &mut Frame, app: &mut App, area: Rect, geometry: &mut view::Geometry) {
    if area.is_empty() {
        return;
    }
    let padding = 2.min(area.width / 4);
    let area = Rect::new(
        area.x + padding,
        area.y,
        area.width.saturating_sub(2 * padding),
        area.height,
    );
    let project = app
        .projects
        .iter()
        .find(|p| Some(p.id) == app.project_id)
        .filter(|p| !app.provisional_project(p.id))
        .map_or("", |p| p.name.as_str());
    let count_label = format!("{} tasks", app.tasks.len());
    let count_width = count_label.width();
    let right_width = (project.width() + usize::from(!project.is_empty()) * 3 + count_width)
        .min(usize::from(area.width / 4).max(count_width))
        .min(usize::from(area.width));
    let right_label = if !project.is_empty() && right_width >= count_width + 4 {
        format!(
            "{} · {count_label}",
            view::clipped_text(project, right_width - count_width - 3)
        )
    } else {
        count_label
    };
    let right_width = right_width as u16;
    let right = Rect::new(
        area.right().saturating_sub(right_width),
        area.y,
        right_width,
        1,
    );
    let available = area
        .width
        .saturating_sub(right_width + u16::from(right_width > 0));
    let candidates: [&[(&str, &str)]; 4] =
        if matches!(app.toolbar_selected, Some(ToolbarHover::Owner(_))) {
            [
                &[
                    ("Shift←/→", "Adjust"),
                    ("</>", "Adjust"),
                    ("↑↓←→", "Focus"),
                ],
                &[("Shift←/→", "Adjust"), ("</>", "Adjust")],
                &[("Shift←/→", ""), ("</>", "")],
                &[("</>", "")],
            ]
        } else {
            [
                &[
                    ("Alt+Shift+Z", "Take Screenshot"),
                    ("Alt+Shift+X", "Prompt Agent with Screenshots"),
                    ("Alt+Shift+C", "Clear Screenshots"),
                    ("T", "Todos"),
                    ("?", "Shortcuts"),
                ],
                &[
                    ("Alt+Shift+Z", "Take"),
                    ("Alt+Shift+X", "Prompt"),
                    ("Alt+Shift+C", "Clear"),
                    ("T", "Todos"),
                    ("?", "Help"),
                ],
                &[
                    ("Alt⇧Z", ""),
                    ("Alt⇧X", ""),
                    ("Alt⇧C", ""),
                    ("T", ""),
                    ("?", ""),
                ],
                &[("T", ""), ("?", "")],
            ]
        };
    let hint_width = |hints: &[(&str, &str)]| -> usize {
        hints
            .iter()
            .map(|(key, label)| {
                super::keycaps::hint_width(key) + label.width() + usize::from(!label.is_empty())
            })
            .sum::<usize>()
            + hints.len().saturating_sub(1) * 3
    };
    let hints = candidates
        .into_iter()
        .find(|hints| hint_width(hints) <= usize::from(available))
        .unwrap_or(candidates[3]);
    let middle_width = (hint_width(hints) as u16).min(
        area.width
            .saturating_sub(right_width + u16::from(right_width > 0)),
    );
    let middle_x = (area.x + area.width.saturating_sub(middle_width) / 2)
        .min(
            right
                .x
                .saturating_sub(middle_width + u16::from(right_width > 0)),
        )
        .max(area.x);
    let middle = Rect::new(middle_x, area.y, middle_width, 1);
    let mut hint_x = middle.x;
    let first_hit = geometry.hits.len();
    for (index, (key, label)) in hints.iter().enumerate() {
        if index > 0 {
            hint_x = hint_x.saturating_add(3);
            frame.render_widget(
                Paragraph::new(" │ ").style(view::normal().fg(Color::DarkGray)),
                Rect::new(hint_x.saturating_sub(3), middle.y, 3, 1),
            );
        }
        let key_width = super::keycaps::hint_width(key) as u16;
        let width = key_width + label.width() as u16 + u16::from(!label.is_empty());
        let rect = Rect::new(
            hint_x,
            middle.y,
            width.min(middle.right().saturating_sub(hint_x)),
            1,
        );
        super::keycaps::draw_scene_hint(frame, &mut app.inspector.scene, rect, key);
        if !label.is_empty() {
            let label_x = hint_x.saturating_add(key_width + 1).min(middle.right());
            frame.render_widget(
                Paragraph::new(*label).style(view::normal().fg(view::MUTED)),
                Rect::new(label_x, middle.y, rect.right().saturating_sub(label_x), 1),
            );
        }
        let action = match *key {
            "T" => Some(Action::Todos),
            "?" => Some(Action::Help),
            "Alt+Shift+Z" | "Alt⇧Z" => Some(Action::Screenshot(0)),
            "Alt+Shift+X" | "Alt⇧X" => Some(Action::Screenshot(1)),
            "Alt+Shift+C" | "Alt⇧C" => Some(Action::Screenshot(2)),
            _ => None,
        };
        if let Some(action) = action && !rect.is_empty() {
            geometry.hits.push(view::Hit::plain(rect, Target::Dock(action)));
        }
        hint_x = hint_x.saturating_add(width);
    }
    frame.render_widget(
        Paragraph::new(view::clipped_text(&right_label, right.width as usize))
            .alignment(ratatui::layout::Alignment::Right),
        right,
    );
    app.inspector.record_controls(frame, &geometry.hits[first_hit..], true);
}

const HELP: &str = concat!(
    "CLEAN-UP\nShift+U deletes all Done tasks in the active project, across all owners. Herdr history stays intact.\n\n",
    "SCREENSHOTS\nAlt+Shift+Z Take Screenshot: save a full-screen PNG at native resolution in Screenshots/Armed.\nAlt+Shift+X Prompt Agent with Screenshots: send only the Armed images to the owner selected in the main header, then archive that batch.\nAlt+Shift+C Clear Screenshots: move all Armed PNGs to Screenshots/Archived without sending or deleting them.\nCapture requires grim and Wayland. The selected OMP root needs the Screenshots connector.\nRejected images stay Armed. Trackr never retries an unconfirmed prompt automatically.\nWhen the launcher starts the Foot dashboard, Hyprland Lua registers and checks these global shortcuts. It sends actions through the dashboard's private socket without simulating keystrokes or switching windows. Trackr waits up to five seconds for the window to appear without blocking the display. Check the dashboard journal for registration errors. Existing Alt+Shift bindings disable global registration, but the shortcuts still work inside Trackr.\nF10 still expands or collapses the checklist.\n\n",
    "BOARD\nN New task · A Agents · E Edit task/connection · D Duplicate · Del Delete\nC / F8 Pick connection endpoints · Enter selects · Esc cancels\nSpace Project Play/Pause · R Refresh · V Kanban/Graph · Q / Esc Quit\nArrows move focus. Tab / Shift+Tab selects tasks or columns. PgUp/PgDn scrolls the inspector.\nB / Shift+B or ‹ / › switches between managed agents and observed native owners.\nChoosing an owner filters Kanban tasks and counts. Graph centers that owner's lane but keeps all project lanes visible. Selecting a task also selects its owner.\nThe initial owner appears first, then the others in lane order. Changing owners doesn't change task numbers, IDs or saved order.\nNew managed tasks use the selected managed agent and its exact model. If the selection is native or has no owner, choose a named agent in New Task. You can't select the shared model agent. If the roster is empty, create an agent first.\nEdits keep the current model owner unless you reassign the task. Duplicates keep their owner. Deleting an owner doesn't reassign open drafts.\nWhile choosing a Connection destination, use B or the selector arrows to switch owners. Following a link selects its task and owner without starting work. A conditional Connection blocks routing at its source until resolved.\nGraph: scroll to zoom (50–300%), drag empty space to pan, or press 0 to reset. G or the button below zoom switches between top-to-bottom and left-to-right layouts.\nEach agent has a separate ordered lane labeled with its name and exact model. The lane tint extends beyond the cards. Automatic arrows stay within one lane. Switching layouts doesn't change cards, checklists, loops or saved connections.\nDrag managed cards or order arrows to reorder tasks. Native cards stay in place. Native cards and display-order arrows are read-only and don't set execution dependencies.\nF6 Select/cycle saved connection · Enter edits the selected route\nF7 Task/Routing inspector · J Review decision · Y Retry · X Cancel decision\n[ / ] Decision history · H Routing history · Alt+S Full application status\nHover over usage bars or timers for provider, quota window and reset details.\n",
    "\nPLAYBACK\nPlay/Pause applies to the whole project. Selecting an agent doesn't start it. Trackr restores the last Play/Pause setting at startup.\nPlay doesn't change owners, answer decisions or authorize repeating an action whose outcome is unknown. Task Details shows each goal attempt, decision and next check.\nWith one execution slot, a paused task at the front of the FIFO queue normally waits there. If a paused named agent has a pending goal retry or repair, independent work can use the free slot. Prerequisites and routing order still apply. Trackr never substitutes another owner.\nIn parallel mode, Agent Pause affects only that agent. Project Pause prevents all new work from starting.\nOn Linux, Trackr asks the system to prevent idle lock and sleep while playback, queue work, orchestration or routing is active in any project. This includes quota waits, even in AFK mode or with the dashboard hidden or closed.\nPausing, finishing, failing or closing a project releases the request only if no other project needs playback. Shutting down the backend releases all its requests. If D-Bus is unavailable, Trackr logs the problem and playback continues. Trackr never forces an unlock or changes timeouts.\n",
    "\nHUMAN TASKS & DECISIONS\nUse Decisions or Alt+D to reopen pending human tasks, dialogues and routing decisions.\nLater or Esc closes the prompt without answering. Execution stays paused.\nDone completes a human task. A dialogue answer applies only to the current prompt.\nReview the destination and confirm your routing choice.\n",
    "\nINSPECTOR\nF4 Focus inspector/board · Alt+1 Details · Alt+2 Connections · Alt+4 Activity\nArrows move between tabs, links and actions without opening them. Enter opens the focused control. Tab switches tabs.\nPgUp/PgDn scroll · Home/End first/last · Esc returns\nResize with Alt+Up/Down or drag the grip in the middle of the top divider.\nWhen the divider has focus, Up/Down resizes it and Left/Right moves focus.\nAlt+3 opens Context for the selected task. In Task Details, press C. F2 refreshes a delegated read.\nClick the task heading for the full title or the status for diagnostics.\n",
    "\nPROJECTS\nShift+Left/Right Switch project · Alt+N or + New Workspace · Alt+R Rename\nNew Workspace creates a workspace immediately on the Editable source, or on the only source if you have just one. You don't need an open Herdr viewer to create an empty workspace. Existing conversations stay where they are. If creation is unconfirmed, retrying uses the same request.\nHover over or focus the selected project tab to see its native source and whether you can edit it. Editing requires a verified live connection to the owner. The source alone doesn't grant access.\nAlt+Delete Delete with confirmation · Alt+H Imported history\nCtrl+S Save project · Ctrl+O Load project · Esc cancels the picker",
    "\nRight-click a workspace tab or press Menu / Shift+F10 for the focused or active workspace. Choose Set Workspace Goals (G) to enter up to 10,000 characters of plain text. Enter adds a line. Ctrl+S saves. Esc cancels. Save a blank field to clear your goals.",
    "\n\nGRAPH TASK OWNERSHIP\nDrag a task or an attached todo to move the group. Click a todo to inspect it. Esc cancels a drag.\nTo reassign an inactive Default or Agentic Loop task, drop the group in another named agent's lane. This also sets the task's model to that agent's exact model. Drop before, between or after tasks to set the FIFO position. You can also drop into an empty lane.\nTo reorder within the same lane, drop on a task or FIFO arrow. You can't reassign native observations, human tasks or active work.",
    "\n\nAGENTS & LIMITS\nA opens the roster · N New · E Edit · Space Agent Play/Pause\nIf both sources are configured, open the two-source Herdr viewer and select an Editable workspace to add an agent. Existing agents stay in their original workspace.\nD/Delete immediately removes the selected agent and its active work. Task and session history remain.\nAt capacity, New is disabled and the server rejects new agents. Raise the limit to add more. You can't set it below the current roster size.\nArrows move focus. Enter activates the focused button.\nEdit the name, color or model. Use lowercase #rrggbb for HEX.\nOn Color, Shift+Left/Right or ‹ / › cycles through the shared pastel palette.\nNamed agents keep separate conversations even when they use the same model.",
    "\n\nFORMS\nScroll through fields. The header and footer stay in place when you resize the window.\n↑↓←→ Focus · Enter Activate · Tab / Shift+Tab Fields · Ctrl+S Save · Esc Cancel\nCtrl+C Copy selection · Ctrl+V Paste · Drag to select text · Wheel to scroll\nSwitching between Default, Agentic Loop, Prompt User to Complete Task and Ask User keeps your draft fields.\n? / F1 opens this help. Playback, routing and validation rules still apply.",
    "\n\nMULTILINE EDITORS\nDrag the grip at the bottom of a field down to expand it or up to shrink it.\nResize one row at a time with Alt+Up/Down in the field or Up/Down on its grip.\nCtrl+E expands the field or restores its size without changing text, cursor, selection or validation.\nYou can resize descriptions, prompts, checklist items and instructions, routing criteria, reconciliation evidence, JSON drafts and read-only Information boxes. Single-line fields have no grip. Resizing doesn't enable disabled fields.\nTrackr remembers field heights across refreshes and temporary window changes. Fields stay above the footer. Restoring a task or Connection field also restores your scroll position.\nTo resize the whole inspector without changing the selected task, drag its top grip or use Alt+Up/Down."
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_live_status_never_leaks_to_an_unrelated_active_owner() {
        let (mut app, _) = super::super::tests::app(false);
        app.form = None;
        let first = app.tasks[0].id;
        let mut second = app.tasks[0].clone();
        second.id = Uuid::from_u128(900);
        second.task_kind = herdr_trackr::types::TaskKind::AskUser;
        let second_id = second.id;
        app.tasks.push(second);
        let status = "Exclusive dialogue connection progress";
        app.queue.ask_user_status = Some(status.into());
        app.queue.active_task_ids = vec![first, second_id];
        app.select_task_in_view(first, DashboardView::Kanban);
        action(&mut app, Action::Execution);
        assert!(
            !app.inspector
                .overlay
                .as_ref()
                .unwrap()
                .text
                .contains(status)
        );
        app.queue.active_task_ids = vec![second_id];
        action(&mut app, Action::Execution);
        assert!(
            !app.inspector
                .overlay
                .as_ref()
                .unwrap()
                .text
                .contains(status)
        );
        app.select_task_in_view(second_id, DashboardView::Kanban);
        action(&mut app, Action::Execution);
        assert!(
            app.inspector
                .overlay
                .as_ref()
                .unwrap()
                .text
                .contains(status)
        );
    }

    #[test]
    fn goal_history_applies_only_to_the_requested_details_overlay() {
        let mut state = State::default();
        let request = Uuid::new_v4();
        let attempt = Uuid::new_v4();
        let prerequisite = Uuid::new_v4();
        let list = serde_json::from_value(serde_json::json!({"attempts":[{
            "attempt_id":Uuid::new_v4(),"disposition":"retry_scheduled",
            "execution_succeeded":true,"execution_error":null,
            "report":{"outcome":"partial","reason":"One file remains","evidence":"2/3 finished","replay_safe":true}
        },{
            "attempt_id":Uuid::new_v4(),"disposition":"repair_scheduled",
            "execution_succeeded":true,"execution_error":null,
            "report":{"outcome":"partial","reason":"Still missing a file","evidence":"2/3 finished","replay_safe":true}
        },{
            "attempt_id":Uuid::new_v4(),"disposition":"prerequisite_wait","wait_prerequisite_ids":[prerequisite],
            "execution_succeeded":true,"execution_error":null,
            "report":{"outcome":"partial","reason":"Input changed","evidence":"Required source no longer complete","replay_safe":true}
        },{
            "attempt_id":attempt,"disposition":"waiting",
            "execution_succeeded":true,"execution_error":null,
            "report":{"outcome":"needs_input","reason":"Missing decision","evidence":"No approved target","replay_safe":false}
        },{
            "attempt_id":Uuid::new_v4(),"parent_attempt_id":attempt,"checkpoint":"unknown_dispatch",
            "diagnostic_readback":null,"report":null,"execution_succeeded":false,
            "execution_error":"provider disconnected","disposition":"diagnostic_scheduled"
        }]})).unwrap();
        state.open("Task Details", None, "Execution: failed\n".into());
        let overlay = state.overlay.as_mut().unwrap();
        overlay.goal_request = Some((request, overlay.text.len()));
        overlay.text.push_str("Reading goal attempts…");
        assert!(!state.receive_goal_attempts(Uuid::new_v4(), Err("stale".into())));
        assert!(state.receive_goal_attempts(request, Ok(list)));
        let text = &state.overlay.as_ref().unwrap().text;
        for expected in ["Execution: failed", "Execution: succeeded", "Goal: needs_input · waiting", "Missing decision", "No approved target", "Replay safe: false",
            "Goal: partial · repair_scheduled", "Still missing a file", "changed-approach repair scheduled for the same owner",
            "Goal: partial · prerequisite_wait", "waiting for prerequisite success",
            "Goal: no structured report · diagnostic_scheduled", "Effect checkpoint: unknown_dispatch",
            "Continues attempt:", "read-only reconciliation scheduled", "Do not repeat the original action",
            "not proof of dispatch", "repair attempt ID and result", "Play does not release the hold"] {
            assert!(text.contains(expected));
        }
        assert!(text.contains(&attempt.to_string()));
        assert!(text.contains(&prerequisite.to_string()));
        assert!(!text.contains("Reading") && !text.contains("stale"));
        assert!(!state.receive_goal_attempts(request, Err("duplicate".into())));
    }

    #[test]
    fn recovery_history_distinguishes_open_handoff_from_resolved_legacy_evidence() {
        let attempt = Uuid::new_v4();
        let run = Uuid::new_v4();
        let legacy = serde_json::json!({
            "attempt_id":Uuid::new_v4(), "first_ms":1, "last_ms":2, "deadline_ms":900001,
            "first_failure":"Unverified cleanup", "observation":"cleanup", "detail":"Receipt verified",
            "progress":"verified", "play_generation":3, "retry_spent":false,
            "resolved_ms":3, "disposition":"achieved"
        });
        let history = serde_json::from_value(serde_json::json!({"attempts":[], "recoveries":[legacy, {
            "attempt_id":attempt, "first_ms":0, "last_ms":1200000, "deadline_ms":1200000,
            "first_failure":"Active command, idle worker", "observation":"stop_unconfirmed",
            "detail":"Stop response missing", "progress":"no new actions",
            "play_generation":4, "retry_spent":false, "escalated_ms":1200000,
            "run_id":run, "elapsed_ms":1200000, "recent_actions":["started","model_finished"],
            "stop_state":"unconfirmed", "capabilities":["read_receipt"], "next_readback":"Read exact terminal receipt"
        }]})).unwrap();
        let request = Uuid::new_v4();
        let mut state = State::default();
        state.open("Task Details", None, String::new());
        state.overlay.as_mut().unwrap().goal_request = Some((request, 0));
        assert!(state.receive_goal_attempts(request, Ok(history)));
        let text = &state.overlay.as_ref().unwrap().text;
        for expected in ["Recovery history: achieved", "Resolved (Unix ms): 3",
            "Recovery-owner handoff: needs attention (not a user question)", "Outstanding uncertainty (stop_unconfirmed): Stop response missing",
            "Recent actions: started, model_finished", "Guarded stop: unconfirmed", "Reported capabilities: read_receipt",
            "Next safe readback: Read exact terminal receipt", "Elapsed (ms): 1200000"] {
            assert!(text.contains(expected), "{expected}");
        }
        assert!(text.contains(&attempt.to_string()) && text.contains(&run.to_string()));
        assert_eq!(text.matches("Next safe readback").count(), 1);
    }

    #[test]
    fn details_timing_distinguishes_observed_zero_from_an_unknown_interval() {
        let mut task = super::super::tests::observed_task(1);
        let rows = |task: &Task| timing_rows(task).map(|(label, value)| format!("{label}: {value}")).collect::<Vec<_>>();
        assert_eq!(rows(&task), ["Observed span: Not recorded"]);
        task.native_source = None;
        task.elapsed_ms = Some(3_661_000);
        assert_eq!(rows(&task), ["Task elapsed: 1:01:01"]);
        task.task_kind = herdr_trackr::types::TaskKind::AgenticLoop;
        task.loop_progress = serde_json::from_value(serde_json::json!({"iteration":2,"elapsed_ms":42000})).unwrap();
        assert_eq!(rows(&task), ["Loop total: 00:42", "This iteration: Not recorded"]);
        task.loop_progress.as_mut().unwrap().iteration_elapsed_ms = Some(0);
        assert_eq!(rows(&task), ["Loop total: 00:42", "This iteration: 00:00"]);
    }

    #[test]
    fn native_and_managed_details_show_only_evidenced_status_and_results() {
        let (mut app, _) = super::super::tests::app(false);
        app.form = None;
        for native in [false, true] {
            let mut task = super::super::tests::observed_task(1);
            if !native {
                task.native_source = None;
                task.task_config = Some(serde_json::from_value(serde_json::json!({
                    "type":"subagents","agents":[{"name":"Requested","agent":"custom-role","task":"Inspect this"}]
                })).unwrap());
                assert_eq!(view::subagent_summary(&task).as_deref(), Some("Subagents: 1 planned"));
            }
            task.subtasks = vec!["LegacyName".into()];
            task.subagents = serde_json::from_value(serde_json::json!([
                {"id":"Observed","agent":"custom-role","task":"First line\nsecond line","status":"failed","result":"Diagnostics\nEND"},
                {"id":"Other","agent":"scout","task":"Survey","status":"unknown","result":null}
            ])).unwrap();
            let id = task.id;
            app.tasks = vec![task];
            app.select_task_in_view(id, DashboardView::Kanban);
            action(&mut app, Action::Details);
            let text = &app.inspector.overlay.as_ref().unwrap().text;
            for expected in ["Observed OMP subagents: 2", "Observed · role: custom-role · status: failed",
                "First line\nsecond line", "Diagnostics\nEND", "Other · role: scout · status: unknown", "No result reported."] {
                assert!(text.contains(expected), "{expected}");
            }
            assert!(!text.contains("LegacyName · role:"));
            assert!(text.contains("Subagent plan: 1 requested") != native);
        }
    }

    #[test]
    fn native_observation_inspector_retains_full_prompt_output_identity_and_copy() {
        let (mut app, _) = super::super::tests::app(false);
        app.form = None;
        let mut task = super::super::tests::observed_task(1);
        task.description = Some(format!("{}\nPROMPT-END", "prompt line\n".repeat(120)));
        task.execution_output = Some(format!("{}\nOUTPUT-END", "output line\n".repeat(120)));
        task.native_source.as_mut().unwrap().activity =
            herdr_trackr::types::NativeTaskActivity::Offline;
        task.model = Some("openai-codex/gpt-6.2-astra".into());
        task.native_source.as_mut().unwrap().agent_name = "Architecture".into();
        let id = task.id;
        app.tasks = vec![task];
        app.select_task_in_view(id, DashboardView::Kanban);
        let body = details_body(&app, &app.tasks[0], 140, 7);
        let first_description_row: String = (0..body.buffer.area.width)
            .map(|x| body.buffer[(x, 1)].symbol())
            .collect();
        assert!(first_description_row.contains("prompt line"));
        action(&mut app, Action::Details);
        let details = &app.inspector.overlay.as_ref().unwrap().text;
        assert!(details.contains(app.tasks[0].description.as_deref().unwrap()));
        for identity in [
            "observed-session",
            "observed-prompt-1",
            "observed-agent",
            "observed-tab",
            "/native/session.jsonl",
            "Native diagnostic",
        ] {
            assert!(details.contains(identity));
        }
        assert!(details.contains("Agent: Architecture (Astra) (observed-agent)"));
        assert_eq!(app.tasks[0].native_source.as_ref().unwrap().agent_name, "Architecture");
        let copied = details.clone();
        key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.clipboard.paste().unwrap(), copied);
        action(&mut app, Action::Execution);
        assert!(
            app.inspector
                .overlay
                .as_ref()
                .unwrap()
                .text
                .contains(app.tasks[0].execution_output.as_deref().unwrap())
        );
        assert_eq!(app.tasks[0].status, Status::Doing);
        assert!(app.queue.active_task_ids.is_empty());
    }

    #[test]
    fn steering_inspector_retains_verbatim_body_parent_identity_and_read_only_selection() {
        let (mut app, _) = super::super::tests::app(false);
        app.form = None;
        let mut task = super::super::tests::observed_task(7);
        task.description = Some(
            "  Keep this spacing, punctuation · and Unicode 界.\n\nFinal steering line.\tEND"
                .into(),
        );
        let source = task.native_source.as_mut().unwrap();
        source.steering = true;
        source.parent_prompt_id = Some("parent-prompt-7".into());
        let id = task.id;
        app.tasks = vec![task];
        app.select_task_in_view(id, DashboardView::Kanban);
        let body = details_body(&app, &app.tasks[0], 180, 8);
        let rendered = (0..body.buffer.area.height)
            .map(|y| {
                (0..body.buffer.area.width)
                    .map(|x| body.buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Input kind"));
        assert!(rendered.contains("Steering"));
        assert!(rendered.contains("Parent prompt ID"));
        assert!(rendered.contains("parent-prompt-7"));
        action(&mut app, Action::Details);
        let details = &app.inspector.overlay.as_ref().unwrap().text;
        assert!(details.contains(app.tasks[0].description.as_deref().unwrap()));
        assert!(details.contains("Input kind: Steering"));
        assert!(details.contains("Parent prompt ID: parent-prompt-7"));
        assert!(details.contains("observed-prompt-7"));
        assert!(details.contains(&id.to_string()));
        app.inspector.overlay = None;
        action(&mut app, Action::Edit);
        assert!(app.form.is_none());
        assert_eq!(app.selected_task().unwrap().id, id);
        assert!(app.queue.active_task_ids.is_empty());
    }
    #[test]
    fn inspector_preserves_preferred_height_through_window_bounds_and_content_changes() {
        let mut state = State::default();
        state.height(50, 7);
        state.resize(18);
        assert_eq!(state.height(50, 7), 18);
        assert_eq!(state.height(20, 7), 7);
        assert_eq!(state.height(0, 7), 0);
        state.show_details();
        state.reset_content();
        assert_eq!(state.height(50, 7), 18);
        state.tab = Tab::Activity;
        assert_eq!(state.height(50, 7), 18);
        state.resize(200);
        assert_eq!(state.height(50, 7), 37);
        assert_eq!(state.height(10, 7), 0);
        assert_eq!(state.height(50, 7), 37);
        state.height(0, 7);
        state.resize(0);
        assert_eq!(state.height(0, 7), 0);
    }
    #[test]
    fn footer_quick_actions_have_separate_hits_and_only_the_focused_one_lights_up() {
        use ratatui::{Terminal, backend::TestBackend};
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        app.inspector.focus_control(Action::Screenshot(1));
        let mut terminal = Terminal::new(TestBackend::new(100, 1)).unwrap();
        let mut geometry = view::Geometry::default();
        terminal.draw(|frame| footer(frame, &mut app, frame.area(), &mut geometry)).unwrap();
        let bounds = |action| geometry.hits.iter().find(|hit| matches!(&hit.target, Target::Dock(a) if *a == action)).unwrap().rect;
        let focused = bounds(Action::Screenshot(1));
        let next = bounds(Action::Screenshot(2));
        assert!(focused.intersection(next).is_empty());
        assert!(bounds(Action::Help).intersection(next).is_empty());
        assert_eq!(terminal.backend().buffer()[(focused.x, focused.y)].bg, super::super::menu::FOCUSED_FILL);
        assert_ne!(terminal.backend().buffer()[(next.x, next.y)].bg, super::super::menu::FOCUSED_FILL);
        assert!(key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)));
        assert_eq!(app.inspector.focused_control(), Some(&Action::Screenshot(2)));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn compact_dock_focus_reaches_context_without_activating_neighbor_tabs() {
        use ratatui::{Terminal, backend::TestBackend};
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        let mut terminal = Terminal::new(TestBackend::new(37, 9)).unwrap();
        let mut geometry = view::Geometry::default();
        terminal.draw(|frame| draw(frame, &mut app, frame.area(), &mut geometry)).unwrap();
        app.geometry = geometry;
        let press = |app: &mut App, code| assert!(key(app, KeyEvent::new(code, KeyModifiers::NONE)));
        press(&mut app, KeyCode::F(4));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.inspector.focused_control(), Some(&Action::Tab(Tab::Connections)));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.inspector.focused_control(), Some(&Action::Tab(Tab::Context)));
        assert_eq!(app.inspector.tab, Tab::Details);
        assert!(!app.roster.active);
        press(&mut app, KeyCode::Enter);
        assert!(app.roster.active);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn context_dock_and_task_details_follow_current_workspace_membership() {
        use ratatui::{Terminal, backend::TestBackend};
        let (mut app, _requests) = super::super::tests::app(false);
        app.form = None;
        let space = &app.hierarchy.workspaces[0];
        let binding = &mut app.projects[0].workspace_binding;
        binding.endpoint = Some(space.endpoint.clone());
        binding.server_incarnation = Some(space.server_incarnation.clone());
        binding.durable_id = Some(Uuid::from_u128(501));
        app.hierarchy.agents[0].occupancy_id = Some(Uuid::from_u128(503));
        app.hierarchy.agents[0].context_eligible = true;
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        let dock = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
            let mut geometry = view::Geometry::default();
            terminal.draw(|frame| draw(frame, app, frame.area(), &mut geometry)).unwrap();
            app.geometry = geometry;
            app.geometry.hits.iter().find_map(|hit|
                matches!(hit.target, Target::Dock(Action::Tab(Tab::Context))).then_some(hit.rect))
        };
        let rect = dock(&mut app, &mut terminal).unwrap();
        app.hierarchy.agents[0].context_eligible = false;
        app.roster.hierarchy_received(true);
        // The stale on-screen button must not dispatch against the previous inventory.
        mouse(&mut app, MouseEvent { kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x, row: rect.y, modifiers: KeyModifiers::NONE });
        assert!(!app.roster.active);
        assert!(dock(&mut app, &mut terminal).is_none());
        assert!(terminal.backend().buffer().content.iter().any(|cell|
            cell.symbol() == "▤" && cell.fg == view::PLACEHOLDER));
        assert!(key(&mut app, KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT)));
        assert!(!app.roster.active);

        action(&mut app, Action::Details);
        let task = app.selected_task().unwrap().clone();
        assert_eq!(app.inspector.overlay.as_ref().unwrap().context_task, Some(task.id));
        let mut geometry = view::Geometry::default();
        terminal.draw(|frame| draw_overlay(frame, &mut app, &mut geometry)).unwrap();
        assert!(!geometry.hits.iter().any(|hit| matches!(hit.target, Target::Dock(Action::OverlayContext))));
        let label = terminal.backend().buffer().content.windows("C Context".len())
            .find(|cells| cells.iter().zip("C Context".chars()).all(|(cell, ch)| cell.symbol().starts_with(ch)))
            .expect("disabled Task Details Context is still visible");
        assert!(label.iter().filter(|c| c.symbol() != " ").all(|c| c.fg == view::PLACEHOLDER));
        assert!(key(&mut app, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)));
        action(&mut app, Action::OverlayContext);
        assert!(!app.roster.active);

        // Adding a different enrolled occupant unblocks the pinned task even while its
        // overlay is open. Removing that row again does not inherit its membership.
        let mut enrolled = app.hierarchy.agents[0].clone();
        enrolled.id = "enrolled".into();
        enrolled.occupancy_id = Some(Uuid::from_u128(504));
        enrolled.context_eligible = true;
        app.hierarchy.agents.push(enrolled);
        app.roster.hierarchy_received(true);
        assert!(key(&mut app, KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SHIFT)));
        assert!(app.roster.active);
        app.hierarchy.agents.pop();

        let mut other = app.projects[0].clone();
        other.id = Uuid::from_u128(505);
        other.workspace_binding.workspace_id = Some("history-only".into());
        other.workspace_binding.durable_id = Some(Uuid::from_u128(506));
        let mut empty_space = app.hierarchy.workspaces[0].clone();
        empty_space.id = "history-only".into();
        app.hierarchy.workspaces.push(empty_space);
        app.projects.push(other);
        for (project_index, enabled) in [(1, true), (0, false)] {
            app.select_project(project_index);
            let mut historical = task.clone();
            historical.project_id = app.project_id.unwrap();
            app.tasks.push(historical);
            app.reveal_task(task.id);
            assert_eq!(dock(&mut app, &mut terminal).is_some(), enabled);
            assert!(key(&mut app, KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT)));
            assert_eq!(app.roster.active, enabled);
        }
    }

    #[test]
    fn task_details_context_button_requires_enter_and_uses_the_pinned_task() {
        use ratatui::{Terminal, backend::TestBackend};
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        action(&mut app, Action::Details);
        let overlay = app.inspector.overlay.as_ref().unwrap();
        let task = app.selected_task().unwrap().id;
        assert_eq!(overlay.context_task, Some(task));
        assert!(matches!(requests.try_recv(), Ok(super::super::Work::GoalAttempts(request, id))
            if id == task && Some(request) == overlay.goal_request.map(|(expected, _)| expected)));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut geometry = view::Geometry::default();
        terminal.draw(|frame| draw_overlay(frame, &mut app, &mut geometry)).unwrap();
        app.geometry = geometry;
        assert!(key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
        assert!(app.inspector.overlay.as_ref().unwrap().context_focused);
        assert!(!app.roster.active);
        assert!(key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(app.roster.active);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn short_filter_menu_reveals_selected_row_and_ignores_sideways_arrows() {
        use ratatui::{Terminal, backend::TestBackend};
        let (mut app, _) = super::super::tests::app(false);
        app.form = None;
        action(&mut app, Action::Filter);
        let mut terminal = Terminal::new(TestBackend::new(30, 4)).unwrap();
        let mut geometry = view::Geometry::default();
        terminal.draw(|frame| draw_overlay(frame, &mut app, &mut geometry)).unwrap();
        let press = |app: &mut App, code| assert!(key(app, KeyEvent::new(code, KeyModifiers::NONE)));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.inspector.menu.as_ref().unwrap().selected, 0);
        for _ in 1..EventFilter::ALL.len() { press(&mut app, KeyCode::Down); }
        terminal.draw(|frame| draw_overlay(frame, &mut app, &mut geometry)).unwrap();
        assert!(geometry.hits.iter().any(|hit| matches!(hit.target, Target::Dock(Action::SetFilter(EventFilter::Routing)))));
        press(&mut app, KeyCode::Left);
        assert_eq!(app.inspector.filter, EventFilter::All);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.inspector.filter, EventFilter::Routing);
        assert!(app.inspector.menu.is_none());
    }

    #[test]
    fn changing_task_or_project_discards_stale_links_and_title_but_not_size() {
        let mut state = State::default();
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        state.bind(Some(a), Some(a));
        state.focus_control(Action::Link(a));
        state.open("Title", None, "Old title".into());
        state.height(50, 7);
        state.resize(15);
        assert!(state.bind(Some(b), Some(a)));
        assert!(state.focused_control().is_none());
        assert!(!state.modal());
        assert_eq!(state.height(50, 7), 15);
        state.focus_control(Action::Link(a));
        assert!(state.bind(Some(b), None));
        assert!(state.focused_control().is_none());
        assert_eq!(state.height(50, 7), 15);
    }
}
