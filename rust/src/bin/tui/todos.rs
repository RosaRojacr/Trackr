use std::{collections::HashMap, sync::mpsc::Sender};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use herdr_trackr::types::Project;
use ratatui::{
    Frame,
    layout::Rect,
    text::Line,
    widgets::{Block, Paragraph, Wrap},
};
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    Clipboard,
    graphics::Scene,
    input::{Input, VisualLine},
    keycaps, menu, menu_layout,
    network::{Failure, Work},
    view,
};

const DRAFT_BYTES: usize = 1_048_576;

#[derive(Clone)]
pub enum Purpose {
    Sources,
    Bindings,
    Lists,
    History(String),
    Transitions(String),
    Mutation(Option<String>),
}

pub struct Request {
    pub project: Uuid,
    pub purpose: Purpose,
    pub method: Method,
    pub path: String,
    pub body: Option<Value>,
}

pub struct Response {
    pub project: Uuid,
    pub purpose: Purpose,
    pub result: Result<Value, Failure>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Pane {
    #[default]
    Sources,
    Lists,
    Inspect,
    Draft,
    History,
    Outcomes,
}

impl Pane {
    const ALL: [Self; 6] = [
        Self::Sources, Self::Lists, Self::Inspect, Self::Draft, Self::History, Self::Outcomes,
    ];
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Control {
    #[default]
    Pane,
    Pick,
    Editor,
    Resize,
    Observe,
    GrantEdit,
    Unbind,
    Edit,
    History,
    Next,
    Revision,
    Submit,
    Retry,
    Expand,
    Refresh,
    Close,
}

impl Control {
    // Editor and Resize are registered by the input renderer, not the action bar.
    const BAR: [Self; 14] = [
        Self::Pane, Self::Pick, Self::Observe, Self::GrantEdit, Self::Unbind,
        Self::Edit, Self::History, Self::Next, Self::Revision, Self::Submit,
        Self::Retry, Self::Expand, Self::Refresh, Self::Close,
    ];

    fn label(self, pane: Pane) -> &'static str {
        match self {
            Self::Pane => "< Pane >",
            Self::Pick if pane == Pane::Sources => "< Source >",
            Self::Pick => "< List >",
            Self::Observe => "O Observe",
            Self::GrantEdit => "E Grant edit",
            Self::Unbind => "U Unbind",
            Self::Edit => "E Edit",
            Self::History => "H History",
            Self::Next => "N Next",
            Self::Revision => "F5 Accept revision",
            Self::Submit => "Ctrl+S Submit",
            Self::Retry if pane == Pane::Draft => "Ctrl+Y Retry",
            Self::Retry => "Y Retry",
            Self::Expand => "Ctrl+E Size",
            Self::Refresh => "F2 Refresh",
            Self::Close => "Esc Close",
            Self::Editor | Self::Resize => unreachable!("input controls are not bar actions"),
        }
    }
}

struct Draft {
    operation: Input,
    guards: Value,
    submitted: Option<Value>,
    uncertain: bool,
    unresolved: bool,
    needs_rebase: bool,
}

#[derive(Default)]
struct ProjectRequests {
    pending: usize,
    writing: bool,
    mutation: Option<(String, Method, Value)>,
    uncertain: bool,
    feedback: String,
}

#[derive(Default)]
pub struct State {
    pub active: bool,
    project: Option<Uuid>,
    project_name: String,
    workspace_revision: u64,
    sources: Vec<Value>,
    bindings: Vec<Value>,
    lists: Vec<Value>,
    source_cursor: usize,
    list_cursor: usize,
    accepted_source: Option<String>,
    selected_list: Option<String>,
    task_context: Option<Uuid>,
    pane: Pane,
    focus: Control,
    editing: bool,
    controls: Vec<(Control, Rect)>,
    drafts: HashMap<String, Draft>,
    histories: HashMap<String, Value>,
    transitions: HashMap<String, Value>,
    requests: ProjectRequests,
    inactive_requests: HashMap<Uuid, ProjectRequests>,
    content: Input,
    wrapped: Vec<VisualLine>,
    wrapped_width: usize,
    editor_width: usize,
    dirty: bool,
    resize_hit: ratatui::layout::Rect,
    editor_area: ratatui::layout::Rect,
    editor_first: usize,
    scroll: usize,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("—")
}
fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}
fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|error| error.to_string())
}
fn guards(list: &Value) -> Value {
    json!({
        "expected_revision": list["native_revision"],
        "expected_source_instance_id": list["source_instance_id"],
        "expected_branch_id": list["branch_id"],
        "expected_generation_id": list["generation_id"],
    })
}

#[derive(Clone, PartialEq)]
enum ChecklistGeneration {
    Native(Uuid, Uuid, String, Option<String>),
    Observed(String, String, String),
    Preview(Vec<(Uuid, Vec<Uuid>)>),
}

struct Disclosure {
    generation: ChecklistGeneration,
    finished: bool,
    expanded: bool,
    scroll: usize,
}

/// Read-only board projection. Never changes task kind or creates queue work.
#[derive(Default)]
pub struct Projection {
    latest: HashMap<Uuid, herdr_trackr::todos::TodoList>,
    pub revision: u64,
    pub loaded: bool,
    pub error: Option<String>,
    pub focus: Option<(Uuid, usize, Option<usize>)>,
    disclosures: HashMap<Uuid, Disclosure>,
}

impl Projection {
    pub fn receive(&mut self, result: Result<herdr_trackr::todos::TodoLists, String>) {
        match result {
            Ok(response) => {
                let mut latest = HashMap::new();
                // Persisted creation order is oldest first. An absent latest
                // generation intentionally shadows the prior present generation.
                for list in response.lists {
                    if let Some(task) = list.task_id {
                        latest.insert(task, list);
                    }
                }
                if latest != self.latest {
                    self.latest = latest;
                    self.revision = self.revision.wrapping_add(1);
                }
                self.loaded = true;
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }

    pub fn list(&self, task: Uuid) -> Option<&herdr_trackr::todos::TodoList> {
        self.latest.get(&task)
    }

    pub fn checklist<'a>(&'a self, task: &'a herdr_trackr::types::Task) -> Option<Checklist<'a>> {
        if let Some(list) = self.list(task.id) {
            return list.present.then_some(Checklist::Native(list));
        }
        if let Some(todo) = task
            .native_source
            .as_ref()
            .and_then(|source| source.todo.as_ref())
        {
            return Some(Checklist::Observed(todo));
        }
        match &task.task_config {
            Some(herdr_trackr::types::TaskConfig::TodoList { phases }) => {
                Some(Checklist::Preview(phases))
            }
            _ => None,
        }
    }
    fn generation(
        task: &herdr_trackr::types::Task,
        checklist: Checklist<'_>,
    ) -> ChecklistGeneration {
        match checklist {
            Checklist::Native(list) => ChecklistGeneration::Native(
                list.id,
                list.source_instance_id,
                list.branch_id.clone(),
                list.generation_id.clone(),
            ),
            Checklist::Observed(todo) => {
                let source = task.native_source.as_ref().unwrap();
                ChecklistGeneration::Observed(
                    source.endpoint.clone(),
                    source.session_id.clone(),
                    todo.generation_id.clone(),
                )
            }
            Checklist::Preview(phases) => ChecklistGeneration::Preview(
                phases
                    .iter()
                    .map(|phase| (phase.id, phase.items.iter().map(|item| item.id).collect()))
                    .collect(),
            ),
        }
    }

    fn same_generation(
        generation: &ChecklistGeneration,
        task: &herdr_trackr::types::Task,
        checklist: Checklist<'_>,
    ) -> bool {
        match (generation, checklist) {
            (
                ChecklistGeneration::Native(id, source, branch, generation),
                Checklist::Native(list),
            ) => {
                *id == list.id
                    && *source == list.source_instance_id
                    && *branch == list.branch_id
                    && *generation == list.generation_id
            }
            (
                ChecklistGeneration::Observed(endpoint, session, generation),
                Checklist::Observed(todo),
            ) => {
                let source = task.native_source.as_ref().unwrap();
                *endpoint == source.endpoint
                    && *session == source.session_id
                    && *generation == todo.generation_id
            }
            (ChecklistGeneration::Preview(ids), Checklist::Preview(phases)) => {
                ids.len() == phases.len()
                    && ids.iter().zip(phases).all(|((id, items), phase)| {
                        *id == phase.id
                            && items.len() == phase.items.len()
                            && items
                                .iter()
                                .zip(&phase.items)
                                .all(|(id, item)| *id == item.id)
                    })
            }
            _ => false,
        }
    }

    fn finished(task: &herdr_trackr::types::Task, checklist: Checklist<'_>) -> bool {
        if (task.status == herdr_trackr::types::Status::Done
            && !super::failed_terminal_task(task))
            || task.execution_state == herdr_trackr::types::ExecutionState::Succeeded
        {
            return true;
        }
        let mut any = false;
        for phase in 0..checklist.len() {
            let phase = checklist.phase(phase);
            for item in 0..phase.len() {
                any = true;
                if phase.item(item).status != "completed" {
                    return false;
                }
            }
        }
        any
    }

    /// Reconcile only local presentation. Poll revisions do not identify a generation.
    pub fn reconcile(&mut self, tasks: &[herdr_trackr::types::Task]) {
        let mut disclosures = std::mem::take(&mut self.disclosures);
        let previous_len = disclosures.len();
        disclosures.retain(|id, choice| {
            tasks
                .iter()
                .find(|task| task.id == *id)
                .is_some_and(|task| {
                    self.checklist(task).is_some_and(|checklist| {
                        Self::same_generation(&choice.generation, task, checklist)
                            && choice.finished == Self::finished(task, checklist)
                    })
                })
        });
        if disclosures.len() != previous_len {
            self.revision = self.revision.wrapping_add(1);
        }
        self.disclosures = disclosures;
        if self.focus.is_some_and(|(id, phase, item)| {
            tasks.iter().find(|task| task.id == id).is_none_or(|task| {
                !self.expanded(task)
                    || self.checklist(task).is_none_or(|list| {
                        phase >= list.len()
                            || item.is_some_and(|index| index >= list.phase(phase).len())
                    })
            })
        }) {
            self.focus = None;
        }
    }

    pub fn expanded(&self, task: &herdr_trackr::types::Task) -> bool {
        let Some(checklist) = self.checklist(task) else {
            return false;
        };
        let finished = Self::finished(task, checklist);
        self.disclosures
            .get(&task.id)
            .filter(|choice| {
                choice.finished == finished
                    && Self::same_generation(&choice.generation, task, checklist)
            })
            .map_or(!finished, |choice| choice.expanded)
    }

    pub fn toggle(&mut self, task: &herdr_trackr::types::Task) {
        let Some(checklist) = self.checklist(task) else {
            return;
        };
        let finished = Self::finished(task, checklist);
        let expanded = !self.expanded(task);
        self.disclosures.insert(
            task.id,
            Disclosure {
                generation: Self::generation(task, checklist),
                finished,
                expanded,
                scroll: 0,
            },
        );
        if !expanded && self.focus.is_some_and(|(id, _, _)| id == task.id) {
            self.focus = None;
        }
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn scroll(&self, task: Uuid) -> usize {
        self.disclosures
            .get(&task)
            .map_or(0, |choice| choice.scroll)
    }

    pub fn scroll_by(&mut self, task: &herdr_trackr::types::Task, down: bool, step: usize) {
        if !self.expanded(task) {
            return;
        }
        if !self.disclosures.contains_key(&task.id) {
            let checklist = self.checklist(task).unwrap();
            let finished = Self::finished(task, checklist);
            self.disclosures.insert(
                task.id,
                Disclosure {
                    generation: Self::generation(task, checklist),
                    finished,
                    expanded: true,
                    scroll: 0,
                },
            );
        }
        let choice = self.disclosures.get_mut(&task.id).unwrap();
        choice.scroll = if down {
            choice.scroll.saturating_add(step)
        } else {
            choice.scroll.saturating_sub(step)
        };
    }

    pub fn clamp_scroll(&mut self, task: Uuid, maximum: usize) {
        if let Some(choice) = self.disclosures.get_mut(&task) {
            choice.scroll = choice.scroll.min(maximum);
        }
    }

    pub fn read_status(&self) -> Option<String> {
        self.error
            .as_ref()
            .map(|error| format!("Couldn't refresh Todos. Data may be out of date: {error}"))
            .or_else(|| (!self.loaded).then(|| "Loading native Todos…".into()))
    }

    pub fn details(&self, task: &herdr_trackr::types::Task) -> Option<String> {
        let checklist = self.checklist(task);
        let list = self.list(task.id);
        if checklist.is_none() && list.is_none() {
            return None;
        }
        let mut text = String::from("TODO CHECKLIST\n");
        if let Some(checklist) = checklist {
            if let Some((_, phase_index, item_index)) = self
                .focus
                .filter(|(id, phase, _)| *id == task.id && *phase < checklist.len())
            {
                let phase = checklist.phase(phase_index);
                if let Some(index) = item_index.filter(|index| *index < phase.len()) {
                    let item = phase.item(index);
                    text.push_str(&format!(
                        "Item {}.{} · {}\n{}\nPhase {}: {}\n",
                        phase_index + 1,
                        index + 1,
                        item.status,
                        item.content,
                        phase_index + 1,
                        phase.title()
                    ));
                    if let Some(blocker) = item.blocker {
                        text.push_str(&format!("\nBlocker: {blocker}\n"));
                    }
                    if let Some(execution) = item.execution {
                        text.push_str(&format!(
                            "\nSpecialist: {} · {}\n{}\n",
                            execution.agent.label(),
                            execution.model,
                            execution.instructions
                        ));
                    } else if matches!(checklist, Checklist::Preview(_)) {
                        text.push_str(
                            "\nThe owning OMP handles this item (execution: null).\n",
                        );
                    } else {
                        text.push_str("\nNo specialist assignment is recorded for this item.\n");
                    }
                } else {
                    text.push_str(&format!(
                        "Phase {}: {}\nItems in order: {}. Select an item card to see its full text and any blocker.\n",
                        phase_index + 1,
                        phase.title(),
                        phase.len()
                    ));
                }
                text.push('\n');
            }
        }
        if !matches!(checklist, Some(Checklist::Observed(_)))
            && let Some(status) = self.read_status()
        {
            text.push_str(&status);
            text.push('\n');
        }
        if let Some(list) = list {
            text.push_str(&format!(
                "{} · revision {}\nList: {}\nGeneration: {}\n",
                Checklist::Native(list).label(),
                list.native_revision,
                list.id,
                list.generation_id.as_deref().unwrap_or("none")
            ));
            if !list.present {
                text.push_str("No current native checklist. Earlier checklists aren't linked to this task.\n");
                return Some(text);
            }
        } else if let Some(Checklist::Observed(todo)) = checklist {
            text.push_str(&format!(
                "Observed native checklist · read-only journal\nGeneration: {}\nSource entry: {}\nTrackr can't control the original OMP run.\n",
                todo.generation_id, todo.source_entry_id
            ));
        } else {
            text.push_str("Preview only. Trackr hasn't seen a native run yet.\n");
        }
        let checklist = checklist.unwrap();
        let total: usize = (0..checklist.len())
            .map(|index| checklist.phase(index).len())
            .sum();
        text.push_str(&format!(
            "Phases: {} · Items: {total} · Listed in phase and item order\n",
            checklist.len()
        ));
        text.push_str("Press F10 or choose Expand checklist / Collapse checklist. This only changes your view in Kanban and Graph.\nUnfinished lists start expanded, including empty phases. The list collapses once when all items are complete, the run succeeds, or the task moves to Done. If an observed native task failed, unfinished items stay visible in Done.\nReopen the list to keep it expanded across refreshes and view switches. This resets when completion changes or a new checklist generation appears.\nIn Kanban, scroll over the list or use Alt+PageUp/PageDown. Open Todos for the native list, history and editing controls.\n");
        Some(text)
    }
}

#[derive(Clone, Copy)]
pub enum Checklist<'a> {
    Native(&'a herdr_trackr::todos::TodoList),
    Observed(&'a herdr_trackr::types::NativeTaskTodo),
    Preview(&'a [herdr_trackr::types::TodoPhaseDefinition]),
}

#[derive(Clone, Copy)]
pub enum ChecklistPhase<'a> {
    Native(&'a herdr_trackr::todos::TodoPhase),
    Observed(&'a herdr_trackr::todos::NativeTodoPhase),
    Preview(&'a herdr_trackr::types::TodoPhaseDefinition),
}

pub struct ChecklistItem<'a> {
    pub content: &'a str,
    pub status: &'static str,
    pub blocker: Option<&'a str>,
    pub execution: Option<&'a herdr_trackr::types::TodoItemExecution>,
}

impl Checklist<'_> {
    pub fn label(self) -> String {
        match self {
            Self::Preview(_) => "Preview · awaiting native list".into(),
            Self::Observed(_) => "Observed · read-only native journal".into(),
            Self::Native(list) => {
                use herdr_trackr::todos::TodoSynchronization;
                let sync = match list.synchronization {
                    TodoSynchronization::Live => "live",
                    TodoSynchronization::Stale => "stale",
                    TodoSynchronization::Offline => "offline",
                    TodoSynchronization::Pending => "pending acknowledgement",
                };
                format!(
                    "Native · {}{sync}{}",
                    if list.current || list.synchronization == TodoSynchronization::Pending {
                        ""
                    } else {
                        "historical · "
                    },
                    if list.identity_ambiguous {
                        " · ambiguous identity"
                    } else {
                        ""
                    }
                )
            }
        }
    }

    pub fn len(self) -> usize {
        match self {
            Self::Native(list) => list.phases.len(),
            Self::Observed(todo) => todo.phases.len(),
            Self::Preview(phases) => phases.len(),
        }
    }
}

impl<'a> Checklist<'a> {
    pub fn phase(self, index: usize) -> ChecklistPhase<'a> {
        match self {
            Self::Native(list) => ChecklistPhase::Native(&list.phases[index]),
            Self::Observed(todo) => ChecklistPhase::Observed(&todo.phases[index]),
            Self::Preview(phases) => ChecklistPhase::Preview(&phases[index]),
        }
    }
}

impl<'a> ChecklistPhase<'a> {
    pub fn title(self) -> &'a str {
        match self {
            Self::Native(phase) => &phase.title,
            Self::Observed(phase) => &phase.name,
            Self::Preview(phase) => &phase.title,
        }
    }

    pub fn len(self) -> usize {
        match self {
            Self::Native(phase) => phase.items.len(),
            Self::Observed(phase) => phase.tasks.len(),
            Self::Preview(phase) => phase.items.len(),
        }
    }

    pub fn item(self, index: usize) -> ChecklistItem<'a> {
        match self {
            Self::Observed(phase) => {
                use herdr_trackr::todos::TodoStatus;
                let item = &phase.tasks[index];
                ChecklistItem {
                    content: &item.content,
                    status: match item.status {
                        TodoStatus::Pending => "pending",
                        TodoStatus::InProgress => "in progress",
                        TodoStatus::Completed => "completed",
                        TodoStatus::Abandoned => "abandoned",
                        TodoStatus::Blocked => "blocked",
                    },
                    blocker: item.blocker.as_deref(),
                    execution: None,
                }
            }
            Self::Native(phase) => {
                use herdr_trackr::todos::TodoStatus;
                let item = &phase.items[index];
                ChecklistItem {
                    content: &item.content,
                    status: match item.status {
                        TodoStatus::Pending => "pending",
                        TodoStatus::InProgress => "in progress",
                        TodoStatus::Completed => "completed",
                        TodoStatus::Abandoned => "abandoned",
                        TodoStatus::Blocked => "blocked",
                    },
                    blocker: item.blocker.as_deref(),
                    execution: item.execution.as_ref().map(|link| &link.assignment),
                }
            }
            Self::Preview(phase) => {
                let item = &phase.items[index];
                ChecklistItem {
                    content: &item.content,
                    status: "preview · not started",
                    blocker: None,
                    execution: item.execution.as_ref(),
                }
            }
        }
    }
}

impl State {
    pub fn cancel_input_resize(&mut self) {
        for draft in self.drafts.values_mut() {
            draft.operation.cancel_resize();
        }
    }

    pub fn open(&mut self, project: &Project, task: Option<Uuid>, work: &Sender<Work>) {
        if self.project != Some(project.id) {
            self.sources.clear();
            self.bindings.clear();
            self.lists.clear();
            self.accepted_source = None;
            self.selected_list = None;
            self.source_cursor = 0;
            self.list_cursor = 0;
            let next = self
                .inactive_requests
                .remove(&project.id)
                .unwrap_or_default();
            let previous = std::mem::replace(&mut self.requests, next);
            if let Some(project) = self.project {
                self.inactive_requests.insert(project, previous);
            }
        }
        self.focus = Control::Pane;
        self.editing = false;
        self.cancel_input_resize();
        self.controls.clear();
        self.project = Some(project.id);
        self.project_name = project.name.clone();
        self.workspace_revision = project.workspace_binding.revision;
        self.task_context = task;
        if task.is_some() {
            self.select_task_list();
            self.pane = Pane::Inspect;
            self.scroll = 0;
        }
        self.active = true;
        self.dirty = true;
        self.refresh(work);
    }

    fn select_task_list(&mut self) {
        let Some(task) = self.task_context else {
            return;
        };
        let task = task.to_string();
        let index = self.lists.iter().rposition(|list| {
            list["task_id"].as_str() == Some(task.as_str())
        });
        self.selected_list = index.map(|index| text(&self.lists[index], "id").to_owned());
        if let Some(index) = index {
            self.list_cursor = index;
        }
    }

    fn request(
        &mut self,
        work: &Sender<Work>,
        purpose: Purpose,
        method: Method,
        path: String,
        body: Option<Value>,
    ) {
        let Some(project) = self.project else { return };
        if work
            .send(Work::Todo(Request {
                project,
                purpose,
                method,
                path,
                body,
            }))
            .is_ok()
        {
            self.requests.pending += 1;
        } else {
            self.requests.writing = false;
            self.requests.feedback =
                "The API worker stopped. Your draft is still here. Copy it before restarting the dashboard.".into();
        }
    }

    pub fn refresh(&mut self, work: &Sender<Work>) {
        if !self.active || self.requests.pending != 0 {
            return;
        }
        let Some(project) = self.project else { return };
        self.request(
            work,
            Purpose::Sources,
            Method::GET,
            "/api/todo-sources".into(),
            None,
        );
        self.request(
            work,
            Purpose::Bindings,
            Method::GET,
            format!("/api/projects/{project}/todo-bindings"),
            None,
        );
        self.request(
            work,
            Purpose::Lists,
            Method::GET,
            format!("/api/projects/{project}/todo-lists"),
            None,
        );
        if let Some(id) = self.selected_list.clone() {
            self.request(
                work,
                Purpose::Transitions(id.clone()),
                Method::GET,
                format!("/api/projects/{project}/todo-lists/{id}/transitions"),
                None,
            );
        }
    }

    fn list(&self) -> Option<&Value> {
        self.lists
            .iter()
            .find(|value| Some(text(value, "id")) == self.selected_list.as_deref())
    }
    fn draft(&self) -> Option<&Draft> {
        self.selected_list
            .as_ref()
            .and_then(|id| self.drafts.get(id))
    }
    fn draft_mut(&mut self) -> Option<&mut Draft> {
        self.selected_list
            .as_ref()
            .and_then(|id| self.drafts.get_mut(id))
    }

    fn mutate(&mut self, work: &Sender<Work>, path: String, method: Method, body: Value) {
        if self.requests.writing || self.requests.uncertain {
            return;
        }
        self.requests.writing = true;
        self.requests.feedback =
            "Submitting request. OMP hasn't confirmed it yet.".into();
        self.requests.mutation = Some((path.clone(), method.clone(), body.clone()));
        let list = path
            .strip_suffix("/transitions")
            .and_then(|path| path.rsplit('/').next())
            .map(str::to_owned);
        self.request(work, Purpose::Mutation(list), method, path, Some(body));
    }

    fn bind(&mut self, capability: &str, work: &Sender<Work>) {
        let Some(project) = self.project else { return };
        let Some(source) = self
            .sources
            .iter()
            .find(|source| Some(text(source, "id")) == self.accepted_source.as_deref())
        else {
            self.requests.feedback =
                "Press Enter to select a source before granting read or edit access."
                    .into();
            return;
        };
        let source_id = text(source, "id");
        let binding = self
            .bindings
            .iter()
            .find(|binding| text(binding, "source_id") == source_id);
        let body = json!({"source_id": source_id, "expected_source_sequence": source["sequence"],
            "expected_workspace_revision": self.workspace_revision,
            "expected_revision": binding.map(|value| value["revision"].clone()),
            "capability": capability, "operation_id": Uuid::new_v4()});
        self.mutate(
            work,
            format!("/api/projects/{project}/todo-bindings"),
            Method::POST,
            body,
        );
    }

    fn unbind(&mut self, work: &Sender<Work>) {
        let Some(project) = self.project else { return };
        let Some(binding) = self.bindings.iter().find(|binding| {
            Some(text(binding, "source_id")) == self.accepted_source.as_deref()
                && binding["active"] == true
        }) else {
            self.requests.feedback = "The selected source has no active binding.".into();
            return;
        };
        let path = format!(
            "/api/projects/{project}/todo-bindings/{}",
            text(binding, "id")
        );
        let body =
            json!({"expected_revision": binding["revision"], "operation_id": Uuid::new_v4()});
        self.mutate(work, path, Method::DELETE, body);
    }

    fn edit(&mut self) {
        let Some(list) = self.list() else {
            self.requests.feedback = "Select a list with Enter first.".into();
            return;
        };
        let id = text(list, "id").to_owned();
        let expected = guards(list);
        self.drafts.entry(id).or_insert_with(|| Draft {
            operation: Input::default(),
            guards: expected,
            submitted: None,
            uncertain: false,
            unresolved: false,
            needs_rebase: false,
        });
        self.pane = Pane::Draft;
        self.focus = Control::Editor;
        self.editing = self.editor_enabled();
        self.controls.clear();
        self.scroll = 0;
        self.dirty = true;
    }

    fn accept_revision(&mut self) {
        if self.requests.writing || self.requests.uncertain {
            return;
        }
        if self
            .draft()
            .is_some_and(|draft| draft.uncertain || draft.unresolved)
        {
            self.requests.feedback = "This request is still pending or unconfirmed. Check Outcomes or retry with the same ID and checks. You can't replace the draft yet.".into();
            return;
        }
        let Some(list) = self.list() else { return };
        let expected = guards(list);
        if let Some(draft) = self.draft_mut() {
            draft.guards = expected;
            draft.submitted = None;
            draft.uncertain = false;
            draft.needs_rebase = false;
            self.requests.feedback = "Draft kept. Ctrl+S sends a new request for the list and revision you just accepted.".into();
        }
    }

    fn submit(&mut self, work: &Sender<Work>) {
        if self.requests.writing || self.requests.uncertain {
            return;
        }
        let Some(project) = self.project else { return };
        let Some(list) = self.list() else { return };
        if let Some(body) = self
            .draft()
            .filter(|draft| draft.unresolved)
            .and_then(|draft| draft.submitted.clone())
        {
            let id = text(list, "id").to_owned();
            self.mutate(
                work,
                format!("/api/projects/{project}/todo-lists/{id}/transitions"),
                Method::POST,
                body,
            );
            return;
        }
        let editable = self.list_editable(list);
        if !editable {
            self.requests.feedback = "Select a current, live list with a clear identity and active edit access. The server also checks that the list is committed and the workspace matches.".into();
            return;
        }
        let id = text(list, "id").to_owned();
        let Some(draft) = self.drafts.get_mut(&id) else {
            return;
        };
        if draft.needs_rebase {
            self.requests.feedback = "Request rejected. Your draft is intact. Review the latest snapshot, then press F5 to accept its list ID and revision.".into();
            return;
        }
        let operation: Value = match serde_json::from_str(&draft.operation.text) {
            Ok(value) => value,
            Err(error) => {
                self.requests.feedback = format!("Invalid operation JSON: {error}");
                return;
            }
        };
        if !operation.is_object() {
            self.requests.feedback = "Native operation must be a JSON object.".into();
            return;
        }
        let body = if let Some(body) = &draft.submitted {
            body.clone()
        } else {
            let mut body = draft.guards.clone();
            body["operation_id"] = json!(Uuid::new_v4());
            body["operation"] = operation;
            draft.submitted = Some(body.clone());
            body
        };
        draft.unresolved = true;
        self.mutate(
            work,
            format!("/api/projects/{project}/todo-lists/{id}/transitions"),
            Method::POST,
            body,
        );
    }

    pub fn receive(&mut self, response: Response, work: &Sender<Work>) {
        let current = self.project == Some(response.project);
        let requests = if current {
            &mut self.requests
        } else {
            let Some(requests) = self.inactive_requests.get_mut(&response.project) else {
                return;
            };
            requests
        };
        requests.pending = requests.pending.saturating_sub(1);
        let mutation = matches!(&response.purpose, Purpose::Mutation(_));
        if !current && !mutation {
            return;
        }
        let mutation_list = match &response.purpose {
            Purpose::Mutation(list) => list.clone(),
            _ => None,
        };
        if mutation {
            requests.writing = false;
        }
        match response.result {
            Ok(value) => match response.purpose {
                Purpose::Sources => {
                    let sources = array(&value, "sources");
                    if self.sources != sources {
                        let cursor = self
                            .sources
                            .get(self.source_cursor)
                            .map(|source| text(source, "id").to_owned());
                        self.source_cursor = cursor
                            .and_then(|id| {
                                sources.iter().position(|source| text(source, "id") == id)
                            })
                            .unwrap_or(0);
                        self.sources = sources.to_vec();
                        self.dirty = true;
                    }
                }
                Purpose::Bindings => {
                    if self.bindings != array(&value, "bindings") {
                        self.bindings = array(&value, "bindings").to_vec();
                        self.dirty = true;
                    }
                }
                Purpose::Lists => {
                    let lists = array(&value, "lists");
                    if self.lists != lists {
                        let cursor = self
                            .lists
                            .get(self.list_cursor)
                            .map(|list| text(list, "id").to_owned());
                        self.list_cursor = cursor
                            .and_then(|id| lists.iter().position(|list| text(list, "id") == id))
                            .unwrap_or(0);
                        self.lists = lists.to_vec();
                        self.dirty = true;
                    }
                    if self.selected_list.is_none() && self.task_context.is_some() {
                        self.select_task_list();
                    }
                }
                Purpose::History(id) => {
                    self.histories.insert(id, value);
                    self.dirty = true;
                }
                Purpose::Transitions(id) => {
                    if let Some(draft) = self.drafts.get_mut(&id) {
                        if let Some(body) = &draft.submitted {
                            if let Some(transition) = array(&value, "transitions")
                                .iter()
                                .find(|entry| entry["operation_id"] == body["operation_id"])
                            {
                                draft.unresolved =
                                    matches!(text(transition, "outcome"), "pending" | "uncertain");
                                draft.needs_rebase = text(transition, "outcome") == "rejected";
                                draft.uncertain = false;
                                if requests.mutation.as_ref().is_some_and(|(_, _, sent)| {
                                    sent["operation_id"] == body["operation_id"]
                                }) {
                                    requests.uncertain = false;
                                    requests.feedback = format!(
                                        "Operation {}: {} · Reason: {}. Pending or uncertain changes don't count as applied.",
                                        text(transition, "operation_id"),
                                        text(transition, "outcome"),
                                        transition["reason"]
                                    );
                                }
                            }
                        }
                    }
                    if self.transitions.get(&id) != Some(&value) {
                        self.transitions.insert(id, value);
                        self.dirty = true;
                    }
                }
                Purpose::Mutation(_) => {
                    requests.uncertain = false;
                    requests.feedback = if value.get("outcome").is_some() {
                        format!(
                            "Operation {}: {} · Reason: {}. Pending or uncertain changes don't count as applied.\n{}",
                            text(&value, "operation_id"),
                            text(&value, "outcome"),
                            value["reason"],
                            pretty(&value)
                        )
                    } else {
                        format!(
                            "Binding confirmed. This doesn't grant permission to run tasks.\n{}",
                            pretty(&value)
                        )
                    };
                    if let Some(draft) = mutation_list
                        .as_ref()
                        .and_then(|id| self.drafts.get_mut(id))
                    {
                        draft.uncertain = false;
                        draft.unresolved =
                            matches!(text(&value, "outcome"), "pending" | "uncertain");
                        draft.needs_rebase = text(&value, "outcome") == "rejected";
                    }
                }
            },
            Err(error) => {
                requests.feedback = format!(
                    "{}{} Your draft is intact. Press F2 to refresh the source.",
                    error.message,
                    if error.uncertain {
                        " Outcome unknown. Don't send a replacement. Ctrl+Y in Draft or Y elsewhere retries the same request and operation ID."
                    } else {
                        " Rejected/unavailable."
                    }
                );
                if mutation {
                    requests.uncertain = error.uncertain;
                    if let Some(draft) = mutation_list
                        .as_ref()
                        .and_then(|id| self.drafts.get_mut(id))
                    {
                        draft.uncertain = error.uncertain;
                        draft.unresolved = error.uncertain;
                        draft.needs_rebase = !error.uncertain;
                    }
                }
                self.dirty |= current;
            }
        }
        self.dirty |= mutation && current;
        if mutation && current {
            self.refresh(work);
        }
    }

    fn history(&mut self, work: &Sender<Work>, next: bool) {
        let (Some(project), Some(id)) = (self.project, self.selected_list.clone()) else {
            return;
        };
        let mut url = reqwest::Url::parse(&format!(
            "http://localhost/api/projects/{project}/todo-lists/{id}/history"
        ))
        .expect("UUID history URL");
        url.query_pairs_mut().append_pair("limit", "100");
        if next {
            let cursor = self
                .histories
                .get(&id)
                .and_then(|history| history.get("next_cursor"));
            let Some(cursor) = cursor.filter(|cursor| !cursor.is_null()) else {
                self.requests.feedback = "No more history to show.".into();
                return;
            };
            url.query_pairs_mut().append_pair(
                "cursor",
                &cursor
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| cursor.to_string()),
            );
        }
        let path = format!("{}?{}", url.path(), url.query().unwrap_or_default());
        self.request(work, Purpose::History(id), Method::GET, path, None);
        self.switch_pane(Pane::History);
    }

    fn list_editable(&self, list: &Value) -> bool {
        list["current"] == true
            && list["identity_ambiguous"] == false
            && list["synchronization"] == "live"
            && self.bindings.iter().any(|binding| {
                binding["id"] == list["binding_id"]
                    && binding["active"] == true
                    && binding["capability"] == "edit"
            })
    }

    fn editor_enabled(&self) -> bool {
        self.pane == Pane::Draft && !self.requests.writing && !self.requests.uncertain
            && self.draft().is_some_and(|draft| draft.submitted.is_none())
    }

    fn enabled(&self, control: Control) -> bool {
        let ready = !self.requests.writing && !self.requests.uncertain;
        match control {
            Control::Pane | Control::Close => true,
            Control::Pick => match self.pane {
                Pane::Sources => !self.sources.is_empty(),
                Pane::Lists => !self.lists.is_empty(),
                _ => false,
            },
            Control::Editor | Control::Resize | Control::Expand => self.editor_enabled(),
            Control::Observe | Control::GrantEdit => self.pane == Pane::Sources && ready
                && self.sources.iter().any(|s| Some(text(s, "id")) == self.accepted_source.as_deref()),
            Control::Unbind => self.pane == Pane::Sources && ready && self.bindings.iter().any(|b| {
                b["active"] == true && Some(text(b, "source_id")) == self.accepted_source.as_deref()
            }),
            Control::Edit => self.pane != Pane::Sources && self.list().is_some()
                && (self.pane != Pane::Draft || self.draft().is_none()),
            Control::History => self.selected_list.is_some(),
            Control::Next => self.pane == Pane::History && self.selected_list.as_ref()
                .and_then(|id| self.histories.get(id)).is_some_and(|h| !h["next_cursor"].is_null()),
            Control::Revision => ready && self.list().is_some()
                && self.draft().is_some_and(|d| !d.uncertain && !d.unresolved),
            Control::Submit => ready && self.draft().is_some_and(|draft| {
                !draft.needs_rebase && self.list().is_some_and(|list| {
                    (draft.unresolved && draft.submitted.is_some()) || self.list_editable(list)
                })
            }),
            Control::Retry => !self.requests.writing && if self.requests.uncertain {
                self.requests.mutation.is_some()
            } else {
                self.draft().is_some_and(|d| (d.uncertain || d.unresolved) && d.submitted.is_some())
            },
            Control::Refresh => self.project.is_some() && self.requests.pending == 0,
        }
    }

    fn switch_pane(&mut self, pane: Pane) {
        self.pane = pane;
        self.focus = Control::Pane;
        self.editing = false;
        self.cancel_input_resize();
        self.controls.clear();
        self.scroll = 0;
        self.dirty = true;
    }

    fn adjust_pane(&mut self, forward: bool) {
        let all = Pane::ALL;
        let i = all.iter().position(|p| *p == self.pane).unwrap();
        self.switch_pane(all[(i + if forward { 1 } else { all.len() - 1 }) % all.len()]);
    }

    fn adjust_pick(&mut self, forward: bool) {
        let (cursor, len) = match self.pane {
            Pane::Sources => (&mut self.source_cursor, self.sources.len()),
            Pane::Lists => (&mut self.list_cursor, self.lists.len()),
            _ => return,
        };
        if len != 0 {
            *cursor = (*cursor + if forward { 1 } else { len - 1 }) % len;
            self.scroll = 0;
            self.dirty = true;
        }
    }

    fn activate(&mut self, control: Control, work: &Sender<Work>) {
        if !self.enabled(control) {
            return;
        }
        match control {
            Control::Pane => self.adjust_pane(true),
            Control::Pick if self.pane == Pane::Sources => {
                self.accepted_source = self.sources.get(self.source_cursor)
                    .map(|source| text(source, "id").to_owned());
                self.requests.feedback = format!(
                    "Selected source {}. O grants read access. E grants edit access. Neither allows Trackr to run tasks.",
                    self.accepted_source.as_deref().unwrap_or("none")
                );
                self.dirty = true;
            }
            Control::Pick => {
                self.selected_list = self.lists.get(self.list_cursor).map(|list| text(list, "id").to_owned());
                self.switch_pane(Pane::Inspect);
                self.refresh(work);
            }
            Control::Editor => self.editing = true,
            Control::Resize => self.draft_mut().unwrap().operation.focus_resize(),
            Control::Observe => self.bind("observe", work),
            Control::GrantEdit => self.bind("edit", work),
            Control::Unbind => self.unbind(work),
            Control::Edit => self.edit(),
            Control::History | Control::Next => self.history(work, control == Control::Next),
            Control::Revision => self.accept_revision(),
            Control::Submit => self.submit(work),
            Control::Retry => self.retry(work),
            Control::Expand => self.draft_mut().unwrap().operation.toggle_expanded(),
            Control::Refresh => self.refresh(work),
            Control::Close => self.active = false,
        }
    }

    pub fn paste(&mut self, text: &str) {
        if !self.editing || !self.editor_enabled() {
            return;
        }
        if let Some(draft) = self.draft_mut() {
            let selected = draft.operation.selected_text().map_or(0, |text| text.len());
            if draft
                .operation
                .text
                .len()
                .saturating_sub(selected)
                .saturating_add(text.len())
                > DRAFT_BYTES
            {
                self.requests.feedback =
                    "Nothing pasted. The draft would exceed 1 MiB.".into();
                return;
            }
            draft.operation.insert(text, usize::MAX, true);
        }
    }

    fn retry(&mut self, work: &Sender<Work>) {
        if self.requests.uncertain {
            if let Some((path, method, body)) = self.requests.mutation.clone() {
                self.requests.uncertain = false;
                self.mutate(work, path, method, body);
            }
        } else if let (Some(project), Some(id), Some(body)) = (
            self.project,
            self.selected_list.clone(),
            self.draft().and_then(|draft| draft.submitted.clone()),
        ) {
            self.mutate(
                work,
                format!("/api/projects/{project}/todo-lists/{id}/transitions"),
                Method::POST,
                body,
            );
        }
        self.dirty = true;
    }

    pub fn key(
        &mut self,
        key: KeyEvent,
        project: Option<&Project>,
        work: &Sender<Work>,
        clipboard: &mut Clipboard,
    ) {
        let resizing = self.focus == Control::Resize
            && self.draft().is_some_and(|draft| draft.operation.resize_focused());
        if resizing && matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
            self.cancel_input_resize();
            return;
        }
        if self.editor_enabled() && self.draft_mut().is_some_and(|draft| draft.operation.resize_key(key))
        {
            return;
        }
        self.cancel_input_resize();
        if let Some(project) = project.filter(|project| Some(project.id) == self.project) {
            self.workspace_revision = project.workspace_binding.revision;
        }
        if key.code == KeyCode::Esc {
            if self.editing {
                self.editing = false;
            } else {
                self.active = false;
            }
            return;
        }
        if key.code == KeyCode::F(5) {
            self.accept_revision();
            return;
        }
        if key.code == KeyCode::F(2) {
            self.refresh(work);
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('s' | 'S'))
        {
            self.submit(work);
            return;
        }
        if Input::expansion_key(key) {
            self.activate(Control::Expand, work);
            return;
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.adjust_pane(key.code == KeyCode::Tab && !key.modifiers.contains(KeyModifiers::SHIFT));
            return;
        }
        if self.enabled(Control::Retry)
            && matches!(key.code, KeyCode::Char('y' | 'Y'))
            && (self.pane != Pane::Draft || key.modifiers.contains(KeyModifiers::CONTROL))
        {
            self.retry(work);
            return;
        }
        if self.editing && self.editor_enabled() {
            let width = self.editor_width.max(1);
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('v' | 'V'))
            {
                match clipboard.paste() {
                    Ok(text) => self.paste(&text),
                    Err(error) => self.requests.feedback = error,
                }
            } else if let Some(draft) = self.draft_mut() {
                let adding = match key.code {
                    KeyCode::Char(character)
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        character.len_utf8()
                    }
                    KeyCode::Enter => 1,
                    _ => 0,
                };
                let selected = draft.operation.selected_text().map_or(0, |text| text.len());
                if adding > 0
                    && draft
                        .operation
                        .text
                        .len()
                        .saturating_sub(selected)
                        .saturating_add(adding)
                        > DRAFT_BYTES
                {
                    self.requests.feedback =
                        "The draft can't exceed 1 MiB. Remove some text first.".into();
                    return;
                }
                if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                    draft.operation.move_vertical_selecting(
                        key.code == KeyCode::Down,
                        width,
                        key.modifiers.contains(KeyModifiers::SHIFT),
                    );
                } else {
                    draft.operation.key(key, usize::MAX, true);
                }
            }
            return;
        }
        let current = self.controls.iter().position(|&(id, _)| id == self.focus && self.enabled(id));
        if key.modifiers.is_empty() && matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down) {
            let rects = self.controls.iter().map(|&(id, rect)| if self.enabled(id) { rect } else { Rect::default() });
            if let Some(index) = view::directional_index(rects, current, key.code) {
                self.focus = self.controls[index].0;
            }
            return;
        }
        if let Some(forward) = view::selector_adjustment(key) {
            if current.is_some() {
                match self.focus {
                    Control::Pane => self.adjust_pane(forward),
                    Control::Pick => self.adjust_pick(forward),
                    _ => {}
                }
            }
            return;
        }
        match key.code {
            KeyCode::Char('r' | 'R') => self.refresh(work),
            KeyCode::Char('o' | 'O') if self.pane == Pane::Sources => self.bind("observe", work),
            KeyCode::Char('e' | 'E') if self.pane == Pane::Sources => self.bind("edit", work),
            KeyCode::Char('u' | 'U') if self.pane == Pane::Sources => self.unbind(work),
            KeyCode::Char('e' | 'E') => self.edit(),
            KeyCode::Char('h' | 'H') => self.history(work, false),
            KeyCode::Char('n' | 'N') if self.pane == Pane::History => self.history(work, true),
            KeyCode::Enter if current.is_some() => self.activate(self.focus, work),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(10),
            KeyCode::Home => self.scroll = 0,
            KeyCode::End => self.scroll = usize::MAX,
            _ => {}
        }
    }

    pub fn mouse(&mut self, mouse: MouseEvent, work: &Sender<Work>) {
        if self.pane == Pane::Draft && !self.requests.writing && !self.requests.uncertain
            && self.draft_mut().filter(|draft| draft.submitted.is_none())
                .is_some_and(|draft| draft.operation.resize_mouse(mouse))
        {
            return;
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            self.cancel_input_resize();
            self.editing = false;
            if let Some(&(id, rect)) = self.controls.iter().find(|&&(id, rect)| {
                !matches!(id, Control::Editor | Control::Resize) && view::contains(rect, mouse.column, mouse.row)
            }) {
                if self.enabled(id) {
                    self.focus = id;
                    let left = mouse.column == rect.x;
                    let arrow = left || mouse.column == rect.right().saturating_sub(1);
                    match id {
                        Control::Pane if arrow => self.adjust_pane(!left),
                        Control::Pick if arrow => self.adjust_pick(!left),
                        _ => self.activate(id, work),
                    }
                }
                return;
            }
        }
        if self.editor_enabled() && mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            if mouse.modifiers.is_empty() && view::contains(self.resize_hit, mouse.column, mouse.row) {
                self.focus = Control::Resize;
                if let Some(draft) = self.draft_mut().filter(|draft| draft.submitted.is_none()) {
                    draft.operation.begin_resize(mouse.row);
                }
                return;
            }
            let area = self.editor_area;
            let first = self.editor_first;
            if view::contains(area, mouse.column, mouse.row) {
                self.focus = Control::Editor;
                self.editing = true;
                if let Some(draft) = self.draft_mut().filter(|draft| draft.submitted.is_none()) {
                    let lines = draft.operation.lines(usize::from(area.width.max(1)));
                    draft.operation.place_cursor_selecting(
                        &lines,
                        first + usize::from(mouse.row.saturating_sub(area.y)),
                        usize::from(mouse.column.saturating_sub(area.x)),
                        mouse.modifiers.contains(KeyModifiers::SHIFT),
                    );
                }
                return;
            }
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll = self.scroll.saturating_sub(3),
            MouseEventKind::ScrollDown => self.scroll = self.scroll.saturating_add(3),
            _ => {}
        }
    }

    fn content(&self) -> String {
        match self.pane {
            Pane::Sources => {
                let mut lines = vec!["Browsing sources is read-only. Focus Source, use Shift+Left/Right to browse, then press Enter to select. O grants read access, E grants edit access and U unbinds the selected source. Binding never lets Trackr run tasks.".to_owned()];
                if self.sources.is_empty() {
                    lines.push("No public native sources found. The OMP runtime that owns the list must support ctx.todos.snapshot and ctx.todos.apply. Trackr can't use the older in-memory set_todos or install native support automatically.".into());
                }
                for (index, source) in self.sources.iter().enumerate() {
                    lines.push(format!("{} {} | {} | {} | seq {} | cwd {}", if index == self.source_cursor { ">" } else { " " }, text(source, "title"), text(source, "id"), text(source, "connection_state"), source["sequence"], text(source, "cwd")));
                }
                if let Some(source) = self.sources.get(self.source_cursor) {
                    let snapshot = &source["snapshot"];
                    lines.insert(1, format!("\nInspected source {}/{}: {} · {} · {}\nSession {} · file {}\nInstance {} · branch {}\nRevision {} · generation {} · source entry {}\nPresent {} · durability {} · error {}\nLimits: 1 MiB snapshot; 256 phases; 4096 items; item text 32768 bytes; phase title 4096 bytes. Over-limit sources are rejected, never truncated.",
                        self.source_cursor + 1, self.sources.len(), text(source,"title"), text(source,"id"), text(source,"connection_state"),
                        text(snapshot,"sessionId"), snapshot["sessionFile"], text(snapshot,"sourceInstanceId"),
                        text(snapshot,"branchId"), text(snapshot,"revision"), snapshot["generationId"],
                        snapshot["sourceEntryId"], snapshot["present"], text(snapshot,"durability"), snapshot["error"]));
                }
                lines.push(format!("\nSelected source: {}\nWorkspace revision: {}\nBindings (including inactive ones):\n{}", self.accepted_source.as_deref().unwrap_or("none"), self.workspace_revision, pretty(&json!(self.bindings))));
                if let Some(source) = self.sources.get(self.source_cursor) {
                    lines.push(format!("\nFull native snapshot (read-only). Viewing it grants no project or task permissions.\n{}", pretty(&source["snapshot"])));
                }
                lines.join("\n")
            }
            Pane::Lists => {
                let mut lines = vec![format!("All project lists, including observed sources and earlier generations. Current task: {}. Viewing a list doesn't link it to the task. Focus List, use Shift+Left/Right to browse, then press Enter to select.", self.task_context.map(|id| id.to_string()).unwrap_or_else(|| "none".into()))];
                if let Some(list) = self.lists.get(self.list_cursor) {
                    lines.push(format!("Viewing list {}/{}: {} · {} · {} · revision {}\n", self.list_cursor + 1, self.lists.len(), text(list,"id"), if list["present"] == true { "Native list present" } else { "No list · init only" }, text(list,"synchronization"), text(list,"native_revision")));
                }
                for (index, list) in self.lists.iter().enumerate() {
                    lines.push(format!("{} {} | {} | {} | {} | source {} | task {} | revision {}", if index == self.list_cursor { ">" } else { " " }, text(list, "id"), if list["present"] == true { "native list" } else { "No list · init only" }, if list["synchronization"] == "pending" { "PENDING ACK" } else if list["current"] == true { "CURRENT" } else { "HISTORICAL" }, text(list, "synchronization"), text(list, "source_id"), list["task_id"], text(list, "native_revision")));
                }
                lines.join("\n")
            }
            Pane::Inspect => self.list().map(|list| {
                let mut lines = vec![format!("List {} · {} · {}\nSource {}\nSession {} · instance {}\nBranch {} · generation {}\nNative revision {} · source sequence {}\nBinding {} · task {} · ambiguous identity {}\nCLOSED counts completed and abandoned items. Closing the checklist doesn't complete the run.", text(list,"id"), if list["synchronization"] == "pending" { "PENDING ACK" } else if list["current"] == true {"CURRENT"} else {"HISTORICAL"}, text(list,"synchronization"), text(list,"source_id"), text(list,"session_id"), text(list,"source_instance_id"), text(list,"branch_id"), list["generation_id"], text(list,"native_revision"), list["source_sequence"], text(list,"binding_id"), list["task_id"], list["identity_ambiguous"])];
                lines.push(if list["present"] == true { "The native list exists, even if it's empty." } else { "No native list exists yet. Only init is available, subject to the usual checks." }.into());
                lines.push("A configured Todo run creates the native list, then runs each item in order. The owning OMP handles unassigned items and delegates the rest to the selected specialists and models. An execution link doesn't mean the item is complete.".into());
                if let Some(binding) = self.bindings.iter().find(|binding| binding["id"] == list["binding_id"]) {
                    lines.push(format!("Capability {} · binding revision {} · active {}", text(binding,"capability"), binding["revision"], binding["active"]));
                }
                for phase in array(list, "phases") {
                    lines.push(format!("\n{} [{}] CLOSED {}/{} · completed {} · abandoned {}", text(phase,"title"), text(phase,"id"), phase["closed"], phase["total"], phase["completed"], phase["abandoned"]));
                    if array(phase,"items").is_empty() { lines.push("(empty phase)".into()); }
                    for item in array(phase,"items") {
                        lines.push(format!("[{}] {}\n  item {}", text(item,"status"), text(item,"content"), text(item,"id")));
                        if !item["blocker"].is_null() { lines.push(format!("  Blocker: {}", text(item,"blocker"))); }
                        if !item["execution"].is_null() {
                            lines.push(format!("  Execution link (authored definition ID + assignment):\n{}", pretty(&item["execution"])));
                        }
                    }
                }
                lines.join("\n")
            }).unwrap_or_else(|| "Select a list in Lists. If a bound source has no list, use op:init to create one. Trackr doesn't create a local copy.".into()),
            Pane::History => self.selected_list.as_ref().and_then(|id| self.histories.get(id)).map(pretty).unwrap_or_else(|| "Press H for history (100 events per page) and N for the next page. Viewing history won't restore removed items.".into()),
            Pane::Outcomes => {
                let transitions = self.selected_list.as_ref().and_then(|id| self.transitions.get(id));
                let mut lines = vec!["Native operation outcomes. Pending or uncertain changes don't count as applied. Completing the checklist doesn't complete the run.".into()];
                if let Some(transitions) = transitions {
                    for transition in array(transitions, "transitions") {
                        lines.push(format!("{} · {} · reason {}", text(transition,"operation_id"), text(transition,"outcome"), transition["reason"]));
                    }
                    lines.push(pretty(transitions));
                } else {
                    lines.push("Select a list, then press F2 or R to load recorded outcomes.".into());
                }
                lines.push(format!("\nLast request:\n{}", self.requests.feedback));
                lines.join("\n")
            }
            Pane::Draft => String::new(),
        }
    }

    /// Measure complete button rows once. The footer allocator may clip rows
    /// on a small terminal; only mounted buttons enter the navigation map.
    fn measure_bar(&mut self, width: u16) -> u16 {
        self.controls.clear();
        if width == 0 {
            return 0;
        }
        let (mut x, mut row) = (0u16, 0u16);
        for id in Control::BAR {
            if !self.enabled(id) {
                continue;
            }
            // All compact bar labels are ASCII.
            let w = (id.label(self.pane).len() as u16).min(width);
            if x != 0 && x.saturating_add(w) > width {
                x = 0;
                row += 1;
            }
            self.controls.push((id, Rect::new(x, row, w, 1)));
            x = x.saturating_add(w + 1);
        }
        row + 1
    }

    pub fn draw(&mut self, frame: &mut Frame, scene: &mut Scene) {
        self.resize_hit = ratatui::layout::Rect::default();
        self.editor_area = ratatui::layout::Rect::default();
        let area = frame.area();
        frame.render_widget(Block::default().style(view::normal()), area);
        let pane = match self.pane {
            Pane::Sources => "Sources",
            Pane::Lists => "Lists",
            Pane::Inspect => "Inspector",
            Pane::Draft => "Native Operation Draft",
            Pane::History => "History",
            Pane::Outcomes => "Outcomes",
        };
        let content = menu::editor_header(
            frame,
            scene,
            Line::raw(format!("Todos · {} · {pane}", self.project_name)),
            // The draft's Edit opener reuses the pencil; other pane openers are text-only.
            (self.pane == Pane::Draft).then_some(super::graphics::IconKind::Edit),
            None,
        );
        let enabled_editor = self.editor_enabled();
        self.editing &= enabled_editor;
        let hint = if self.editing {
            "Editing JSON · Esc returns to controls · Alt+↑/↓ resize"
        } else if enabled_editor && self.draft().is_some_and(|draft| draft.operation.resize_focused()) {
            "Resizing editor · Up/Down resize · Esc returns to controls"
        } else {
            "Arrows focus · Enter activates · Shift+Left/Right adjusts · Tab pane · PgUp/PgDn scroll"
        };
        let bar_rows = self.measure_bar(content.width);
        let hint_rows = bar_rows.saturating_add(keycaps::hint_rows(hint, content.width));
        let feedback = self.requests.feedback.as_str();
        let feedback_rows = if feedback.is_empty() {
            0
        } else {
            Paragraph::new(feedback)
                .wrap(Wrap { trim: false })
                .line_count(content.width.max(1))
                .min(3) as u16
        };
        let minimum_body_rows = if self.pane == Pane::Draft { 4 } else { 1 };
        let footer_layout =
            menu_layout::shortcut_bar(content, feedback_rows, hint_rows, minimum_body_rows);
        let bar = footer_layout.hints;
        self.controls.retain_mut(|(_, r)| {
            if r.y >= bar.height {
                return false;
            }
            r.x += bar.x;
            r.y += bar.y;
            true
        });
        let body = footer_layout.body;
        let pane_body = if self.pane == Pane::Draft && self.draft().is_some() {
            let bytes = self.draft().map_or(0, |draft| draft.operation.text.len());
            let label = view::menu_label(
                "Native operation draft",
                Some("Required"),
                Some((bytes, DRAFT_BYTES, "bytes")),
                body.width,
            );
            frame.render_widget(
                Paragraph::new(label),
                ratatui::layout::Rect::new(body.x, body.y, body.width, 1.min(body.height)),
            );
            let control = ratatui::layout::Rect::new(
                body.x,
                body.y + u16::from(body.height > 0),
                body.width,
                self.draft().map_or(0, |draft| {
                    draft
                        .operation
                        .presentation_height(10, body.height.saturating_sub(1))
                }),
            );
            let block = view::rounded().border_style(view::normal().fg(view::button_border(
                enabled_editor && self.focus == Control::Editor,
            )));
            let inner = block.inner(control);
            frame.render_widget(block, control);
            if let Some(draft) = self.draft() {
                self.resize_hit = menu::input_affordance(
                    frame.buffer_mut(), &draft.operation, control, enabled_editor, self.focus == Control::Resize,
                );
                if !self.resize_hit.is_empty() {
                    self.controls.push((Control::Resize, self.resize_hit));
                    if self.focus == Control::Resize {
                        frame.buffer_mut().set_style(self.resize_hit, menu::ButtonState::Focused.style(true));
                    }
                }
            }
            inner
        } else {
            body
        };
        self.editor_width = pane_body.width.max(1) as usize;
        if self.pane == Pane::Draft {
            if let Some(draft) = self.draft() {
                let hints = format!(
                    "Expected revision {} · instance {} · branch {} · generation {}\nJSON: op:init takes list:[{{phase,items}}]; op:append takes phase,items. For start/done/drop/block/unblock/rm, use task and optional reason. Use exact task and phase labels, not positions or UUIDs. Limit: 1 MiB, no truncation. Ctrl+Y retries the same request.\n",
                    draft.guards["expected_revision"],
                    draft.guards["expected_source_instance_id"],
                    draft.guards["expected_branch_id"],
                    draft.guards["expected_generation_id"]
                );
                let hint_rows = Paragraph::new(hints.as_str())
                    .wrap(Wrap { trim: false })
                    .line_count(pane_body.width.max(1))
                    .min(pane_body.height.saturating_sub(1) as usize)
                    as u16;
                frame.render_widget(
                    Paragraph::new(hints).wrap(Wrap { trim: false }),
                    ratatui::layout::Rect::new(
                        pane_body.x,
                        pane_body.y,
                        pane_body.width,
                        hint_rows,
                    ),
                );
                let editor = ratatui::layout::Rect::new(
                    pane_body.x,
                    pane_body.y + hint_rows,
                    pane_body.width,
                    pane_body.height.saturating_sub(hint_rows),
                );
                let lines = draft.operation.lines(editor.width.max(1) as usize);
                let mut first = self.editor_first;
                let cursor = menu::input_lines(
                    frame.buffer_mut(),
                    &draft.operation,
                    &lines,
                    editor,
                    self.editing && enabled_editor,
                    &mut first,
                    true,
                    0,
                    view::normal(),
                );
                if let Some(cursor) = cursor {
                    frame.set_cursor_position(cursor);
                }
                self.editor_area = editor;
                self.editor_first = first;
                if enabled_editor && !editor.is_empty() {
                    self.controls.push((Control::Editor, editor));
                }
            } else {
                frame.render_widget(
                    Paragraph::new("Select a list and press E to draft a change for that revision."),
                    pane_body,
                );
            }
        } else {
            if self.dirty {
                self.content = Input::new(self.content());
                self.dirty = false;
                self.wrapped_width = 0;
            }
            let width = pane_body.width.max(1) as usize;
            if self.wrapped_width != width {
                self.wrapped = self.content.lines(width);
                self.wrapped_width = width;
            }
            self.scroll = self
                .scroll
                .min(self.wrapped.len().saturating_sub(pane_body.height as usize));
            let visible: Vec<_> = self
                .wrapped
                .iter()
                .skip(self.scroll)
                .take(pane_body.height as usize)
                .map(|line| Line::raw(line.text.as_str()))
                .collect();
            frame.render_widget(Paragraph::new(visible), pane_body);
        }
        if !footer_layout.divider.is_empty() {
            frame.render_widget(
                Paragraph::new("─".repeat(usize::from(footer_layout.divider.width)))
                    .style(view::normal().fg(view::MENU_DIVIDER)),
                footer_layout.divider,
            );
        }
        if !footer_layout.feedback.is_empty() {
            frame.render_widget(
                Paragraph::new(feedback).wrap(Wrap { trim: false }),
                footer_layout.feedback,
            );
        }
        if !self.controls.iter().any(|(id, _)| *id == self.focus) {
            if self.focus == Control::Resize {
                self.cancel_input_resize();
            }
            self.focus = self.controls.first().map_or(Control::Pane, |&(id, _)| id);
            self.editing = false;
        }
        for &(id, rect) in &self.controls {
            if !matches!(id, Control::Editor | Control::Resize) {
                menu::buffer_button(
                    frame.buffer_mut(), Line::raw(id.label(self.pane)), rect,
                    self.focus == id, true, true, view::normal(),
                );
            }
        }
        let legend_y = bar.y.saturating_add(bar_rows.min(bar.height));
        keycaps::draw_hint(frame, Rect::new(bar.x, legend_y, bar.width, bar.bottom() - legend_y), hint);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::mpsc;

    fn editable() -> State {
        let list = json!({
            "id":Uuid::from_u128(2), "source_id":Uuid::from_u128(3), "binding_id":Uuid::from_u128(4),
            "current":true, "present":true, "identity_ambiguous":false, "synchronization":"live",
            "source_instance_id":Uuid::from_u128(5), "branch_id":"branch-a",
            "generation_id":"generation-a", "native_revision":"native-a",
            "phases":[{"title":"phase","items":[{"content":"task","status":"pending","blocker":null}]}]
        });
        State {
            project: Some(Uuid::from_u128(1)),
            selected_list: Some(Uuid::from_u128(2).to_string()),
            lists: vec![list],
            bindings: vec![
                json!({"id":Uuid::from_u128(4),"source_id":Uuid::from_u128(3),"revision":7,"active":true,"capability":"edit"}),
            ],
            ..State::default()
        }
    }

    fn next_request(requests: &mpsc::Receiver<Work>) -> Request {
        match requests.recv().unwrap() {
            Work::Todo(request) => request,
            _ => panic!("expected todo request"),
        }
    }

    fn render(state: &mut State, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| state.draw(f, &mut Scene::default())).unwrap();
        terminal
    }

    #[test]
    fn chapter_title_preserves_the_project_name_in_both_renderers() {
        let mut state = State {
            pane: Pane::Outcomes, project_name: "iOS-QA".into(), ..State::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
        for graphics in [false, true] {
            let mut scene = Scene::default();
            scene.enabled = graphics;
            terminal.draw(|f| state.draw(f, &mut scene)).unwrap();
            if graphics {
                let label = scene.menu_labels.iter().find(|label| label.text.contains(&state.project_name)).unwrap();
                assert_eq!((label.scale_percent, label.compact_heading), (168, false));
            } else {
                let rendered: String = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
                assert!(rendered.contains(&state.project_name));
            }
        }
    }

    fn press(state: &mut State, work: &Sender<Work>, code: KeyCode, modifiers: KeyModifiers) {
        state.key(KeyEvent::new(code, modifiers), None, work, &mut Clipboard::Memory(String::new()));
    }

    #[test]
    fn source_picker_and_guarded_actions_have_distinct_rendered_focus() {
        let (work, requests) = mpsc::channel();
        let mut state = State {
            active: true, project: Some(Uuid::nil()), dirty: true,
            sources: vec![json!({"id":"a","sequence":1}), json!({"id":"b","sequence":2})],
            ..State::default()
        };
        render(&mut state, 96, 28);
        assert!(!state.controls.iter().any(|&(c, _)| c == Control::Observe));
        press(&mut state, &work, KeyCode::Right, KeyModifiers::NONE);
        assert_eq!(state.focus, Control::Pick);
        assert_eq!(state.source_cursor, 0);
        press(&mut state, &work, KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(state.source_cursor, 1);
        assert!(state.accepted_source.is_none());
        let terminal = render(&mut state, 96, 28);
        let rect = state.controls.iter().find(|(c, _)| *c == Control::Pick).unwrap().1;
        assert_eq!(terminal.backend().buffer()[(rect.x, rect.y)].bg, menu::FOCUSED_FILL);
        press(&mut state, &work, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(state.accepted_source.as_deref(), Some("b"));
        render(&mut state, 96, 28);
        press(&mut state, &work, KeyCode::Right, KeyModifiers::NONE);
        assert_eq!(state.focus, Control::Observe);
        assert!(requests.try_recv().is_err());
        press(&mut state, &work, KeyCode::Enter, KeyModifiers::NONE);
        let body = next_request(&requests).body.unwrap();
        assert_eq!(body["source_id"], "b");
        assert_eq!(body["capability"], "observe");
        render(&mut state, 96, 28);
        assert!(!state.controls.iter().any(|&(c, _)| c == Control::Observe));
    }

    #[test]
    fn draft_navigation_preserves_selection_and_only_edit_mode_changes_json() {
        let (work, requests) = mpsc::channel();
        let mut state = editable();
        state.active = true;
        state.edit();
        state.paste("ab");
        render(&mut state, 80, 30);
        press(&mut state, &work, KeyCode::Left, KeyModifiers::SHIFT);
        assert_eq!(state.draft().unwrap().operation.selected_text().as_deref(), Some("b"));
        press(&mut state, &work, KeyCode::Esc, KeyModifiers::NONE);
        assert!(state.active && !state.editing);
        let position = state.draft().unwrap().operation.text_position();
        press(&mut state, &work, KeyCode::Down, KeyModifiers::NONE);
        assert_ne!(state.focus, Control::Editor);
        state.paste("not JSON");
        assert_eq!(state.draft().unwrap().operation.text, "ab");
        assert_eq!(state.draft().unwrap().operation.text_position(), position);
        press(&mut state, &work, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(state.focus, Control::Editor);
        press(&mut state, &work, KeyCode::Enter, KeyModifiers::NONE);
        assert!(state.editing);
        assert_eq!(state.draft().unwrap().operation.text_position(), position);
        press(&mut state, &work, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(state.draft().unwrap().operation.text, "a\n");
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn history_pagination_uses_only_the_displayed_response_cursor() {
        let (work, requests) = mpsc::channel();
        let mut state = editable();
        let list = state.selected_list.clone().unwrap();
        state.switch_pane(Pane::History);
        render(&mut state, 80, 24);
        assert!(!state.controls.iter().any(|&(c, _)| c == Control::Next));
        state.histories.insert(list.clone(), json!({"next_cursor":"opaque + page"}));
        render(&mut state, 80, 24);
        let (_, next) = *state.controls.iter().find(|(c, _)| *c == Control::Next).unwrap();
        state.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left), column: next.x, row: next.y,
            modifiers: KeyModifiers::NONE,
        }, &work);
        let request = next_request(&requests);
        assert!(matches!(request.purpose, Purpose::History(id) if id == list));
        assert!(request.path.ends_with("history?limit=100&cursor=opaque+%2B+page"));
        render(&mut state, 80, 24);
        state.histories.insert(list, json!({"next_cursor":null}));
        // Even before the next frame, a cached hit cannot activate a disabled action.
        state.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left), column: next.x, row: next.y,
            modifiers: KeyModifiers::NONE,
        }, &work);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn pane_adjustment_and_clipping_never_activate_hidden_draft_actions() {
        let (work, requests) = mpsc::channel();
        let mut state = editable();
        state.switch_pane(Pane::Inspect);
        render(&mut state, 48, 18);
        press(&mut state, &work, KeyCode::Right, KeyModifiers::SHIFT);
        assert!(state.pane == Pane::Draft);
        assert!(state.draft().is_none());
        render(&mut state, 48, 18);
        assert!(!state.controls.iter().any(|&(c, _)| c == Control::Editor));
        render(&mut state, 1, 1);
        assert!(state.controls.is_empty());
        press(&mut state, &work, KeyCode::Enter, KeyModifiers::NONE);
        assert!(state.pane == Pane::Draft && state.draft().is_none());
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn rejected_draft_keeps_text_and_old_guards_until_explicit_revision_acceptance() {
        let (work, requests) = mpsc::channel();
        let mut state = editable();
        state.edit();
        state.paste(r#"{"op":"done","task":"task"}"#);
        state.submit(&work);
        let original = next_request(&requests);
        assert_eq!(
            state.list().unwrap()["phases"][0]["items"][0]["status"],
            "pending"
        );
        state.receive(
            Response {
                project: original.project,
                purpose: original.purpose,
                result: Err(Failure {
                    message: "Native revision changed".into(),
                    uncertain: false,
                }),
            },
            &work,
        );
        let mut latest = state.list().unwrap().clone();
        latest["native_revision"] = json!("native-b");
        state.receive(
            Response {
                project: original.project,
                purpose: Purpose::Lists,
                result: Ok(json!({"lists":[latest]})),
            },
            &work,
        );
        assert_eq!(
            state.draft().unwrap().operation.text,
            r#"{"op":"done","task":"task"}"#
        );
        assert_eq!(
            state.draft().unwrap().guards["expected_revision"],
            "native-a"
        );
        state.submit(&work);
        assert!(requests.try_recv().is_err());
        state.accept_revision();
        state.submit(&work);
        let replacement = next_request(&requests).body.unwrap();
        let original = original.body.unwrap();
        assert_eq!(replacement["expected_revision"], "native-b");
        assert_eq!(replacement["operation"], original["operation"]);
        assert_ne!(replacement["operation_id"], original["operation_id"]);
    }

    #[test]
    fn rejected_draft_input_remains_visible_with_feedback_at_40x16() {
        let (work, requests) = mpsc::channel();
        let mut state = editable();
        state.edit();
        let operation = r#"{"op":"done","task":"日本語"}"#;
        state.paste(operation);
        state.submit(&work);
        let request = next_request(&requests);
        state.receive(
            Response {
                project: request.project,
                purpose: request.purpose,
                result: Err(Failure {
                    message: "Native revision changed".into(),
                    uncertain: false,
                }),
            },
            &work,
        );

        let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
        terminal
            .draw(|frame| state.draw(frame, &mut Scene::default()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..16 {
            let mut x = 0_u16;
            while x < 40 {
                let symbol = buffer[(x, y)].symbol();
                screen.push_str(symbol);
                x += unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16;
            }
            screen.push('\n');
        }
        let byte_counter = format!("{}/{} bytes", operation.len(), DRAFT_BYTES);

        assert!(screen.contains(operation), "{screen}");
        assert!(screen.contains(&byte_counter));
        assert!(screen.contains("Rejected/unavailable."));
    }
    #[test]
    fn uncertain_replay_keeps_original_operation_uuid_and_native_guards() {
        let (work, requests) = mpsc::channel();
        let mut state = editable();
        state.edit();
        state.paste(r#"{"op":"block","task":"task","reason":"external dependency"}"#);
        state.submit(&work);
        let request = next_request(&requests);
        state.receive(
            Response {
                project: request.project,
                purpose: request.purpose,
                result: Err(Failure {
                    message: "Connection lost after dispatch".into(),
                    uncertain: true,
                }),
            },
            &work,
        );
        state.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            None,
            &work,
            &mut Clipboard::Memory(String::new()),
        );
        let replay = next_request(&requests);
        assert_eq!(replay.path, request.path);
        assert_eq!(replay.body, request.body);
        assert_eq!(
            state.list().unwrap()["phases"][0]["items"][0]["status"],
            "pending"
        );
        state.receive(Response {
            project: replay.project, purpose: replay.purpose,
            result: Ok(json!({"operation_id":replay.body.as_ref().unwrap()["operation_id"],"outcome":"pending","reason":null})),
        }, &work);
        state.accept_revision();
        state.submit(&work);
        assert_eq!(
            next_request(&requests).body,
            request.body,
            "pending acknowledgement must not authorize a fresh operation UUID"
        );
    }

    #[test]
    fn binding_retry_survives_project_navigation_and_late_acknowledgement() {
        let (work, requests) = mpsc::channel();
        let mut state = editable();
        let original_project = Project {
            max_agents: 16,
            id: state.project.unwrap(),
            name: "Original".into(),
            max_parallel_tasks: 1,
            workspace_binding: Default::default(),
        };
        let other_project = Project {
            max_agents: 16,
            id: Uuid::from_u128(99),
            name: "Other".into(),
            max_parallel_tasks: 1,
            workspace_binding: Default::default(),
        };
        state.sources = vec![json!({"id":Uuid::from_u128(3),"sequence":21})];
        state.accepted_source = Some(Uuid::from_u128(3).to_string());
        state.bind("observe", &work);
        let original = next_request(&requests);
        state.receive(
            Response {
                project: original.project,
                purpose: original.purpose.clone(),
                result: Err(Failure {
                    message: "Response lost after binding dispatch".into(),
                    uncertain: true,
                }),
            },
            &work,
        );
        state.open(&other_project, None, &work);
        requests.try_iter().for_each(drop);
        let retry = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL);
        state.key(retry, None, &work, &mut Clipboard::Memory(String::new()));
        assert!(
            requests.try_recv().is_err(),
            "another project cannot replay the unresolved binding"
        );
        state.open(&original_project, None, &work);
        requests.try_iter().for_each(drop);
        state.key(retry, None, &work, &mut Clipboard::Memory(String::new()));
        let Work::Todo(replayed) = requests
            .try_recv()
            .expect("returning to the project must retain exact binding retry")
        else {
            panic!("expected guarded todo binding retry");
        };
        assert_eq!(replayed.project, original.project);
        assert_eq!(replayed.path, original.path);
        assert_eq!(replayed.body, original.body);
        state.open(&other_project, None, &work);
        requests.try_iter().for_each(drop);
        state.receive(
            Response {
                project: replayed.project,
                purpose: replayed.purpose,
                result: Ok(json!({"id":Uuid::from_u128(4),"active":true,"capability":"observe"})),
            },
            &work,
        );
        state.open(&original_project, None, &work);
        requests.try_iter().for_each(drop);
        state.key(retry, None, &work, &mut Clipboard::Memory(String::new()));
        assert!(
            requests.try_recv().is_err(),
            "late acknowledgement must settle the original project intent"
        );
    }

    #[test]
    fn explicit_reactivation_uses_inactive_binding_revision() {
        let (work, requests) = mpsc::channel();
        let mut state = editable();
        state.bindings[0]["active"] = json!(false);
        state.sources = vec![json!({"id":Uuid::from_u128(3),"sequence":21})];
        state.bind("edit", &work);
        assert!(
            requests.try_recv().is_err(),
            "discovery alone must not grant binding authority"
        );
        state.accepted_source = Some(Uuid::from_u128(3).to_string());
        state.bind("observe", &work);
        let body = next_request(&requests).body.unwrap();
        assert_eq!(body["expected_revision"], 7);
        assert_eq!(body["expected_source_sequence"], 21);
        assert_eq!(body["capability"], "observe");
    }

    #[test]
    fn projection_keeps_exact_task_history_and_latest_absence() {
        use herdr_trackr::todos::{TodoList, TodoLists};
        let first = Uuid::from_u128(10);
        let second = Uuid::from_u128(11);
        let mut observed = super::super::tests::observed_task(10);
        observed.native_source.as_mut().unwrap().todo = Some(herdr_trackr::types::NativeTaskTodo {
            generation_id: "journal-init".into(),
            source_entry_id: "journal-state".into(),
            phases: vec![],
        });
        let make = |id: u128, task: Uuid, current: bool| -> TodoList {
            serde_json::from_value(json!({
                "present":true,"id":Uuid::from_u128(id),"project_id":Uuid::from_u128(1),
                "source_id":Uuid::from_u128(2),"binding_id":Uuid::from_u128(3),"task_id":task,
                "session_id":"shared-session","source_instance_id":Uuid::from_u128(4),
                "branch_id":"shared-branch","generation_id":id.to_string(),"native_revision":id.to_string(),
                "source_sequence":id as u64,"current":current,"synchronization":"live",
                "identity_ambiguous":false,"phases":[]
            })).unwrap()
        };
        let old = make(20, first, false);
        let own_history = make(21, first, false);
        let current = make(22, second, true);
        let mut projection = Projection::default();
        projection.receive(Ok(TodoLists {
            lists: vec![old, own_history.clone(), current.clone()],
        }));
        assert_eq!(projection.list(first).unwrap().id, own_history.id);
        assert_eq!(projection.list(second).unwrap().id, current.id);
        assert!(matches!(
            projection.checklist(&observed),
            Some(Checklist::Native(_))
        ));
        let mut absent = make(24, first, true);
        absent.present = false;
        projection.receive(Ok(TodoLists {
            lists: vec![own_history, current, absent.clone()],
        }));
        assert_eq!(projection.list(first).unwrap(), &absent);
        assert!(
            projection.checklist(&observed).is_none(),
            "authoritative absence must not resurrect journal evidence"
        );
        projection.receive(Err("read unavailable".into()));
        assert_eq!(projection.list(first).unwrap(), &absent);
        assert!(projection.error.is_some());
        projection.receive(Ok(TodoLists { lists: vec![] }));
        assert!(projection.list(first).is_none() && projection.list(second).is_none());
        assert!(projection.error.is_none());
        assert!(matches!(
            projection.checklist(&observed),
            Some(Checklist::Observed(_))
        ));
    }
}
