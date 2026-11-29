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
    Help,
    Todos,
    Screenshot(u8),
    Status,
    CopyId,
    Details,
    Execution,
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
    anchor: Action,
    options: Vec<(String, Action)>,
    selected: usize,
}
struct Overlay {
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
    links: Vec<Uuid>,
    selected_link: usize,
    follow_link: bool,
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
            links: vec![],
            selected_link: 0,
            follow_link: false,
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
    fn header_controls(&mut self, hits: &[view::Hit], area: Rect) {
        self.controls.clear();
        self.controls.extend(hits.iter().filter_map(|hit| {
            let Target::Dock(action) = &hit.target else {
                return None;
            };
            view::contains(area, hit.rect.x, hit.rect.y).then(|| (hit.rect, action.clone()))
        }));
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
        self.links.clear();
        self.selected_link = 0;
        self.follow_link = false;
        self.focused = false;
        self.drag.cancel();
        self.overlay = None;
        self.hovered_tab = None;
        self.tab_areas.clear();
        self.hovered_control = None;
        self.menu = None;
    }
    fn bind(&mut self, project: Option<Uuid>, task: Option<Uuid>) -> bool {
        if self.task == task && self.project == project {
            return false;
        }
        self.task = task;
        self.project = project;
        self.links.clear();
        self.selected_link = 0;
        self.follow_link = false;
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
            title,
            icon,
            text,
            scroll: 0,
            rows_above_center: 1,
        });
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
    format!(
        "Node {}",
        reference["node_id"].as_str().unwrap_or("unavailable")
    )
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
            NativeTaskActivity::Offline if super::failed_native_observation(task) => "offline",
            NativeTaskActivity::Offline => "offline · outcome unknown",
            NativeTaskActivity::Archived => "archived · non-executable",
        })
}

fn native_status(task: &Task) -> Option<&'static str> {
    if super::failed_native_observation(task) {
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
    if super::failed_native_observation(task) {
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
            title: "Herdr observation diagnostic".into(),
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
                "Retained execution output"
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
                title: "Retained routing decision".into(),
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
        "PREREQUISITES · No current admission blockers\n".to_owned()
    } else {
        format!(
            "BLOCKED · Waiting for {} prerequisite(s), not a failure\n",
            task.blocked_by.len()
        )
    };
    text.push_str("All prerequisites must be Done. [] means no explicit prerequisites. Manual Doing cannot bypass.\n");
    for id in &task.prerequisite_ids {
        let state = if task.blocked_by.contains(id) {
            "UNRESOLVED"
        } else {
            "No current admission blocker"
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
        14
    };
    let value_width = metadata_width.saturating_sub(label_width);
    let row_gap = u16::from(wide && height >= 10);
    let mut fields = vec![
        (
            "◇  Model",
            Line::raw(task.model.as_deref().unwrap_or("Not selected")),
            false,
        ),
        ("▱  Workspace", workspace, false),
        (
            "Trigger mode",
            Line::raw(if task.native_source.is_some() {
                "fifo · native observation; non-executable"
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
    ];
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
        app.inspector.links.clear();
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
    app.inspector.links.clear();
    let mut selected_rect = None;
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
                let selected = app.inspector.links.len() == app.inspector.selected_link;
                app.inspector.links.push(id);
                if selected {
                    selected_rect = Some(rect);
                }
                control(
                    &mut body.buffer,
                    &mut body.hits,
                    app,
                    text,
                    &label,
                    Action::Link(id),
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
    app.inspector.selected_link = app
        .inspector
        .selected_link
        .min(app.inspector.links.len().saturating_sub(1));
    if app.inspector.follow_link {
        if let Some(rect) = selected_rect {
            if rect.y < app.detail_scroll {
                app.detail_scroll = rect.y;
            } else if rect.bottom() > app.detail_scroll.saturating_add(height) {
                app.detail_scroll = rect.bottom().saturating_sub(height).min(rect.y);
            }
        }
        app.inspector.follow_link = false;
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
        "No retained activity records for this task."
    } else {
        "No retained events match this filter."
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
        Action::Execution,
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
        let full = [
            Tab::Details.label(),
            full_connection.as_str(),
            Tab::Context.label(),
            Tab::Activity.label(),
        ];
        let short = ["≡ Det", short_connection.as_str(), "▤ Ctx", "◷ Act"];
        let icons = ["≡", "↔", "▤", "◷"];
        let gap = 1;
        let preferred_padding = if boxed { 4 } else { 2 };
        let fits = |labels: &[&str; 4], padding: u16| {
            labels.iter().map(|label| label.width()).sum::<usize>()
                + usize::from(padding) * 4
                + usize::from(gap) * 3
                <= usize::from(tabs_right.saturating_sub(inner.x))
        };
        let labels = if fits(&full, preferred_padding) {
            full
        } else if fits(&short, preferred_padding) {
            short
        } else {
            icons
        };
        let padding = if fits(&labels, preferred_padding) {
            preferred_padding
        } else if boxed {
            2
        } else {
            0
        };
        let mut x = inner.x;
        for (index, (tab, label)) in Tab::ALL.into_iter().zip(labels).enumerate() {
            if index > 0 {
                let separator = Rect::new(
                    x,
                    tab_y + tab_height / 2,
                    gap.min(tabs_right.saturating_sub(x)),
                    1,
                );
                frame.render_widget(
                    Clear,
                    Rect::new(separator.x, tab_y, separator.width, tab_height),
                );
                frame.render_widget(
                    Paragraph::new("|")
                        .style(view::normal().fg(Color::DarkGray))
                        .alignment(ratatui::layout::Alignment::Center),
                    separator,
                );
                x = separator.right();
            }
            let width = (label.width() as u16 + padding).min(tabs_right.saturating_sub(x));
            let rect = Rect::new(x, tab_y, width, tab_height);
            let enabled = tab != Tab::Context;
            if enabled && !rect.is_empty() {
                app.inspector.tab_areas.push((rect, tab));
            }
            view::segmented_button(
                frame,
                &mut app.inspector.scene,
                app.started.elapsed().as_millis(),
                geometry,
                view::Segment {
                    rect,
                    label,
                    target: Target::Dock(Action::Tab(tab)),
                    icon: None,
                    hovered: app.inspector.hovered_tab == Some(tab),
                    state: super::menu::ButtonState::new(
                        app.inspector.focused_control == Some(Action::Tab(tab)),
                        app.inspector.tab == tab,
                    ),
                    available: enabled,
                    rounded_left: true,
                    rounded_right: true,
                },
            );
            x = rect.right();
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
    app.inspector.header_controls(&geometry.hits, area);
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
                &[],
            );
        }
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
                    view::normal().fg(if super::failed_native_observation(task) {
                        view::RED
                    } else {
                        status_color(task.status)
                    }),
                ),
            ])),
            Rect::new(heading.x, heading_y, text_width, 1),
        );
        geometry.hits.push(view::Hit::plain(
            Rect::new(heading.x, heading_y, text_width, 1),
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
    app.inspector.header_controls(&geometry.hits, area);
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
    app.inspector
        .controls
        .extend(content.hits.iter().filter_map(|hit| {
            let Target::Dock(action) = &hit.target else {
                return None;
            };
            Some((
                Rect::new(
                    body.x.saturating_add(hit.rect.x),
                    body.y.saturating_add(hit.rect.y),
                    hit.rect.width,
                    hit.rect.height,
                ),
                action.clone(),
            ))
        }));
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
                app.inspector.open("Task details · Esc closes", None, text);
            }
        }
        Action::Execution => {
            if let Some(task) = app.selected_task() {
                let mut text = native_details(task).unwrap_or_else(|| format!("Execution: {}", task.execution_state.as_str()));
                if task.native_source.is_none() && app.queue.active_task_ids.len() == 1 && app.queue.active_task_ids.contains(&task.id)
                    && let Some(status) = &app.queue.ask_user_status
                {
                    text.push_str(&format!("\n\n{status}"));
                }
                let events = activity(app, task);
                if events.is_empty() {
                    text.push_str("\n\nNo retained activity records for this task.");
                }
                for event in events {
                    text.push_str(&format!("\n\n{}\n{}", event.title, event.text));
                }
                app.inspector.open("Retained activity · Esc closes", None, text);
            }
        }
        Action::Event(index) => {
            if let Some(event) = app.selected_task().and_then(|task| activity(app, task).into_iter().nth(index)) {
                let text = format!("{}\n\n{}", event.title, event.text);
                app.inspector.open("Retained event · Esc closes", None, text);
            }
        }
        Action::ToggleDirection(outgoing) => {
            if outgoing {
                app.inspector.outgoing_collapsed = !app.inspector.outgoing_collapsed;
            } else {
                app.inspector.incoming_collapsed = !app.inspector.incoming_collapsed;
            }
            app.inspector.focused = true;
            app.inspector.selected_link = 0;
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
            app.inspector.menu = Some(Menu { anchor: Action::Overflow(id, linked), options, selected: 0 });
        }
        Action::InspectConnection(id) => {
            if let Some(record) = app.connections.connections.iter().find(|record| record["id"].as_str() == Some(id.as_str())) {
                let text = serde_json::to_string_pretty(record).unwrap_or_else(|_| record.to_string());
                app.inspector.open("Saved connection · read-only · Esc closes", None, text);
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
                if app.selected_task().is_some_and(|task| task.native_source.is_some()) {
                    app.explain_native_read_only();
                } else {
                    app.message = "Context is unavailable in the native interface.".into();
                }
                return;
            }
            app.inspector.tab = tab;
            app.inspector.focused = true;
            app.inspector.focused_control = Some(Action::Tab(tab));
            app.detail_scroll = 0;
            app.inspector.selected_link = 0;
        }
        Action::Resize => {}
        Action::Edit => {
            if app.selected_task().is_some() {
                app.dispatch_toolbar(ToolbarHover::Edit);
            }
        }
        Action::Link(id) => {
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
                app.inspector.open("Task title · Esc closes", None, text);
            }
        }
        Action::Help => app
            .inspector
            .open("Keyboard shortcuts · Esc closes", Some(super::graphics::IconKind::Keyboard), format!("SELECTORS\nShift+Left/Right or < / > adjusts the focused selector; plain arrows focus, Enter activates.\nName/HEX keep shifted text selection. Bottom controls show the applicable keys.\n\n{HELP}\n\nTODOS\nT / F9 opens canonical Todos for all tasks and observed project sources.\nTab changes Sources/Lists/Inspector/Draft/History/Outcomes; Enter selects a source/list.\nSources: O observe, E edit binding, U unbind. Other panes: E edits native operation JSON.\nF2 refreshes; F5 explicitly accepts latest identity/revision; Ctrl+S sends guarded intent.\nH history; N next page; PgUp/PgDn scroll full text. Esc closes retaining drafts.\nCtrl+Y in a draft, or Y outside it, replays the exact pending/uncertain operation UUID and guards.\nChecklist CLOSED includes abandoned items and never completes execution.\n\nINSPECTOR CONTROLS\nFocused Details: Enter opens full description and configuration; I copies the full task ID.\nFocused Activity: F opens the event filter; O opens all retained diagnostics and output.\nClick Incoming/Outgoing headings to collapse; ⋮ opens connection edit/navigation actions.\nClick an activity record to read its complete retained content.\nDropdowns: Up/Down selects; Enter activates; Esc or click outside dismisses.")),
        Action::Status => {
            let mut text = status(app);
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
            text.push_str(&format!(
                "\n\nPlayback requested: {} · quota hold: {}",
                app.queue.playing, app.queue.usage.paused
            ));
            if let Some(operation_id) = app.queue.maintenance.operation_id {
                text.push_str(&format!(
                    "\n\nAdmission-only maintenance: {operation_id}\nCurrent work can finish; queued work waits. Play records desired intent and cannot bypass the hold. New workflow start/resume/step requires maintenance release. Only the owning operation may release it; release does not fabricate Play or retry failed tasks. Ordinary Pause still pauses active turns at model/tool boundaries."
                ));
            }
            app.inspector.open("Application status · Esc closes", None, text);
        }
    }
}

pub(super) fn key(app: &mut App, key: KeyEvent) -> bool {
    if let Some(menu) = app.inspector.menu.as_mut() {
        match key.code {
            KeyCode::Esc => app.inspector.menu = None,
            KeyCode::Up | KeyCode::Left | KeyCode::BackTab => {
                menu.selected = menu.selected.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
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
        match key.code {
            KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.message = match app.clipboard.copy(&overlay.text) {
                    Ok(()) => "Inspector text copied.".into(),
                    Err(error) => error,
                };
            }
            KeyCode::Esc | KeyCode::F(1) => app.inspector.overlay = None,
            KeyCode::Up => overlay.scroll = overlay.scroll.saturating_sub(1),
            KeyCode::Down => overlay.scroll = overlay.scroll.saturating_add(1),
            KeyCode::PageUp => overlay.scroll = overlay.scroll.saturating_sub(10),
            KeyCode::PageDown => overlay.scroll = overlay.scroll.saturating_add(10),
            KeyCode::Home => overlay.scroll = 0,
            _ => {}
        }
        return true;
    }
    if key.code == KeyCode::F(1) || key.code == KeyCode::Char('?') {
        action(app, Action::Help);
        return true;
    }
    if app.workflow.active {
        if key.modifiers.contains(KeyModifiers::ALT) {
            match key.code {
                KeyCode::Char('s' | 'S') => {
                    action(app, Action::Status);
                    return true;
                }
                _ => {}
            }
        }
        return false;
    }
    if key.code == KeyCode::F(4) {
        app.inspector.focused = !app.inspector.focused;
        return true;
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        match key.code {
            KeyCode::Char('1' | '2' | '4') => {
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
            let (rect, action) = &app.inspector.controls[index];
            app.inspector.focused_control = Some(action.clone());
            if rect.y >= app.inspector.body.y {
                let top = rect.y - app.inspector.body.y;
                let bottom = top.saturating_add(rect.height.min(app.inspector.body.height));
                if top < app.detail_scroll {
                    app.detail_scroll = top;
                } else if bottom > app.detail_scroll.saturating_add(app.inspector.body.height) {
                    app.detail_scroll = bottom.saturating_sub(app.inspector.body.height);
                }
            }
        }
        return true;
    }
    if key.code == KeyCode::Enter
        && let Some(selected) = app.inspector.focused_control.clone()
    {
        action(app, selected);
        return true;
    }
    match key.code {
        KeyCode::Left | KeyCode::BackTab => action(app, Action::Tab(app.inspector.tab.next(false))),
        KeyCode::Right | KeyCode::Tab => action(app, Action::Tab(app.inspector.tab.next(true))),
        KeyCode::Char('t' | 'T') => action(app, Action::Title),
        KeyCode::Char('i' | 'I') => action(app, Action::CopyId),
        KeyCode::Char('f' | 'F') if app.inspector.tab == Tab::Activity => {
            action(app, Action::Filter)
        }
        KeyCode::Char('o' | 'O') if app.inspector.tab == Tab::Activity => {
            action(app, Action::Execution)
        }
        KeyCode::Enter if app.inspector.tab == Tab::Details => action(app, Action::Details),
        KeyCode::Enter if app.inspector.tab == Tab::Connections => {
            if let Some(id) = app
                .inspector
                .links
                .get(app.inspector.selected_link)
                .copied()
            {
                action(app, Action::Link(id));
            }
        }
        KeyCode::Down | KeyCode::Up if app.inspector.tab == Tab::Connections => {
            let down = key.code == KeyCode::Down;
            app.inspector.selected_link = if down {
                app.inspector
                    .selected_link
                    .saturating_add(1)
                    .min(app.inspector.links.len().saturating_sub(1))
            } else {
                app.inspector.selected_link.saturating_sub(1)
            };
            app.inspector.follow_link = true;
        }
        KeyCode::Down => app.detail_scroll = app.detail_scroll.saturating_add(1),
        KeyCode::Up => app.detail_scroll = app.detail_scroll.saturating_sub(1),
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
                if let Some((Target::Dock(Action::Help), _)) =
                    app.geometry.target(mouse.column, mouse.row)
                {
                    app.inspector.overlay = None;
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
        for (index, (label, action)) in menu.options.iter().enumerate().take(inner.height as usize)
        {
            let row = Rect::new(inner.x, inner.y + index as u16, inner.width, 1);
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
        return;
    }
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
    let hint = "↑↓ / PageUp/PageDown scroll · Ctrl+C copy · Esc close";
    let hint_rows = super::keycaps::hint_rows(hint, inner.width).min(inner.height);
    let body = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(hint_rows),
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
    if hint_rows > 0 {
        let hint_rect = Rect::new(
            inner.x,
            inner.bottom().saturating_sub(hint_rows),
            inner.width,
            hint_rows,
        );
        if app.popup_scene.enabled {
            super::keycaps::draw_scene_hint(frame, &mut app.popup_scene, hint_rect, hint);
        } else {
            super::keycaps::draw_hint(frame, hint_rect, hint);
        }
        geometry
            .hits
            .push(view::Hit::plain(hint_rect, Target::Dock(Action::Help)));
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
            "Source: {} · column {} / border x {} / row {}\nTarget: {} · column {} / border x {} / row {}\nConnection: {}\n{} endpoints overlap here; repeated click or F6 / arrows cycles distinct pairs. Alt+S shows these details.",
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
            "Maintenance · current work can finish; queued work waits · Play intent {} (not a bypass)",
            if app.queue.playing { "on" } else { "off" }
        );
    }
    if !app.message.is_empty() && app.message != "Ready" && app.message != "Playing" {
        return app.message.clone();
    }
    if app.queue.usage.paused {
        return if app.queue.playing {
            "Usage held · armed for automatic resume"
        } else {
            "Usage held · playback paused"
        }
        .into();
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
        return "Awaiting human · execution paused".into();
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
                    ("Enter", "Activate"),
                    ("↓", "Toolbar"),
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
    let mut todos_hit = None;
    let mut screenshot_hits = Vec::new();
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
        if *key == "T" {
            todos_hit = Some(Rect::new(
                hint_x,
                middle.y,
                width.min(middle.right().saturating_sub(hint_x)),
                1,
            ));
        }
        if let Some(action) = match *key {
            "Alt+Shift+Z" | "Alt⇧Z" => Some(0),
            "Alt+Shift+X" | "Alt⇧X" => Some(1),
            "Alt+Shift+C" | "Alt⇧C" => Some(2),
            _ => None,
        } {
            screenshot_hits.push((
                action,
                Rect::new(
                    hint_x,
                    middle.y,
                    width.min(middle.right().saturating_sub(hint_x)),
                    1,
                ),
            ));
        }
        hint_x = hint_x.saturating_add(width);
    }
    frame.render_widget(
        Paragraph::new(view::clipped_text(&right_label, right.width as usize))
            .alignment(ratatui::layout::Alignment::Right),
        right,
    );
    geometry
        .hits
        .push(view::Hit::plain(middle, Target::Dock(Action::Help)));
    if let Some(rect) = todos_hit {
        geometry
            .hits
            .push(view::Hit::plain(rect, Target::Dock(Action::Todos)));
    }
    for (action, rect) in screenshot_hits {
        geometry.hits.push(view::Hit::plain(
            rect,
            Target::Dock(Action::Screenshot(action)),
        ));
    }
}

const HELP: &str = concat!(
    "CLEAN-UP\nShift+U Clean-up: delete all Done tasks in the active project, across owners. Herdr history is unchanged.\n\n",
    "SCREENSHOTS\nAlt+Shift+Z Take Screenshot: native-resolution full-screen PNG into Screenshots/Armed.\nAlt+Shift+X Prompt Agent with Screenshots: image-only native input to the main-header owner, then archive that batch.\nAlt+Shift+C Clear Screenshots: move all Armed PNGs to Screenshots/Archived without sending or deleting.\nHyprland Lua registers and verifies these keys globally while the launcher-owned Foot dashboard runs, delivering Take/Prompt/Clear directly to that dashboard's private action socket without key synthesis or foreground changes. Startup waits up to five seconds off the render thread for that window to map. Registration failures are logged to the dashboard journal. Existing Alt+Shift bindings disable global registration; local TUI shortcuts remain available.\nPlain F10 retains checklist disclosure.\nRequires grim/Wayland for capture and this Screenshots connector in the selected OMP root.\nRejected input stays Armed; unconfirmed prompts are never retried automatically.\n\n",
    "BOARD\nN New task · A Agents · E Edit task/connection · D Duplicate · Del Delete\nC / F8 Pick connection endpoints · Enter selects · Esc cancels\nSpace Project Play/Pause · R Refresh · V Kanban/Graph · Q / Esc Quit\nB / Shift+B or ‹ / › selects a managed agent or observed native identity\nSelecting an owner filters Kanban tasks and counters and centers its Graph lane\nGraph retains every project lane; selecting any task follows its owner\nNew managed tasks default to the selected managed agent and its exact model\nNative or unowned selections require explicitly choosing a named New Task owner\nThe initial owner stays first; remaining choices follow lane order\nShared model agent is not selectable; empty rosters require creating an agent\nExisting model-owned edits preserve ownership unless explicitly reassigned\nDuplicate preserves ownership; deleted owners reconcile without retargeting stale drafts\nTask numbers, IDs and persisted order do not change with selection\nB or selector arrows can change owners while picking a Connection destination\nFollowing a linked endpoint selects that exact task and its owner without execution\nConditional Connection sources remain routing barriers until resolved\nArrows / Tab / Shift+Tab select tasks or columns · Up at top enters toolbar\nPgUp/PgDn scroll inspector · Graph wheel zooms (50–300%) · blank drag pans · 0 resets\nG or the Lucide control beneath zoom switches Top to bottom / Left to right\nEach agent has an independent ordered lane; implicit arrows never cross owners\nLane labels show agent name and exact model; exterior tint continues beyond content\nCards, checklists, loops and explicit saved connections retain their behavior\nDrag managed cards/order arrows to reorder; native positions stay fixed\nNative cards and display-order arrows are read-only, not execution dependencies\nF3 Workflow scope · F6 Select/cycle saved connection · Enter edits selected route\nF7 Node/Routing inspector · J Review decision · Y Retry · X Cancel decision\n[ / ] Decision history · H Routing history · Alt+S Full application status\nHover usage bars/reset timers for provider, quota window and reset details\n\nPLAYBACK\nPlay/Pause is project-wide; selecting an agent never plays it\nAgent Pause holds only that owner in parallel mode; project Pause holds all new admission\nThe Linux backend best-effort inhibits idle lock/sleep while ordinary playback,\nunpaused workflow or orchestration/routing work remains active across any project\nQuota waits retain the inhibitor; Active/AFK and dashboard visibility do not affect it\nClosing the dashboard does not release it; pause/completion/failure/closure releases\nonly when no other project requests playback. Shutdown releases all owned handles\nUnavailable D-Bus logs diagnostics without altering playback; no forced unlock or timeout changes\n\nHUMAN TASKS & DECISIONS\nDecisions / Alt+D reopens pending human tasks, dialogues and routing decisions\nLater / Esc closes without resolving; execution remains paused\nDone completes a human task; dialogue text answers only the current prompt\nRouting choices show destinations and require explicit confirmation\n\nINSPECTOR\nF4 Focus inspector/board · Alt+1 Details · Alt+2 Connections · Alt+4 Activity\nFocused: Left/Right or Tab changes enabled tab · Up/Down scrolls or selects links\nEnter follows a link · T shows full title/ID · Home/End first/last · Esc returns\nAlt+Up/Down resize; or drag the centered grip on the top divider\nWhen the divider is focused, Up/Down resize; Left/Right move focus\nContext is unavailable in the native interface\nClick task heading for full title; status for full diagnostics\n\nPROJECTS\nShift+Left/Right Switch project · Alt+N New · Alt+R Rename\nAlt+Delete Delete with confirmation · Alt+H Imported history\nCtrl+S Save project · Ctrl+O Load project · Esc cancels picker",
    "\n\nAGENTS & LIMITS\nA opens roster · N New · E Edit · Space Agent Play/Pause\nD/Delete immediately removes the selected agent, including its active work; task and session history remain\nNew is disabled at capacity; backend rejects creation atomically; raise limit to add agents\nCapacity cannot be reduced below the existing roster count\n↑↓←→ moves focus; Enter activates arrows or buttons\nName, color and model are editable; HEX requires lowercase #rrggbb\nColor ‹ / › or Alt+Left/Right cycles the shared pastel palette\nNamed same-model identities retain independent conversations",
    "\n\nFORMS\nOne scrollable body; fixed header and footer remain reachable on resize\n↑↓←→ Focus · Enter Activate · Tab / Shift+Tab Fields · Ctrl+S Save · Esc Cancel\nCtrl+C Copy selection · Ctrl+V Paste · mouse Select/text · wheel Scroll\nDefault / Agentic Loop / Prompt User to Complete Task / Ask User preserve draft fields\n? / F1 opens this help. Existing playback, routing and validation semantics remain authoritative.",
    "\n\nMULTILINE EDITORS\nDrag a field's centered bottom-border grip down to expand or up to shrink.\nAlt+Up/Down in a field, or Up/Down on its focused grip, resizes one row at a time.\nCtrl+E maximizes/retracts without changing text, cursor, selection or validation.\nDescriptions, prompts, checklist content/instructions, routing criteria, reconciliation evidence, JSON drafts and read-only Information boxes share this presentation control.\nSingle-line Title, name, path and scalar fields have no grips. Disabled fields stay disabled.\nPreferred heights survive polls and temporary window shrinkage; rendering stays inside the footer-safe body. Retracting a task or Connection field restores its previous body viewport.\nThe centered inspector top-border grip and Alt+Up/Down continue to resize the whole inspector without changing board selection."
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
    fn changing_task_or_project_discards_stale_links_and_title_but_not_size() {
        let mut state = State::default();
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        state.bind(Some(a), Some(a));
        state.links.push(a);
        state.open("Title", None, "Old title".into());
        state.height(50, 7);
        state.resize(15);
        assert!(state.bind(Some(b), Some(a)));
        assert!(state.links.is_empty());
        assert!(!state.modal());
        assert_eq!(state.height(50, 7), 15);
        state.links.push(a);
        assert!(state.bind(Some(b), None));
        assert!(state.links.is_empty());
        assert_eq!(state.height(50, 7), 15);
    }
}
