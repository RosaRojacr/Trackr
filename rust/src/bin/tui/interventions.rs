use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::{Arc, mpsc::Sender},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use herdr_trackr::questions::{
    AskQuestion, AskResult, Question, QuestionAnswer, QuestionSource, QuestionStatus,
};
use herdr_trackr::types::{HumanOutcome, Project, QueueState, Task, TaskKind};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style, Stylize},
    text::Line,
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use serde_json::Value;
use uuid::Uuid;

use super::{
    App, Clipboard,
    input::Input,
    keycaps, menu, menu_layout,
    network::Work,
    view::{self, Geometry, Hit, Target},
};

pub struct ActivitySnapshot {
    pub project: Project,
    pub queue: QueueState,
    pub tasks: Vec<Task>,
    pub managed_agents: Vec<herdr_trackr::types::ManagedAgent>,
    pub task_numbers: Vec<usize>,
    pub generations: Value,
    pub decisions: Value,
}

impl ActivitySnapshot {
    pub(super) fn number_tasks(&mut self, hierarchy: &herdr_trackr::types::HerdrHierarchy, available: bool) {
        let owners = super::TaskOwners {
            project: Some(&self.project),
            managed_agents: &self.managed_agents,
            hierarchy,
            hierarchy_available: available,
        };
        self.task_numbers = super::owner_task_numbers(&self.tasks, |task| owners.current_owner(task));
    }
}

pub struct Activity {
    pub snapshots: Result<Vec<ActivitySnapshot>, String>,
    pub questions: Result<Vec<Question>, String>,
}

pub struct Request {
    pub serial: u64,
    pub key: Uuid,
    pub answer: QuestionAnswer,
}

pub struct Response {
    pub serial: u64,
    pub key: Uuid,
    pub result: Result<Question, super::network::Failure>,
}

pub struct PostponeRequest {
    pub serial: u64,
    pub key: Uuid,
    pub project_id: Uuid,
}

pub struct PostponeResponse {
    pub serial: u64,
    pub key: Uuid,
    pub project_id: Uuid,
    pub result: Result<QueueState, super::network::Failure>,
}

#[derive(Clone)]
struct RouteOption {
    id: String,
    label: String,
    destination: String,
}

#[derive(Clone)]
enum Kind {
    Task,
    WorkspaceGoals { revision: u64 },
    Dialogue {
        questions: Vec<AskQuestion>,
    },
    Route {
        decision_id: Uuid,
        options: Vec<RouteOption>,
    },
}

#[derive(Clone)]
struct Entry {
    key: Uuid,
    project_id: Option<Uuid>,
    recovery: bool,
    project: String,
    title: String,
    body: String,
    status: &'static str,
    kind: Kind,
}

#[derive(Clone, PartialEq, Eq)]
enum Surface {
    Selector,
    Detail(Uuid),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Later,
    Close,
    Select(Uuid),
    Open(Uuid),
    Choice(usize),
    Primary,
    RewriteGoals,
    AutofillGoals,
    Input,
    Reconcile,
    Question(usize),
    Note,
    Information,
    Resize(bool),
    ResizeInformation,
}

#[derive(Default)]
struct AskDraft {
    selected: Vec<usize>,
    custom: Input,
    note: Input,
}

#[derive(Default)]
struct Draft {
    response: Input,
    choice: Option<usize>,
    scroll: u16,
    route_scroll: u16,
    answers: Vec<AskDraft>,
    question_index: usize,
    editing_note: bool,
}

pub(super) struct State {
    entries: Vec<Arc<Entry>>,
    goals_entry: Option<Arc<Entry>>,
    goals_awaiting_open: bool,
    goals_revision: u64,
    goals_choice: Option<(Uuid, u64, bool)>,
    seen: HashSet<Uuid>,
    surface: Option<Surface>,
    pending_open: Option<Uuid>,
    draft_key: Option<Uuid>,
    drafts: HashMap<Uuid, Draft>,
    pub response: Input,
    pub error: String,
    choice: Option<usize>,
    answers: Vec<AskDraft>,
    question_index: usize,
    editing_note: bool,
    information: Input,
    information_area: Rect,
    information_follow_cursor: bool,
    scroll: u16,
    route_scroll: u16,
    max_scroll: u16,
    route_max_scroll: u16,
    title_scroll: u16,
    title_max_scroll: u16,
    title_area: Rect,
    selected: usize,
    focus: Option<Action>,
    // Navigation focuses a field; activation gives its arrows to the text cursor.
    editing: bool,
    // Keep following focus across resize until explicit scrolling.
    reveal_focus: bool,
    option_area: Rect,
    input_follow_cursor: bool,
    hits: Vec<(Rect, Action)>,
    hovered: Option<Rect>,
    pressed: Option<Action>,
    panel: Option<Rect>,
    input_area: Rect,
    input_first: usize,
    cancelled_resize: bool,
    serial: u64,
    request: Option<(u64, Uuid)>,
    postpone: Option<(u64, Uuid, Uuid)>,
    postpone_project: Option<Uuid>,
    uncertain: HashSet<Uuid>,
    refresh_serial: u64,
    minimum_refresh: u64,
    applied_refresh: u64,
    pub scene: super::graphics::Scene,
}

impl Default for State {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            goals_entry: None,
            goals_awaiting_open: false,
            goals_revision: 0,
            goals_choice: None,
            seen: HashSet::new(),
            surface: None,
            pending_open: None,
            draft_key: None,
            drafts: HashMap::new(),
            response: Input::default(),
            error: String::new(),
            choice: None,
            answers: Vec::new(),
            question_index: 0,
            editing_note: false,
            information: Input::default(),
            information_area: Rect::default(),
            information_follow_cursor: false,
            scroll: 0,
            route_scroll: 0,
            max_scroll: 0,
            route_max_scroll: 0,
            title_scroll: 0,
            title_max_scroll: 0,
            title_area: Rect::default(),
            selected: 0,
            focus: None,
            editing: false,
            reveal_focus: false,
            option_area: Rect::default(),
            input_follow_cursor: true,
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            panel: None,
            input_area: Rect::default(),
            input_first: 0,
            cancelled_resize: false,
            serial: 0,
            request: None,
            postpone: None,
            postpone_project: None,
            uncertain: HashSet::new(),
            refresh_serial: 0,
            minimum_refresh: 0,
            applied_refresh: 0,
            scene: super::graphics::Scene::default(),
        }
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}
fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn destination(reference: &Value, snapshot: &ActivitySnapshot) -> String {
    if let Some(id) = reference["task_id"].as_str() {
        let parsed = Uuid::parse_str(id).ok();
        return snapshot.tasks
            .iter()
            .enumerate()
            .find(|(_, task)| Some(task.id) == parsed)
            .map(|(index, task)| format!("Task {} · {}", snapshot.task_numbers[index], task.title))
            .unwrap_or_else(|| format!("Task {id}"));
    }
    "Unavailable task".into()
}

fn collect(question: &Question, snapshots: &[ActivitySnapshot]) -> Entry {
    let snapshot = snapshots
        .iter()
        .find(|snapshot| Some(snapshot.project.id) == question.project_id);
    let project = question.project_id.map_or_else(
        || "No Trackr project".into(),
        |id| {
            snapshot.map_or_else(
                || format!("Project {id}"),
                |snapshot| snapshot.project.name.clone(),
            )
        },
    );
    let mut body = question.intent.clone();
    let mut title = question.title.clone();
    let kind = match &question.source {
        QuestionSource::Omp { .. } | QuestionSource::Recovery { .. } => Kind::Dialogue {
            questions: question.questions.clone(),
        },
        QuestionSource::PromptUserToCompleteTask { task_id, .. } => {
            if let Some(task) = snapshots
                .iter()
                .flat_map(|snapshot| &snapshot.tasks)
                .find(|task| task.id == *task_id)
            {
                title.clone_from(&task.title);
                body = task.description.clone().unwrap_or_default();
            } else {
                let prompt = question
                    .questions
                    .first()
                    .map_or(question.intent.as_str(), |item| item.question.as_str());
                body = prompt
                    .strip_prefix(&question.title)
                    .and_then(|rest| {
                        rest.strip_prefix("\n\n")
                            .or_else(|| rest.is_empty().then_some(rest))
                    })
                    .unwrap_or(prompt)
                    .to_owned();
            }
            Kind::Task
        }
        QuestionSource::Routing { decision_id } => {
            if !question.questions.is_empty() {
                body.clear();
                for item in &question.questions {
                    if !body.is_empty() {
                        body.push_str("\n\n");
                    }
                    body.push_str(&item.question);
                }
            }
            let decision_key = decision_id.to_string();
            let decision = snapshot.and_then(|snapshot| {
                array(&snapshot.decisions, "decisions")
                    .iter()
                    .find(|decision| text(decision, "id") == decision_key)
            });
            let options = question
                .choices
                .iter()
                .map(|choice| {
                    let target = decision.and_then(|decision| {
                        decision
                            .pointer("/context/options")
                            .and_then(Value::as_array)
                            .and_then(|options| {
                                options
                                    .iter()
                                    .find(|option| text(option, "id") == choice.id)
                            })
                            .map(|option| &option["target"])
                    });
                    let details = target
                        .zip(snapshot)
                        .map(|(target, snapshot)| {
                            destination(target, snapshot)
                        })
                        .or_else(|| {
                            question
                                .questions
                                .iter()
                                .flat_map(|question| &question.options)
                                .find(|option| option.label == choice.label)
                                .and_then(|option| option.description.clone())
                        })
                        .unwrap_or_else(|| {
                            if choice.id != "normal" {
                                return choice.id.clone();
                            }
                            match snapshot {
                                Some(snapshot) => {
                                    snapshot
                                        .tasks
                                        .iter()
                                        .enumerate()
                                        .find(|(_, task)| {
                                            task.status == herdr_trackr::types::Status::Todo
                                        })
                                        .map(|(index, task)| {
                                            format!(
                                                "Continue to Task {} · {}",
                                                snapshot.task_numbers[index],
                                                task.title
                                            )
                                        })
                                        .unwrap_or_else(|| {
                                            "Finish the queue · no tasks left".into()
                                        })
                                }
                                None => "Continue normally".into(),
                            }
                        });
                    RouteOption {
                        id: choice.id.clone(),
                        label: choice.label.clone(),
                        destination: details,
                    }
                })
                .collect();
            Kind::Route {
                decision_id: *decision_id,
                options,
            }
        }
    };
    let status = if snapshot.is_some_and(|snapshot| !snapshot.queue.playing)
    {
        "Queue paused"
    } else {
        match &kind {
            Kind::WorkspaceGoals { .. } => "Awaiting decision",
            Kind::Task => "Awaiting completion",
            Kind::Dialogue { .. } => "Awaiting answer",
            Kind::Route { .. } => "Awaiting decision",
        }
    };
    Entry {
        key: question.id,
        project_id: question.project_id,
        recovery: matches!(question.source, QuestionSource::Recovery { .. }),
        project,
        title,
        body,
        status,
        kind,
    }
}

impl State {
    pub(super) fn clear_button_press(&mut self) {
        self.pressed = None;
    }

    pub fn has_pending(&self) -> bool {
        !self.entries.is_empty()
    }
    pub fn project_pending(&self, project_id: Option<Uuid>) -> bool {
        self.entries
            .iter()
            .any(|entry| project_id.is_some() && entry.project_id == project_id)
    }
    pub fn modal(&self) -> bool {
        matches!(self.surface, Some(Surface::Selector | Surface::Detail(_)))
    }
    pub fn animation_active(&self) -> bool {
        self.modal()
            && ((self.editing && self.editable() && matches!(self.focus, Some(Action::Input | Action::Note)))
                || self.hits.iter().any(|(rect, action)| {
                    !matches!(
                        action,
                        Action::Input | Action::Note | Action::Information | Action::Close
                    ) && (self.hovered == Some(*rect)
                        || (self.focus.as_ref() == Some(action)
                            && !matches!(action, Action::Choice(_) | Action::Select(_))))
                }))
    }
    pub fn indicator_bright(&self, _elapsed_ms: u128) -> bool {
        true
    }
    pub fn next_refresh(&mut self) -> u64 {
        self.refresh_serial = self.refresh_serial.wrapping_add(1);
        self.refresh_serial
    }
    fn remove_goals_entry(&mut self) {
        let Some(entry) = self.goals_entry.take() else { return; };
        self.goals_awaiting_open = false;
        self.entries.retain(|item| item.key != entry.key);
        self.seen.remove(&entry.key);
        self.drafts.remove(&entry.key);
        self.goals_choice = None;
        if self.pending_open == Some(entry.key) { self.pending_open = None; }
        if self.surface == Some(Surface::Detail(entry.key)) || self.entries.is_empty() {
            self.surface = None;
            self.editing = false;
            self.clear_geometry();
        }
        if self.draft_key == Some(entry.key) { self.draft_key = None; }
        self.selected = self.selected.min(self.entries.len().saturating_sub(1));
    }

    pub(super) fn reset_goals_review(&mut self) {
        self.remove_goals_entry();
        self.goals_revision = 0;
    }

    pub(super) fn goals_saved(&mut self, id: Uuid, revision: u64) {
        self.goals_revision = self.goals_revision.max(revision);
        if self.goals_entry.as_ref().is_some_and(|entry| entry.project_id == Some(id)
            && matches!(entry.kind, Kind::WorkspaceGoals { revision: old } if old < revision))
        {
            self.remove_goals_entry();
        }
    }

    pub(super) fn review_goals(&mut self, project: &Project, review: herdr_trackr::types::WorkspaceGoalReview) -> bool {
        if review.revision < self.goals_revision { return false; }
        self.goals_revision = review.revision;
        if !review.decision_required {
            let changed = self.goals_entry.is_some();
            self.remove_goals_entry();
            return changed;
        }
        if self.goals_entry.as_ref().is_some_and(|entry| entry.project_id == Some(project.id)
            && matches!(entry.kind, Kind::WorkspaceGoals { revision } if revision == review.revision))
        {
            return false;
        }
        self.remove_goals_entry();
        let key = Uuid::new_v4();
        let reason = review.reason.as_deref().unwrap_or("The workspace goals need clarification.");
        let entry = Arc::new(Entry {
            key,
            project_id: Some(project.id),
            recovery: false,
            project: project.name.clone(),
            title: "Review workspace goals".into(),
            body: format!("{} is paused. {reason}\n\nRewrite the goals or auto-fill them from the task graph.", project.name),
            status: "Queue paused",
            kind: Kind::WorkspaceGoals { revision: review.revision },
        });
        self.goals_entry = Some(Arc::clone(&entry));
        self.entries.push(entry);
        self.seen.insert(key);
        self.goals_awaiting_open = true;
        true
    }

    pub(super) fn take_goals_choice(&mut self) -> Option<(Uuid, u64, bool)> {
        self.goals_choice.take()
    }

    pub fn refresh(&mut self, serial: u64, questions: &[Question], snapshots: &[ActivitySnapshot]) {
        if serial < self.minimum_refresh || serial < self.applied_refresh {
            return;
        }
        self.applied_refresh = serial;
        let mut unique = HashSet::new();
        self.entries = questions
            .iter()
            .filter(|question| {
                question.status == QuestionStatus::Pending && unique.insert(question.id)
            })
            .map(|question| collect(question, snapshots))
            .map(Arc::new)
            .collect();
        if let Some(entry) = &self.goals_entry {
            unique.insert(entry.key);
            self.entries.push(Arc::clone(entry));
        }
        if self.surface == Some(Surface::Selector) {
            if let Some(Action::Select(id) | Action::Open(id)) = self.focus
                && let Some(index) = self.entries.iter().position(|entry| entry.key == id)
            {
                self.selected = index;
            } else {
                self.selected = self.selected.min(self.entries.len().saturating_sub(1));
            }
        }
        self.seen.retain(|key| unique.contains(key));
        self.uncertain.retain(|key| unique.contains(key));
        self.drafts.retain(|key, _| unique.contains(key));
        if self
            .pending_open
            .as_ref()
            .is_some_and(|key| !unique.contains(key))
        {
            self.pending_open = None;
        }
        let newest = self
            .entries
            .iter()
            .find(|entry| !self.seen.contains(&entry.key))
            .map(|entry| entry.key.clone());
        self.seen.extend(unique);
        let resolved_visible = matches!(&self.surface, Some(Surface::Detail(key))
            if !self.entries.iter().any(|entry| &entry.key == key));
        if resolved_visible {
            self.dismiss();
            self.draft_key = None;
            self.response = Input::default();
            self.answers.clear();
        }
        if self.entries.is_empty() {
            self.dismiss();
        }
        if !resolved_visible && self.surface.is_none() && self.pending_open.is_none() {
            self.pending_open = newest;
        }
    }
    fn open_pending(&mut self) {
        if self.surface.is_none()
            && self.request.is_none()
            && self.postpone.is_none()
            && let Some(key) = self.pending_open.take().or_else(|| {
                self.goals_entry.as_ref().filter(|_| self.goals_awaiting_open).map(|entry| entry.key)
            })
        {
            self.open_key(key);
        }
    }
    pub fn open(&mut self) {
        self.pending_open = None;
        match self.entries.len() {
            0 => {}
            1 => self.open_key(self.entries[0].key.clone()),
            _ => {
                self.surface = Some(Surface::Selector);
                self.editing = false;
                self.selected = 0;
                self.focus = Some(Action::Select(self.entries[0].key));
                self.clear_geometry();
            }
        }
    }
    pub fn open_decision(&mut self, id: &str, project_id: Option<Uuid>) -> bool {
        if let Some(key) = self
            .entries
            .iter()
            .find(|entry| {
                entry.project_id == project_id
                    && matches!(&entry.kind, Kind::Route { decision_id, .. } if Some(*decision_id) == Uuid::parse_str(id).ok())
            })
            .map(|entry| entry.key.clone())
        {
            self.open_key(key);
            true
        } else {
            false
        }
    }
    fn open_key(&mut self, key: Uuid) {
        self.cancel_input_resize();
        if !self.entries.iter().any(|entry| entry.key == key)
            || self.request.is_some()
            || self.postpone.is_some()
        {
            return;
        }
        self.pending_open = None;
        if self.goals_entry.as_ref().is_some_and(|entry| entry.key == key) {
            self.goals_awaiting_open = false;
        }
        self.editing = false;
        if self.draft_key.as_ref() == Some(&key) {
            self.surface = Some(Surface::Detail(key));
            self.focus = self.initial_focus();
            self.reveal_focus = true;
            self.clear_geometry();
            return;
        }
        if let Some(previous) = self.draft_key.take()
            && self.entries.iter().any(|entry| entry.key == previous)
        {
            self.drafts.insert(
                previous,
                Draft {
                    response: std::mem::take(&mut self.response),
                    choice: self.choice,
                    scroll: self.scroll,
                    route_scroll: self.route_scroll,
                    answers: std::mem::take(&mut self.answers),
                    question_index: self.question_index,
                    editing_note: self.editing_note,
                },
            );
        }
        let draft = self.drafts.remove(&key);
        self.draft_key = Some(key.clone());
        self.error = if self.uncertain.contains(&key) {
            "Response unconfirmed. Trackr did not retry. Refresh and check the result before choosing Reconciled.".into()
        } else {
            String::new()
        };
        self.surface = Some(Surface::Detail(key));
        self.response = Input::default();
        self.choice = None;
        self.route_scroll = 0;
        self.title_scroll = 0;
        self.input_first = 0;
        self.input_follow_cursor = true;
        self.question_index = 0;
        self.editing_note = false;
        self.answers = match self.current().map(|entry| &entry.kind) {
            Some(Kind::Dialogue { questions, .. }) => {
                questions.iter().map(|_| AskDraft::default()).collect()
            }
            _ => Vec::new(),
        };
        self.scroll = if self
            .current()
            .is_some_and(|entry| matches!(entry.kind, Kind::Dialogue { .. }))
        {
            u16::MAX
        } else {
            0
        };
        self.reveal_focus = true;
        if let Some(draft) = draft {
            self.response = draft.response;
            self.choice = draft.choice;
            self.scroll = draft.scroll;
            self.route_scroll = draft.route_scroll;
            self.answers = draft.answers;
            self.question_index = draft.question_index;
            self.editing_note = draft.editing_note;
        }
        self.sync_answer_editor();
        self.information = self
            .current()
            .filter(|entry| matches!(entry.kind, Kind::Task))
            .map_or_else(Input::default, |entry| {
                let mut input = Input::new(if entry.body.is_empty() {
                    entry.title.clone()
                } else {
                    format!("{}\n\n{}", entry.title, entry.body)
                });
                input.cursor = 0;
                input
            });
        self.information_follow_cursor = false;
        self.focus = self.initial_focus();
        self.clear_geometry();
    }
    pub fn dismiss(&mut self) {
        self.pending_open = None;
        self.surface = None;
        self.editing = false;
        self.clear_geometry();
    }
    fn clear_geometry(&mut self) {
        self.cancel_input_resize();
        self.hits.clear();
        self.hovered = None;
        self.panel = None;
        self.input_area = Rect::default();
        self.information_area = Rect::default();
        self.title_area = Rect::default();
        self.option_area = Rect::default();
    }
    pub fn cancel_input_resize(&mut self) {
        self.cancelled_resize |= self.response.cancel_resize();
        self.cancelled_resize |= self.information.cancel_resize();
        for draft in self.drafts.values_mut() {
            draft.response.cancel_resize();
            for answer in &mut draft.answers {
                answer.custom.cancel_resize();
                answer.note.cancel_resize();
            }
        }
        for answer in &mut self.answers {
            answer.custom.cancel_resize();
            answer.note.cancel_resize();
        }
    }

    pub fn resize(&mut self) {
        self.information.invalidate_expansion_viewport();
        self.response.invalidate_expansion_viewport();
        for draft in self.drafts.values_mut() {
            draft.response.invalidate_expansion_viewport();
        }
        for answer in self.answers.iter_mut().chain(
            self.drafts
                .values_mut()
                .flat_map(|draft| draft.answers.iter_mut()),
        ) {
            answer.custom.invalidate_expansion_viewport();
            answer.note.invalidate_expansion_viewport();
        }
        self.input_follow_cursor = true;
        self.reveal_focus = true;
        self.clear_geometry();
    }

    fn current(&self) -> Option<&Entry> {
        let Some(Surface::Detail(key)) = &self.surface else {
            return None;
        };
        self.entries
            .iter()
            .find(|entry| &entry.key == key)
            .map(AsRef::as_ref)
    }
    fn editable(&self) -> bool {
        self.request.is_none()
            && self.postpone.is_none()
            && self.current().is_some_and(|entry| {
                !self.uncertain.contains(&entry.key) && matches!(entry.kind, Kind::Task | Kind::Dialogue { .. })
            })
    }
    fn input_limit(&self) -> usize {
        match self.current().map(|entry| &entry.kind) {
            Some(Kind::Dialogue { .. }) => 64 * 1024,
            _ => 5_000,
        }
    }
    pub fn paste(&mut self, text: &str) {
        if self.editable() && self.modal()
            && !matches!(self.focus, Some(Action::Information | Action::ResizeInformation | Action::Resize(_)))
        {
            let limit = self.input_limit();
            self.response.insert(text, limit, true);
            self.editing = true;
            self.focus = Some(if self.editing_note {
                Action::Note
            } else {
                Action::Input
            });
            self.input_follow_cursor = true;
            self.error.clear();
        }
    }
    fn save_answer_input(&mut self) {
        if let Some(draft) = self.answers.get_mut(self.question_index) {
            let input = if self.editing_note {
                &mut draft.note
            } else {
                &mut draft.custom
            };
            *input = std::mem::take(&mut self.response);
        }
    }

    fn restore_answer_input(&mut self) {
        if let Some(draft) = self.answers.get_mut(self.question_index) {
            self.response = std::mem::take(if self.editing_note {
                &mut draft.note
            } else {
                &mut draft.custom
            });
        }
    }

    fn custom_selected(&self) -> bool {
        self.question().is_some_and(|question| {
            question.allow_custom_input && self.selected_option(question.options.len())
        })
    }

    fn sync_answer_editor(&mut self) {
        if self.question().is_some() {
            let note = !self.custom_selected();
            if self.editing_note != note {
                self.save_answer_input();
                self.editing_note = note;
                self.restore_answer_input();
                self.input_first = 0;
            }
        }
    }

    fn focus_input(&mut self, note: bool) {
        if !self.editable() || (note && self.answers.is_empty()) {
            return;
        }
        let note = if self.question().is_some() {
            !self.custom_selected()
        } else {
            note
        };
        if self.editing_note != note {
            self.save_answer_input();
            self.editing_note = note;
            self.restore_answer_input();
            self.input_first = 0;
        }
        let action = if note { Action::Note } else { Action::Input };
        if let Some((area, _)) = self.hits.iter().find(|(_, hit)| *hit == action) {
            self.input_area = *area;
        }
        self.focus = Some(action);
        self.editing = true;
        self.input_follow_cursor = true;
        self.reveal_focus = true;
    }

    fn question(&self) -> Option<&AskQuestion> {
        match &self.current()?.kind {
            Kind::Dialogue { questions, .. } => questions.get(self.question_index),
            _ => None,
        }
    }

    fn selected_option(&self, index: usize) -> bool {
        if self.question().is_some() {
            self.answers
                .get(self.question_index)
                .is_some_and(|draft| draft.selected.contains(&index))
        } else {
            self.choice == Some(index)
        }
    }
    fn primary_enabled(&self) -> bool {
        let Some(entry) = self.current() else {
            return false;
        };
        if self.request.is_some() || self.postpone.is_some() || self.uncertain.contains(&entry.key)
        {
            return false;
        }
        match &entry.kind {
            Kind::WorkspaceGoals { .. } => false,
            Kind::Task => true,
            Kind::Dialogue { questions, .. } => {
                questions.len() == self.answers.len()
                    && questions.iter().zip(&self.answers).enumerate().all(
                        |(index, (question, draft))| {
                            let custom = if index == self.question_index && !self.editing_note {
                                &self.response.text
                            } else {
                                &draft.custom.text
                            };
                            if question.allow_custom_input
                                && draft.selected.contains(&question.options.len())
                            {
                                !custom.trim().is_empty()
                            } else {
                                question.multi
                                    || draft.selected.iter().any(|&i| i < question.options.len())
                            }
                        },
                    )
            }
            Kind::Route { options, .. } => self.choice.is_some_and(|index| index < options.len()),
        }
    }

    fn primary(&mut self, work: &Sender<Work>) {
        if !self.primary_enabled() {
            return;
        }
        let Some(Surface::Detail(key)) = &self.surface else {
            return;
        };
        let Some(entry) = self.entries.iter().find(|entry| entry.key == *key).cloned() else {
            return;
        };
        if self.uncertain.contains(&entry.key) {
            return;
        }
        let answer = match &entry.kind {
            Kind::WorkspaceGoals { .. } => return,
            Kind::Task => QuestionAnswer::PromptUserToCompleteTask {
                outcome: HumanOutcome::Finished,
                response: (!self.response.text.trim().is_empty())
                    .then(|| self.response.text.clone()),
            },
            Kind::Dialogue { questions, .. } => {
                self.save_answer_input();
                let mut results = Vec::with_capacity(questions.len());
                for (question, draft) in questions.iter().zip(&self.answers) {
                    let custom_selected = question.allow_custom_input
                        && draft.selected.contains(&question.options.len());
                    results.push(AskResult {
                        id: question.id.clone(),
                        selected_options: question
                            .options
                            .iter()
                            .enumerate()
                            .filter(|(index, _)| draft.selected.contains(index))
                            .map(|(_, option)| option.label.clone())
                            .collect(),
                        custom_input: (custom_selected && !draft.custom.text.trim().is_empty())
                            .then(|| draft.custom.text.clone()),
                        note: (!custom_selected && !draft.note.text.trim().is_empty())
                            .then(|| draft.note.text.clone()),
                        timed_out: None,
                    });
                }
                self.restore_answer_input();
                QuestionAnswer::Submit { results }
            }
            Kind::Route { options, .. } => {
                let Some(option) = self.choice.and_then(|choice| options.get(choice)) else {
                    self.error = "Select an option before confirming the decision.".into();
                    return;
                };
                QuestionAnswer::Routing {
                    choice: option.id.clone(),
                }
            }
        };
        self.submit(entry.key, answer, work);
    }

    fn submit(&mut self, key: Uuid, answer: QuestionAnswer, work: &Sender<Work>) {
        if self.request.is_some() || self.postpone.is_some() || self.uncertain.contains(&key) {
            return;
        }
        self.serial = self.serial.wrapping_add(1);
        let serial = self.serial;
        if work
            .send(Work::Intervention(Request {
                serial,
                key,
                answer,
            }))
            .is_err()
        {
            self.error = "The network worker stopped. Nothing was sent. Restart the dashboard.".into();
            return;
        }
        self.request = Some((serial, key));
        self.minimum_refresh = self.refresh_serial.saturating_add(1);
        self.error.clear();
    }
    pub fn receive(&mut self, response: Response) -> bool {
        if !self
            .request
            .as_ref()
            .is_some_and(|(serial, key)| *serial == response.serial && key == &response.key)
        {
            return false;
        }
        self.request = None;
        self.minimum_refresh = self.refresh_serial.saturating_add(1);
        match response.result {
            Ok(question) => {
                if question.id != response.key || question.status == QuestionStatus::Pending {
                    self.uncertain.insert(response.key);
                    self.error = "Trackr could not confirm that this question was resolved. Refresh and check before choosing Reconciled.".into();
                    return true;
                }
                self.entries.retain(|entry| entry.key != response.key);
                self.drafts.remove(&response.key);
                self.uncertain.remove(&response.key);
                if matches!(self.surface, Some(Surface::Detail(id)) if id == response.key)
                    || self.entries.is_empty()
                {
                    self.dismiss();
                }
            }
            Err(failure) => {
                if failure.uncertain {
                    self.uncertain.insert(response.key.clone());
                }
                if self
                    .current()
                    .is_some_and(|entry| entry.key == response.key)
                {
                    self.error = if failure.uncertain {
                        format!(
                            "{} Response unconfirmed. Trackr did not retry. Refresh and check the result before choosing Reconciled.",
                            failure.message
                        )
                    } else {
                        failure.message
                    };
                }
            }
        }
        true
    }
    fn postpone(&mut self, work: &Sender<Work>) {
        let Some(entry) = self.current() else {
            self.dismiss();
            return;
        };
        if entry.recovery || !matches!(entry.kind, Kind::Task | Kind::Dialogue { .. }) {
            self.dismiss();
            return;
        }
        if self.request.is_some() || self.postpone.is_some() {
            return;
        }
        let key = entry.key;
        let Some(project_id) = entry.project_id.or(self.postpone_project) else {
            self.error = "Select a project before pausing its queue.".into();
            return;
        };
        self.serial = self.serial.wrapping_add(1);
        let serial = self.serial;
        if work
            .send(Work::Postpone(PostponeRequest {
                serial,
                key,
                project_id,
            }))
            .is_err()
        {
            self.error = "The network worker stopped. No pause request was sent. Restart the dashboard.".into();
            return;
        }
        self.postpone = Some((serial, key, project_id));
        self.error.clear();
    }

    pub fn receive_postponed(&mut self, response: &PostponeResponse) -> bool {
        if self.postpone != Some((response.serial, response.key, response.project_id)) {
            return false;
        }
        self.postpone = None;
        match &response.result {
            Ok(queue) if !queue.playing => {
                if self.surface == Some(Surface::Detail(response.key)) {
                    self.dismiss();
                }
            }
            Ok(_) => {
                self.error =
                    "The queue is still playing. You can keep editing your draft.".into()
            }
            Err(failure) => self.error.clone_from(&failure.message),
        }
        true
    }

    fn information_key(&mut self, key: KeyEvent, clipboard: &mut Clipboard) {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'C' | 'x' | 'X'))
        {
            if let Some(text) = self.information.selected_text()
                && let Err(error) = clipboard.copy(&text)
            {
                self.error = error;
            }
            return;
        }
        if matches!(key.code, KeyCode::Up | KeyCode::Down) {
            self.information.move_vertical_selecting(
                key.code == KeyCode::Down,
                self.information_area.width.max(1) as usize,
                key.modifiers.contains(KeyModifiers::SHIFT),
            );
        } else if matches!(
            key.code,
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End
        ) || (key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('a' | 'A')))
        {
            self.information.key(key, usize::MAX, true);
        } else {
            return;
        }
        self.information_follow_cursor = true;
    }
    fn action(&mut self, action: Action, work: &Sender<Work>) {
        match action {
            Action::RewriteGoals | Action::AutofillGoals => {
                if let Some(Entry { project_id: Some(id), kind: Kind::WorkspaceGoals { revision }, .. }) = self.current() {
                    self.goals_choice = Some((*id, *revision, action == Action::AutofillGoals));
                }
            }
            Action::Later => self.postpone(work),
            Action::Close => self.dismiss(),
            Action::Select(key) | Action::Open(key) => self.open_key(key),
            Action::Choice(index)
                if self.request.is_none()
                    && self.postpone.is_none()
                    && self
                        .current()
                        .is_some_and(|entry| !self.uncertain.contains(&entry.key)) =>
            {
                if let Some(question) = self.question() {
                    let other = question.options.len();
                    if index >= other + usize::from(question.allow_custom_input) {
                        return;
                    }
                    let multi = question.multi;
                    self.save_answer_input();
                    let draft = &mut self.answers[self.question_index];
                    if !multi {
                        draft.selected.clear();
                        draft.selected.push(index);
                    } else if index == other {
                        if draft.selected.contains(&other) {
                            draft.selected.retain(|selected| *selected != other);
                        } else {
                            draft.selected.push(other);
                        }
                    } else {
                        draft.selected.retain(|selected| *selected != other);
                        if draft.selected.contains(&index) {
                            draft.selected.retain(|selected| *selected != index);
                        } else {
                            draft.selected.push(index);
                        }
                    }
                    self.editing_note = !self.custom_selected();
                    self.restore_answer_input();
                    self.input_first = 0;
                } else {
                    self.choice = Some(index);
                }
                self.focus = Some(Action::Choice(index));
                self.editing = false;
                self.reveal_focus = true;
                self.error.clear();
            }
            Action::Question(index) if self.editable() => {
                if let Some(Kind::Dialogue { questions, .. }) =
                    self.current().map(|entry| &entry.kind)
                    && index < questions.len()
                    && index != self.question_index
                {
                    let forward = index > self.question_index;
                    self.editing = false;
                    self.save_answer_input();
                    self.question_index = index;
                    self.restore_answer_input();
                    self.scroll = u16::MAX;
                    self.sync_answer_editor();
                    self.title_scroll = 0;
                    let on_stepper = matches!(self.focus, Some(Action::Question(_)));
                    self.focus = self.initial_focus();
                    self.reveal_focus = true;
                    self.clear_geometry();
                    if on_stepper {
                        self.focus = Some(Action::Question(if (forward && index + 1 < self.answers.len()) || index == 0 {
                            index + 1
                        } else {
                            index - 1
                        }));
                    }
                }
            }
            Action::Input => self.focus_input(false),
            Action::Note => self.focus_input(true),
            Action::Resize(note) if self.editable() => {
                self.focus = Some(Action::Resize(note));
                self.response.focus_resize();
            }
            Action::ResizeInformation => {
                self.focus = Some(Action::ResizeInformation);
                self.information.focus_resize();
            }
            Action::Information => {
                self.focus = Some(Action::Information);
                self.editing = true;
                self.information_follow_cursor = false;
            }
            Action::Primary => self.primary(work),
            Action::Reconcile
                if self.request.is_none() && self.postpone.is_none()
                    && self.applied_refresh >= self.minimum_refresh =>
            {
                if let Some(entry) = self.current() {
                    let key = entry.key.clone();
                    self.uncertain.remove(&key);
                    self.error.clear();
                }
            }
            _ => {}
        }
    }
    fn option_count(&self) -> usize {
        match self.current().map(|entry| &entry.kind) {
            Some(Kind::Dialogue { questions, .. }) => {
                questions.get(self.question_index).map_or(0, |question| {
                    question.options.len() + usize::from(question.allow_custom_input)
                })
            }
            Some(Kind::Route { options, .. }) => options.len(),
            _ => 0,
        }
    }

    fn initial_focus(&self) -> Option<Action> {
        if self.current().is_some_and(|entry| matches!(entry.kind, Kind::WorkspaceGoals { .. })) {
            return Some(Action::RewriteGoals);
        }
        if self
            .current()
            .is_some_and(|entry| matches!(entry.kind, Kind::Task))
        {
            return Some(Action::Information);
        }
        let count = self.option_count();
        if count > 0 {
            let selected = self
                .answers
                .get(self.question_index)
                .and_then(|draft| draft.selected.first().copied())
                .or(self.choice);
            Some(Action::Choice(selected.unwrap_or(0).min(count - 1)))
        } else if self.editable() {
            Some(if self.editing_note {
                Action::Note
            } else {
                Action::Input
            })
        } else {
            None
        }
    }

    fn navigate_options(&mut self, down: bool) -> bool {
        let count = self.option_count();
        if count == 0
            || self.request.is_some()
            || self.postpone.is_some()
            || self
                .current()
                .is_some_and(|entry| self.uncertain.contains(&entry.key))
        {
            return false;
        }
        let index = match self.focus {
            Some(Action::Choice(index)) if down && index + 1 < count => index + 1,
            Some(Action::Choice(index)) if !down && index > 0 => index - 1,
            _ => return false,
        };
        self.focus = Some(Action::Choice(index));
        self.reveal_focus = true;
        true
    }

    // Previous/Next are the two mouse endpoints of one question stepper. Its
    // keyboard target spans its enabled endpoints; Enter presses the lit one.
    fn focus_hits(&self) -> impl Iterator<Item = (Rect, Action)> + Clone + '_ {
        let mut stepper: Option<(Rect, Action)> = None;
        for &(rect, action) in &self.hits {
            if matches!(action, Action::Question(_)) && !rect.is_empty() {
                stepper = Some(match stepper {
                    Some((area, target)) => (
                        area.union(rect),
                        if self.focus == Some(target) { target } else { action },
                    ),
                    None => (rect, action),
                });
            }
        }
        self.hits.iter().filter_map(move |&(rect, action)| {
            if rect.is_empty() {
                None
            } else if matches!(action, Action::Question(_)) {
                stepper.filter(|&(_, target)| target == action)
            } else {
                Some((rect, action))
            }
        })
    }

    fn set_focus(&mut self, action: Action) {
        self.editing = false;
        self.focus = Some(action);
        if let Action::Select(id) = action
            && let Some(index) = self.entries.iter().position(|entry| entry.key == id)
        {
            self.selected = index;
        }
        self.reveal_focus = true;
    }

    fn navigate_direction(&mut self, key: KeyEvent) -> bool {
        if self.editing || !key.modifiers.is_empty()
            || !matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down)
        {
            return false;
        }
        let target = {
            let mut hits = self.focus_hits();
            let current = hits.clone().position(|(_, action)| Some(action) == self.focus);
            view::directional_index(hits.clone().map(|(rect, _)| rect), current, key.code)
                .and_then(|index| hits.nth(index))
        };
        if let Some((_, action)) = target {
            self.set_focus(action);
        }
        true
    }

    fn tab_focus(&mut self, backwards: bool) {
        let target = {
            let mut hits = self.focus_hits();
            let count = hits.clone().count();
            if count == 0 {
                return;
            }
            let current = hits.clone().position(|(_, action)| Some(action) == self.focus);
            let next = match (current, backwards) {
                (Some(index), true) => (index + count - 1) % count,
                (Some(index), false) => (index + 1) % count,
                (None, true) => count - 1,
                (None, false) => 0,
            };
            hits.nth(next)
        };
        if let Some((_, action)) = target {
            self.set_focus(action);
        }
    }

    fn move_queue_cursor(&mut self, down: bool, distance: usize) {
        if self.request.is_some() || self.postpone.is_some() {
            return;
        }
        self.selected = if down {
            self.selected.saturating_add(distance).min(self.entries.len().saturating_sub(1))
        } else {
            self.selected.saturating_sub(distance)
        };
        self.focus = self.entries.get(self.selected).map(|entry| Action::Select(entry.key));
    }

    pub fn key(&mut self, key: KeyEvent, work: &Sender<Work>, clipboard: &mut Clipboard) -> bool {
        if self.surface.is_none() {
            return false;
        }
        self.cancelled_resize |= self.response.resizing() || self.information.resizing();
        let resizing = self.information.resize_focused() || self.response.resize_focused();
        if matches!(self.focus, Some(Action::Information | Action::ResizeInformation))
            && self.information.resize_key(key)
        {
            self.information_follow_cursor = false;
            return true;
        }
        if self.editable()
            && matches!(self.focus, Some(Action::Input | Action::Note | Action::Resize(_)))
            && self.response.resize_key(key)
        {
            self.input_follow_cursor = false;
            return true;
        }
        self.cancel_input_resize();
        if key.code == KeyCode::Esc {
            if self.editing || resizing {
                self.editing = false;
            } else {
                self.dismiss();
            }
            return true;
        }
        if self.navigate_direction(key) {
            return true;
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.tab_focus(key.code == KeyCode::BackTab);
            return true;
        }
        if !self.editing && matches!(key.code, KeyCode::Enter | KeyCode::Char(' ')) {
            if let Some(action) = self.focus
                && self.hits.iter().any(|(rect, hit)| !rect.is_empty() && *hit == action)
            {
                self.action(action, work);
            }
            return true;
        }
        if self.surface == Some(Surface::Selector) {
            if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                let page = self.hits.iter().filter(|(_, hit)| matches!(hit, Action::Select(_))).count();
                if page != 0 {
                    self.move_queue_cursor(key.code == KeyCode::PageDown, page);
                }
            }
            return true;
        }
        if let Some(forward) = view::selector_adjustment(key)
            && matches!(self.focus, Some(Action::Question(_)))
        {
            let index = if forward {
                self.question_index.checked_add(1)
            } else {
                self.question_index.checked_sub(1)
            };
            if let Some(action) = index.map(Action::Question)
                && self.hits.iter().any(|(_, hit)| *hit == action)
            {
                self.action(action, work);
            }
            return true;
        }
        if key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('n' | 'N'))
            && !self.answers.is_empty()
        {
            self.action(Action::Note, work);
            return true;
        }
        if key.modifiers.contains(KeyModifiers::ALT) && self.question().is_some() {
            match key.code {
                KeyCode::Left => self.action(
                    Action::Question(self.question_index.saturating_sub(1)),
                    work,
                ),
                KeyCode::Right => self.action(Action::Question(self.question_index + 1), work),
                _ => {}
            }
            return true;
        }
        if Input::expansion_key(key) {
            if self.focus == Some(Action::Information) {
                if let Some(first) = self
                    .information
                    .toggle_expanded_at(usize::from(self.scroll))
                {
                    self.scroll = first.min(usize::from(u16::MAX)) as u16;
                }
                self.information_follow_cursor = false;
            } else if self.editable() && matches!(self.focus, Some(Action::Input | Action::Note)) {
                let was_expanded = self.response.expanded;
                self.input_follow_cursor =
                    if let Some(first) = self.response.toggle_expanded_at(self.input_first) {
                        self.input_first = first;
                        false
                    } else {
                        was_expanded
                    };
            }
            return true;
        }
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            let page = if self.option_area.is_empty() { 8 } else { self.option_area.height.min(8) };
            let (scroll, maximum) = if matches!(
                self.current().map(|entry| &entry.kind),
                Some(Kind::Route { .. })
            )
            {
                (&mut self.route_scroll, self.route_max_scroll)
            } else {
                (&mut self.scroll, self.max_scroll)
            };
            *scroll = if key.code == KeyCode::PageUp {
                scroll.saturating_sub(page)
            } else {
                scroll.saturating_add(page).min(maximum)
            };
            self.reveal_focus = false;
            self.information_follow_cursor = false;
            return true;
        }
        if matches!(self.focus, Some(Action::Information | Action::ResizeInformation))
            && !(key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('s' | 'S')))
        {
            self.information_key(key, clipboard);
            return true;
        }
        self.input_follow_cursor = true;
        let input_limit = self.input_limit();
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('s' | 'S') => self.primary(work),
                KeyCode::Char('v' | 'V') if self.editable() => match clipboard.paste() {
                    Ok(text) => self.paste(&text),
                    Err(error) => self.error = error,
                },
                KeyCode::Char('c' | 'C' | 'x' | 'X') if self.editing => {
                    if let Some(text) = self.response.selected_text() {
                        match clipboard.copy(&text) {
                            Ok(())
                                if matches!(key.code, KeyCode::Char('x' | 'X'))
                                    && self.editable() =>
                            {
                                self.response.delete_selection();
                            }
                            Err(error) => self.error = error,
                            _ => {}
                        }
                    }
                }
                _ => {
                    if self.editing && self.editable() {
                        self.response.key(key, input_limit, true);
                    }
                }
            }
            return true;
        }
        if self.editing && self.editable() && matches!(self.focus, Some(Action::Input | Action::Note)) {
            if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                self.response.move_vertical_selecting(
                    key.code == KeyCode::Down,
                    self.input_area.width.max(1) as usize,
                    key.modifiers.contains(KeyModifiers::SHIFT),
                );
            } else {
                self.response.key(key, input_limit, true);
            }
        }
        true
    }
    pub fn mouse(&mut self, mouse: MouseEvent, work: &Sender<Work>) -> bool {
        if self.cancelled_resize {
            match mouse.kind {
                MouseEventKind::Down(_) => self.cancelled_resize = false,
                MouseEventKind::Up(MouseButton::Left) => {
                    self.cancelled_resize = false;
                    // Drain the field's cancelled capture as well as the owner latch.
                    self.response.resize_mouse(mouse);
                    self.information.resize_mouse(mouse);
                    return true;
                }
                MouseEventKind::Drag(_) | MouseEventKind::Up(_) => return true,
                _ => {}
            }
        }
        if self.information.resize_mouse(mouse) {
            self.information_follow_cursor = false;
            return true;
        }
        if self.editable() && self.response.resize_mouse(mouse) {
            self.input_follow_cursor = false;
            return true;
        }
        if !self.editable() || mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            self.cancel_input_resize();
        }
        let Some(panel) = self.panel else {
            return false;
        };
        let inside = view::contains(panel, mouse.column, mouse.row);
        let hit = self
            .hits
            .iter()
            .position(|(rect, _)| inside && view::contains(*rect, mouse.column, mouse.row));
        if mouse.kind == MouseEventKind::Moved {
            self.hovered = hit.map(|index| self.hits[index].0);
        }
        if !inside {
            return self.modal();
        }
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if view::contains(self.information_area, mouse.column, mouse.row) =>
            {
                self.scroll = if mouse.kind == MouseEventKind::ScrollUp {
                    self.scroll.saturating_sub(3)
                } else {
                    self.scroll.saturating_add(3).min(self.max_scroll)
                };
                self.information_follow_cursor = false;
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self.surface == Some(Surface::Selector) => {
                self.move_queue_cursor(mouse.kind == MouseEventKind::ScrollDown, 1);
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if hit.is_some_and(|index| {
                    matches!(self.hits[index].1, Action::Input | Action::Note)
                }) =>
            {
                if let Some(index) = hit {
                    self.focus_input(self.hits[index].1 == Action::Note);
                }
                self.input_follow_cursor = false;
                let total = self
                    .response
                    .lines(self.input_area.width.max(1) as usize)
                    .len();
                let maximum = total.saturating_sub(usize::from(self.input_area.height));
                self.input_first = if mouse.kind == MouseEventKind::ScrollUp {
                    self.input_first.saturating_sub(3)
                } else {
                    self.input_first.saturating_add(3).min(maximum)
                };
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if view::contains(self.title_area, mouse.column, mouse.row) =>
            {
                self.title_scroll = if mouse.kind == MouseEventKind::ScrollUp {
                    self.title_scroll.saturating_sub(3)
                } else {
                    self.title_scroll
                        .saturating_add(3)
                        .min(self.title_max_scroll)
                };
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if view::contains(self.option_area, mouse.column, mouse.row) =>
            {
                self.navigate_options(mouse.kind == MouseEventKind::ScrollDown);
            }
            MouseEventKind::Drag(MouseButton::Left) if self.focus == Some(Action::Information) => {
                let lines = self
                    .information
                    .lines(self.information_area.width.max(1) as usize);
                self.information.place_cursor_selecting(
                    &lines,
                    usize::from(self.scroll)
                        + usize::from(mouse.row.saturating_sub(self.information_area.y)),
                    usize::from(mouse.column.saturating_sub(self.information_area.x)),
                    true,
                );
            }
            MouseEventKind::Drag(MouseButton::Left)
                if matches!(self.focus, Some(Action::Input | Action::Note)) =>
            {
                let lines = self.response.lines(self.input_area.width.max(1) as usize);
                self.response.place_cursor_selecting(
                    &lines,
                    self.input_first + usize::from(mouse.row.saturating_sub(self.input_area.y)),
                    usize::from(mouse.column.saturating_sub(self.input_area.x)),
                    true,
                );
            }
            MouseEventKind::ScrollUp => {
                self.scroll = self.scroll.saturating_sub(3);
                self.reveal_focus = false;
            }
            MouseEventKind::ScrollDown => {
                self.scroll = self.scroll.saturating_add(3).min(self.max_scroll);
                self.reveal_focus = false;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(index) = hit {
                    let action = self.hits[index].1;
                    self.pressed = Some(action);
                    self.set_focus(action);
                    if mouse.modifiers.is_empty() {
                        match action {
                            Action::Resize(_) if self.editable() => {
                                self.response.begin_resize(mouse.row);
                                self.input_follow_cursor = false;
                                return true;
                            }
                            Action::ResizeInformation => {
                                self.information.begin_resize(mouse.row);
                                self.information_follow_cursor = false;
                                return true;
                            }
                            _ => {}
                        }
                    }
                    self.input_follow_cursor = true;
                    if matches!(action, Action::Input | Action::Note) {
                        self.focus_input(action == Action::Note);
                        let lines = self.response.lines(self.input_area.width.max(1) as usize);
                        self.response.place_cursor(
                            &lines,
                            self.input_first
                                + usize::from(mouse.row.saturating_sub(self.input_area.y)),
                            usize::from(mouse.column.saturating_sub(self.input_area.x)),
                        );
                        self.response.begin_selection();
                    } else if action == Action::Information {
                        self.editing = true;
                        let lines = self
                            .information
                            .lines(self.information_area.width.max(1) as usize);
                        self.information.place_cursor(
                            &lines,
                            usize::from(self.scroll)
                                + usize::from(mouse.row.saturating_sub(self.information_area.y)),
                            usize::from(mouse.column.saturating_sub(self.information_area.x)),
                        );
                        self.information.begin_selection();
                        self.information_follow_cursor = false;
                    } else {
                        self.action(action, work);
                    }
                }
            }
            _ => {}
        }
        true
    }
}

pub(super) fn available(app: &App) -> bool {
    app.queue.user_presence.mode == herdr_trackr::types::UserMode::Active
        && app.form.is_none()
        && app.deleting.is_none()
        && app.project_action.is_none()
        && app.project_files.dialog.is_none()
        && !app.inspector.modal()
        && !app.connections.modal()
}

const CARD: Color = Color::Reset;
const SELECTED: Color = view::PROJECT_TAB_ACTIVE_BACKGROUND;
const INK: Color = Color::Reset;
const SECONDARY: Color = Color::DarkGray;
const RULE: Color = view::MENU_BORDER;

fn style() -> Style {
    view::normal()
}

fn kind_color(entry: &Entry) -> Color {
    match entry.kind {
        Kind::Task => view::task_kind_base(TaskKind::PromptUserToCompleteTask),
        Kind::Dialogue { .. } => view::task_kind_base(TaskKind::AskUser),
        _ => RULE,
    }
}

fn rows(area: &mut Rect, height: u16) -> Rect {
    let rect = Rect::new(area.x, area.y, area.width, height.min(area.height));
    area.y += rect.height;
    area.height -= rect.height;
    rect
}

fn copy(frame: &mut Frame, value: &str, area: Rect, ink: Color) {
    let text_style = style().fg(ink);
    frame.render_widget(
        Paragraph::new(value)
            .style(text_style)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn control_line<'a>(
    state: &State,
    label: &'a str,
    ink: Color,
    background: Color,
    hovered: bool,
) -> Line<'a> {
    let mut line = view::menu_control_line(
        label,
        ink,
        hovered.then_some(view::MenuTextAnimation::Neutral),
        state.scene.elapsed_ms,
    );
    for span in &mut line.spans {
        span.style = span.style.bg(background);
    }
    line
}

fn control(
    frame: &mut Frame,
    state: &mut State,
    label: &str,
    action: Action,
    rect: Rect,
    enabled: bool,
) {
    if rect.is_empty() {
        return;
    }
    let selected = enabled && state.focus == Some(action);
    let primary = matches!(action, Action::Primary | Action::Reconcile);
    let foreground = if !enabled {
        SECONDARY
    } else if primary {
        view::GREEN
    } else {
        Color::White
    };
    let animation = (enabled && (state.hovered == Some(rect) || selected)).then_some(if primary {
        view::MenuTextAnimation::Green
    } else {
        view::MenuTextAnimation::Neutral
    });
    let line = view::menu_control_line(label, foreground, animation, state.scene.elapsed_ms);
    let button = menu::ButtonState::new(selected, state.pressed.as_ref() == Some(&action));
    let compact = rect.height < view::MENU_CONTROL_HEIGHT;
    if action == Action::Primary && state.editable()
        && usize::from(rect.width) >= line.width() + 3 + keycaps::hint_width("Ctrl+S")
    {
        menu::scene_shortcut_button(
            frame, &mut state.scene, line, "Ctrl+S", rect, button, enabled, compact,
        );
    } else {
        menu::scene_button(frame, &mut state.scene, line, rect, button, enabled, compact);
    }
    if enabled {
        state.hits.push((rect, action));
    }
}

fn close_control(frame: &mut Frame, state: &mut State, rect: Rect) {
    if rect.is_empty() {
        return;
    }
    let focused = state.focus == Some(Action::Close);
    let hovered = state.hovered == Some(rect) || focused;
    if state.scene.enabled || rect.height == 1 {
        if rect.height > 1 {
            menu::scene_button(
                frame, &mut state.scene, Line::raw(""), rect, focused, true, false,
            );
        }
        view::window_control_icon(
            frame,
            &mut state.scene,
            rect,
            super::graphics::IconKind::Close,
            "x",
            hovered,
            menu::ButtonState::from(focused),
        );
    } else {
        menu::buffer_button(
            frame.buffer_mut(),
            control_line(state, "x", Color::White, Color::Reset, hovered),
            rect,
            focused,
            true,
            false,
            view::normal().fg(view::MENU_BORDER),
        );
    }
    state.hits.push((rect, Action::Close));
}

// (Dialog title, existing card metadata). Neither label is a routing identity.
fn kind_labels(entry: &Entry) -> (&'static str, &'static str) {
    match &entry.kind {
        Kind::WorkspaceGoals { .. } => ("Workspace Goals Decision", "WORKSPACE GOALS DECISION"),
        Kind::Task => ("Human Task", "PROMPT USER TO COMPLETE TASK"),
        Kind::Dialogue { .. } => ("Ask User", "ASK USER"),
        Kind::Route { options, .. }
            if options.len() == 2
                && options
                    .iter()
                    .any(|option| option.label.eq_ignore_ascii_case("yes"))
                && options
                    .iter()
                    .any(|option| option.label.eq_ignore_ascii_case("no")) =>
        {
            ("Yes / No Decision", "YES / NO DECISION")
        }
        Kind::Route { .. } => ("Multiple-Choice Decision", "MULTIPLE-CHOICE DECISION"),
    }
}

fn scroll_content(frame: &mut Frame, value: &str, mut area: Rect, scroll: &mut u16, ink: Style) -> u16 {
    let viewport = area;
    area.width = area.width.saturating_sub(2);
    let paragraph = Paragraph::new(value)
        .style(ink)
        .wrap(Wrap { trim: false });
    let maximum = paragraph
        .line_count(area.width.max(1))
        .saturating_sub(usize::from(area.height))
        .min(u16::MAX as usize) as u16;
    *scroll = (*scroll).min(maximum);
    frame.render_widget(paragraph.scroll((*scroll, 0)), area);
    scroll_indicator(frame, viewport, maximum, *scroll);
    maximum
}

fn scroll_indicator(frame: &mut Frame, area: Rect, maximum: u16, position: u16) {
    if maximum > 0 && !area.is_empty() {
        view::editor_scrollbar(
            frame,
            Rect::new(area.right() - 1, area.y, 1, area.height),
            maximum,
            position,
        );
    }
}

// Leave a gutter next to each field border. The right gutter doubles as the
// scroll rail so pointer and caret coordinates never shift when text wraps.
fn field_text_area(mut inner: Rect) -> Rect {
    let inset = u16::from(inner.width >= 12);
    inner.x += inset;
    inner.width = inner.width.saturating_sub(inset + 1);
    inner
}

fn task_information(frame: &mut Frame, state: &mut State, area: Rect) {
    if area.is_empty() {
        return;
    }
    let block = view::rounded()
        .style(style())
        .border_style(style().fg(view::button_border(
            state.focus == Some(Action::Information),
        )));
    let mut inner = if area.height >= 3 {
        block.inner(area)
    } else {
        area
    };
    if area.height >= 3 {
        frame.render_widget(block, area);
    }
    let viewport = inner;
    inner = field_text_area(inner);
    state.information_area = inner;
    let lines = state.information.lines(inner.width.max(1) as usize);
    let (row, _) = state.information.cursor_position(&lines);
    let maximum = lines
        .len()
        .saturating_sub(usize::from(inner.height))
        .min(u16::MAX as usize) as u16;
    if state.information_follow_cursor && state.focus == Some(Action::Information) {
        if row < usize::from(state.scroll) {
            state.scroll = row.min(u16::MAX as usize) as u16;
        } else if row >= usize::from(state.scroll) + usize::from(inner.height) {
            state.scroll = row
                .saturating_sub(usize::from(inner.height).saturating_sub(1))
                .min(u16::MAX as usize) as u16;
        }
    }
    state.scroll = state.scroll.min(maximum);
    state.max_scroll = maximum;
    let title_end = state.current().map_or(0, |entry| entry.title.chars().count());
    let content = lines
        .iter()
        .skip(usize::from(state.scroll))
        .take(usize::from(inner.height))
        .map(|line| {
            let mut rendered = view::input_line(
                &state.information.text,
                line,
                state.information.selection(),
                0,
            );
            if line.start < title_end {
                for span in &mut rendered.spans {
                    span.style = span.style.add_modifier(Modifier::BOLD);
                    if span.style.bg == Some(Color::Reset) {
                        span.style = span.style.fg(view::task_kind_base(TaskKind::PromptUserToCompleteTask));
                    }
                }
            }
            rendered
        })
        .collect::<Vec<_>>();
    let text_style = if area.height < 3 && state.focus == Some(Action::Information) {
        style().bg(SELECTED)
    } else {
        style()
    };
    frame.render_widget(Paragraph::new(content).style(text_style), inner);
    scroll_indicator(frame, viewport, maximum, state.scroll);
    if !inner.is_empty() {
        state.hits.push((inner, Action::Information));
    }
    let grip = menu::input_affordance(
        frame.buffer_mut(),
        &state.information,
        area,
        true,
        state.focus == Some(Action::ResizeInformation),
    );
    state.hits.push((grip, Action::ResizeInformation));
}

fn composer(frame: &mut Frame, state: &mut State, entry: &Entry, mut area: Rect, elapsed: u128) {
    if area.is_empty() {
        return;
    }
    let action = if state.editing_note { Action::Note } else { Action::Input };
    let editable = state.editable();
    let focused = editable && state.focus == Some(action);
    let (title, requirement, placeholder) = match entry.kind {
        Kind::Task => ("Completion note", "Optional", "What did you do?"),
        _ if state.editing_note => ("Add a note", "Optional", "Add context for the agent…"),
        _ => ("Reply to agent", "Required", "Type your answer…"),
    };
    if area.height > 1 {
        let label_area = rows(&mut area, 1);
        let counter = (label_area.width >= 46).then(|| {
            (state.response.text.len(), state.input_limit(), "bytes")
        });
        let label = view::menu_label(title, Some(requirement), counter, label_area.width);
        frame.render_widget(Paragraph::new(label).style(style().fg(INK)), label_area);
    }
    let selection = menu::selection_style(focused, editable);
    let block = view::rounded()
        .style(style().bg(CARD))
        .border_style(style().fg(selection.fg.unwrap_or(view::MENU_BORDER)));
    let control = area;
    let mut input_area = if area.height >= 3 {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    let viewport = input_area;
    input_area = field_text_area(input_area);
    let input = &state.response;
    let lines = input.lines(input_area.width.max(1) as usize);
    let visible_rows = usize::from(input_area.height);
    let mut first = state.input_first;
    let cursor = menu::input_lines(
        frame.buffer_mut(),
        input,
        &lines,
        input_area,
        focused && state.editing,
        &mut first,
        state.input_follow_cursor,
        0,
        style().bg(if focused && control.height < 3 { SELECTED } else { CARD }),
    );
    if input.text.is_empty() && editable && !state.editing {
        frame.render_widget(Paragraph::new(placeholder).style(style().fg(view::PLACEHOLDER)), input_area);
    }
    let maximum = lines.len().saturating_sub(visible_rows);
    let resize = Action::Resize(state.editing_note);
    let handle = menu::input_affordance(
        frame.buffer_mut(), input, control, editable, state.focus == Some(resize),
    );
    if !handle.is_empty() {
        state.hits.push((handle, resize));
    }
    scroll_indicator(
        frame,
        viewport,
        maximum.min(u16::MAX as usize) as u16,
        first.min(u16::MAX as usize) as u16,
    );
    state.input_area = input_area;
    state.input_first = first;
    if editable && !input_area.is_empty() {
        state.hits.push((input_area, action));
        if let Some(cursor) = cursor && elapsed % 1_000 < 500 {
            frame.set_cursor_position(cursor);
        }
    }
}

fn dialogue_blocks<'a>(question: &'a AskQuestion) -> Vec<(Cow<'a, str>, Option<usize>)> {
    let mut blocks =
        Vec::with_capacity(question.options.len() + usize::from(question.allow_custom_input));
    for (index, option) in question.options.iter().enumerate() {
        let mut content = format!(
            "{}{}",
            option.label,
            if question.recommended == Some(index) {
                " · Recommended"
            } else {
                ""
            },
        );
        if let Some(description) = &option.description {
            content.push('\n');
            content.push_str(description);
        }
        if let Some(preview) = &option.preview {
            content.push_str("\nPreview\n");
            content.push_str(preview);
        }
        blocks.push((Cow::Owned(content), Some(index)));
    }
    if question.allow_custom_input {
        blocks.push((
            Cow::Borrowed("Other (type your own)"),
            Some(question.options.len()),
        ));
    }
    blocks
}

fn card_height(text: &str, width: u16, option: bool, dialogue: bool) -> u16 {
    let inset = if option {
        if dialogue { 6 } else { 2 }
    } else {
        0
    };
    (Paragraph::new(text)
        .wrap(Wrap { trim: false })
        .line_count(width.saturating_sub(inset).max(1))
        .min(u16::MAX as usize) as u16)
        .saturating_add(if option { 2 } else { 0 })
}

/// Keep focus in logical option coordinates; only hit rectangles are viewport-relative.
fn cards(
    frame: &mut Frame,
    state: &mut State,
    blocks: &[(Cow<'_, str>, Option<usize>)],
    mut area: Rect,
    mut scroll: u16,
) -> (u16, u16, u16) {
    if area.is_empty() {
        return (scroll, 0, 0);
    }
    let width = area.width.saturating_sub(2);
    let dialogue = state
        .current()
        .is_some_and(|entry| matches!(entry.kind, Kind::Dialogue { .. }));
    let gap = u16::from(!dialogue);
    let heights: Vec<u16> = blocks
        .iter()
        .map(|(text, option)| card_height(text, width, option.is_some(), dialogue))
        .collect();
    let total = heights
        .iter()
        .fold(0u16, |sum, height| {
            sum.saturating_add(*height).saturating_add(gap)
        })
        .saturating_sub(gap);
    if dialogue {
        area.height = area.height.min(total);
    }
    let maximum = total.saturating_sub(area.height);
    scroll = scroll.min(maximum);
    if state.reveal_focus {
        let mut offset = 0u16;
        for ((_, option), &height) in blocks.iter().zip(&heights) {
            if option.is_some_and(|index| state.focus == Some(Action::Choice(index))) {
                // Keep the adjacent card's edge visible when it fits. Plain
                // arrows can then follow rendered cards through a long list.
                let margin = (gap + 1).min(area.height.saturating_sub(height) / 2);
                let top = offset.saturating_sub(margin);
                let bottom = offset.saturating_add(height).saturating_add(margin);
                if top < scroll || height >= area.height {
                    scroll = top;
                } else if bottom > scroll.saturating_add(area.height) {
                    scroll = bottom.saturating_sub(area.height);
                }
                break;
            }
            offset = offset.saturating_add(height).saturating_add(gap);
        }
        scroll = scroll.min(maximum);
    }
    state.option_area = if blocks.iter().any(|(_, option)| option.is_some()) {
        area
    } else {
        Rect::default()
    };
    let enabled = state.request.is_none()
        && state.postpone.is_none()
        && state
            .current()
            .is_some_and(|entry| !state.uncertain.contains(&entry.key));
    let mut offset = 0u16;
    for ((text, option), &height) in blocks.iter().zip(&heights) {
        let start = offset.saturating_sub(scroll);
        let hidden = scroll.saturating_sub(offset).min(height);
        let visible = height
            .saturating_sub(hidden)
            .min(area.height.saturating_sub(start));
        if visible > 0 && offset.saturating_add(height) > scroll {
            let card_width = if maximum > 0 { width } else { area.width };
            let rect = Rect::new(area.x, area.y + start, card_width, visible);
            if option.is_none() {
                frame.render_widget(
                    Paragraph::new(text.as_ref())
                        .style(style())
                        .wrap(Wrap { trim: false })
                        .scroll((hidden, 0)),
                    rect,
                );
                offset = offset.saturating_add(height).saturating_add(gap);
                continue;
            }
            let focused = option.is_some_and(|index| state.focus == Some(Action::Choice(index)));
            let hovered = state.hovered == Some(rect);
            let selected = option.is_some_and(|index| {
                if dialogue {
                    state.selected_option(index)
                } else {
                    state.choice == Some(index)
                }
            });
            let pressed = option.is_some_and(|index| state.pressed == Some(Action::Choice(index)));
            let selection = menu::ButtonState::new(focused, selected || pressed).style(enabled);
            let background = selection.bg.unwrap_or(CARD);
            let border = selection.fg.unwrap_or(view::MENU_BORDER);
            let mut borders = Borders::LEFT | Borders::RIGHT;
            if hidden == 0 {
                borders |= Borders::TOP;
            }
            if hidden + visible == height {
                borders |= Borders::BOTTOM;
            }
            let block = view::rounded()
                .borders(borders)
                .style(style().bg(background))
                .border_style(style().fg(border));
            let inner = block.inner(rect);
            frame.render_widget(block, rect);
            let text_area = if dialogue {
                let marker_width = 3.min(inner.width);
                let marker_row = (height.saturating_sub(1)) / 2;
                let marker_height = if height % 2 == 0 { 2 } else { 1 };
                let marker_y = i32::from(area.y) + i32::from(offset) + i32::from(marker_row)
                    - i32::from(scroll);
                if let Some(index) = option
                    && marker_y >= i32::from(inner.y)
                    && marker_y < i32::from(inner.bottom())
                {
                    let selected = state.selected_option(*index);
                    let multi = state.question().is_some_and(|question| question.multi);
                    let marker_rect = Rect::new(inner.x, marker_y as u16, marker_width, 1);
                    if state.scene.enabled {
                        state.scene.icons.push(super::graphics::Icon {
                            heading: false,
                            rect: Rect::new(
                                marker_rect.x,
                                marker_rect.y,
                                marker_rect.width,
                                marker_height.min(inner.bottom() - marker_rect.y),
                            ),
                            kind: if multi {
                                super::graphics::IconKind::Checkbox(selected)
                            } else {
                                super::graphics::IconKind::Radio(selected)
                            },
                            color: if selected { view::FOCUS } else { RULE },
                            background,
                            gradient: None,
                        });
                    } else {
                        frame.render_widget(
                            Paragraph::new(match (multi, selected) {
                                (true, true) => "[x]",
                                (true, false) => "[ ]",
                                (false, true) => "●",
                                (false, false) => "○",
                            })
                            .alignment(ratatui::layout::Alignment::Center)
                            .style(style().fg(if selected { view::FOCUS } else { RULE })),
                            marker_rect,
                        );
                    }
                }
                let inset = 4.min(inner.width);
                Rect::new(inner.x + inset, inner.y, inner.width - inset, inner.height)
            } else {
                inner
            };
            let lines: Vec<_> = text.lines().enumerate().map(|(index, line)| {
                let ink = if dialogue && index > 0 { state.scene.secondary_foreground() } else { INK };
                let label = control_line(state, line, ink, background, hovered);
                if dialogue && index == 0 {
                    label.add_modifier(Modifier::BOLD)
                } else {
                    label
                }
            }).collect();
            frame.render_widget(
                Paragraph::new(lines)
                    .style(style().bg(background))
                    .wrap(Wrap { trim: false })
                    .scroll((hidden.saturating_sub(1), 0)),
                text_area,
            );
            if enabled && let Some(index) = option {
                state.hits.push((rect, Action::Choice(*index)));
            }
        }
        offset = offset.saturating_add(height).saturating_add(gap);
    }
    scroll_indicator(frame, area, maximum, scroll);
    (scroll, maximum, total.min(area.height))
}

fn choices(frame: &mut Frame, state: &mut State, options: &[RouteOption], mut area: Rect) {
    if !area.is_empty() {
        let label_area = rows(&mut area, 1);
        frame.render_widget(
            Paragraph::new(view::menu_label(
                "Destination",
                Some("Required"),
                None,
                label_area.width,
            ))
            .style(style().fg(INK)),
            label_area,
        );
    }
    let blocks: Vec<_> = options
        .iter()
        .enumerate()
        .map(|(index, option)| {
            (
                Cow::Owned(format!(
                    "{}  {}\n→ {}",
                    if state.choice == Some(index) {
                        "●"
                    } else {
                        "○"
                    },
                    option.label,
                    option.destination,
                )),
                Some(index),
            )
        })
        .collect();
    let position = state.route_scroll;
    let (scroll, maximum, _) = cards(frame, state, &blocks, area, position);
    state.route_scroll = scroll;
    state.route_max_scroll = maximum;
}

pub(super) fn draw(frame: &mut Frame, app: &mut App, geometry: &mut Geometry) {
    let allowed = available(app);
    if allowed
        && !app.busy
        && !app.connections.picking
        && app.task_drag.is_none()
        && app.dag_drag.is_none()
        && app.dragging_input.is_none()
    {
        app.interventions.open_pending();
    }
    let elapsed = app.started.elapsed().as_millis();
    let state = &mut app.interventions;
    state.scene.reset(app.connections.scene.enabled);
    state.scene.elapsed_ms = elapsed;
    state.option_area = Rect::default();
    state.title_area = Rect::default();
    state.hits.clear();
    state.panel = None;
    state.input_area = Rect::default();
    state.information_area = Rect::default();
    if !allowed || state.surface.is_none() {
        return;
    }
    let selector = state.surface == Some(Surface::Selector);
    let entry = match &state.surface {
        Some(Surface::Detail(key)) => state
            .entries
            .iter()
            .find(|entry| &entry.key == key)
            .cloned(),
        _ => None,
    };
    let area = frame.area();
    if area.width < 3 || area.height < 3 {
        state.focus = None;
        state.editing = false;
        return;
    }
    state.scene.overlay = true;
    state.scene.native_overlay = true;
    app.connections.scene.dim_backdrop(frame.buffer_mut(), area);
    for scene in [
        &mut app.connections.scene,
        &mut app.dag_labels_scene,
        &mut app.project_tabs_scene,
        &mut app.header_scene,
        &mut app.inspector.scene,
        &mut app.task_drag_scene,
        &mut app.popup_scene,
        &mut app.usage_display.scene,
    ] {
        scene.dim();
    }
    if let Some(entry) = entry.as_ref().filter(|entry| matches!(entry.kind, Kind::WorkspaceGoals { .. })) {
        let actions = [Action::RewriteGoals, Action::AutofillGoals];
        let (focus, hovered) = (state.focus, state.hovered);
        let enabled = !app.busy && entry.project_id == app.project_id;
        let (panel, buttons) = view::decision_dialog(frame, &mut state.scene, "Workspace Goals Decision",
            super::graphics::IconKind::Decisions, &entry.body, ["Rewrite", "Auto-fill"], |i, rect| {
                (enabled && focus == Some(actions[i]), hovered == Some(rect), enabled)
            });
        state.panel = Some(panel);
        geometry.hits.push(Hit::plain(panel, Target::ProjectPopup));
        if enabled {
            state.hits.extend(buttons.into_iter().zip(actions).filter(|(rect, _)| !rect.is_empty()));
        }
        return;
    }
    let human = entry
        .as_ref()
        .is_some_and(|entry| matches!(entry.kind, Kind::Task | Kind::Dialogue { .. }));
    state.postpone_project = entry
        .as_ref()
        .and_then(|entry| entry.project_id)
        .or(app.project_id);
    let is_dialogue = entry
        .as_ref()
        .is_some_and(|entry| matches!(entry.kind, Kind::Dialogue { .. }));
    let width = if human {
        area.width.saturating_sub(4).clamp(40, 92)
    } else {
        (area.width.saturating_mul(64) / 100).max(64)
    }
    .min(area.width.saturating_sub(2));
    let mut height = if human {
        if state.response.expanded || state.information.expanded {
            area.height
        } else if is_dialogue {
            // A short list should not turn a one-line note into half a screen.
            let choices = state.option_count().min(5) as u16;
            (20 + choices * 4).max(30)
        } else {
            30
        }
    } else {
        (area.height.saturating_mul(88) / 100).max(22)
    }
    .min(area.height.saturating_sub(2));
    if let Some(entry) = &entry
        && let Kind::Route { options, .. } = &entry.kind
    {
        let text_width = width.saturating_sub(8).max(1);
        let lines = |text: &str, width| {
            Paragraph::new(text)
                .wrap(Wrap { trim: false })
                .line_count(width) as u16
        };
        let card_width = text_width.saturating_sub(2).max(1);
        let desired = options
            .iter()
            .fold(
                13u16.saturating_add(lines(&entry.body, text_width)),
                |total, option| {
                    total
                        .saturating_add(lines(&option.label, card_width.saturating_sub(3).max(1)))
                        .saturating_add(lines(
                            &option.destination,
                            card_width.saturating_sub(2).max(1),
                        ))
                        .saturating_add(3)
                },
            )
            .max(22);
        height = height.min(desired);
    } else if selector {
        let desired = u16::try_from(state.entries.len())
            .unwrap_or(u16::MAX)
            .saturating_mul(4)
            .saturating_add(10)
            .max(20);
        height = height.min(desired);
    }
    let panel = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    state.panel = Some(panel);
    state.scene.clip = panel;
    frame.render_widget(Clear, panel);
    let accent = entry.as_deref().map_or(RULE, kind_color);
    let inner = view::rounded().inner(panel);
    let padding = if inner.width > 60 { 2 } else { 1 };
    let close_width = 4.min(inner.width.saturating_sub(padding * 2));
    let mut close = if human {
        view::menu_close_at(panel)
    } else {
        Rect::new(
            inner.right().saturating_sub(close_width), inner.y, close_width,
            if inner.height >= 20 { 3 } else { 1 },
        )
    };
    let header_width = inner.width.saturating_sub(close_width + 3);
    let heading = entry.as_ref().map_or_else(
        || Cow::Borrowed("Shared Questions"),
        |entry| match &entry.kind {
            Kind::Task | Kind::Dialogue { .. } => {
                let project = app
                    .projects
                    .iter()
                    .find(|project| Some(project.id) == state.postpone_project)
                    .map_or(entry.project.as_str(), |project| project.name.as_str());
                let (kind, _) = kind_labels(entry);
                let project = view::ellipsis(
                    project,
                    usize::from(header_width).saturating_sub(kind.len() + 3),
                );
                Cow::Owned(format!("{project} · {kind}"))
            }
            _ => Cow::Borrowed(kind_labels(entry).0),
        },
    );
    // Match the existing Decisions opener and the human-task action artwork.
    let title_icon = match entry.as_deref().map(|entry| &entry.kind) {
        Some(Kind::Task) => super::graphics::IconKind::TaskPerson,
        Some(Kind::Dialogue { .. }) => super::graphics::IconKind::TaskMessage,
        _ => super::graphics::IconKind::Decisions,
    };
    let body = view::menu_header_at(
        frame,
        &mut state.scene,
        panel,
        Line::raw(heading),
        Some(title_icon),
        None,
        if human { 16 } else { 10 },
    );
    if human && body.y >= inner.y.saturating_add(4) {
        close.y += 1;
    }
    geometry.hits.push(Hit::plain(panel, Target::ProjectPopup));
    if body.height < 3 || body.width < 8 {
        state.focus = (!close.is_empty()).then_some(Action::Close);
        state.editing = false;
        copy(frame, "Esc to close", body, SECONDARY);
        close_control(frame, state, close);
        return;
    }
    let mut content = menu_layout::after_divider(Rect::new(
        body.x + padding,
        body.y,
        body.width.saturating_sub(padding * 2),
        body.height,
    ));
    let stacked_status = !human && content.width < 64 && content.height >= 10;
    let multiple_questions = entry.as_ref().is_some_and(
        |entry| matches!(&entry.kind, Kind::Dialogue { questions } if questions.len() > 1),
    );
    let shortcut = if selector {
        "Arrows/Tab focus · Enter/Space activate · PageUp/PageDown scroll · Esc close"
    } else if human && content.width < 60 {
        if state.editing { "Esc navigate · Tab next" } else { "Tab focus · Enter select · Esc close" }
    } else if state.editing {
        "Esc navigate · Tab next · Ctrl+E expand · Shift+arrows select"
    } else if multiple_questions {
        "Tab focus · Enter select · Alt+←/→ question · Alt+N note · Esc close"
    } else if is_dialogue {
        "Tab focus · Enter select/edit · Alt+N note · Esc close"
    } else if human {
        "Tab focus · Enter edit · Ctrl+E expand · Esc close"
    } else {
        "Arrows/Tab focus · Enter activate/edit · Ctrl+S submit · PageUp/PageDown scroll · Esc close"
    };
    let status_rows = u16::from(stacked_status);
    let error_rows = if state.error.is_empty() {
        0
    } else {
        Paragraph::new(state.error.as_str())
            .wrap(Wrap { trim: false })
            .line_count(content.width.max(1))
            .min(4) as u16
    };
    let minimum_body_rows = if selector {
        view::MENU_CONTROL_HEIGHT.saturating_add(1)
    } else if entry
        .as_ref()
        .is_some_and(|entry| matches!(entry.kind, Kind::Dialogue { .. }))
    {
        // Prompt, optional stepper, one four-row answer card and the
        // label plus three-row editor remain reachable before optional hints.
        2 + 4 + 4 + u16::from(multiple_questions)
    } else if entry
        .as_ref()
        .is_some_and(|entry| matches!(entry.kind, Kind::Task))
    {
        // Keep the scrollable task context and two editable text rows above actions.
        7
    } else if entry.is_some() {
        view::MENU_CONTROL_HEIGHT.saturating_add(1)
    } else {
        0
    };
    let footer_layout = menu_layout::action_bar(
        content,
        status_rows.saturating_add(error_rows),
        keycaps::hint_rows(shortcut, content.width),
        minimum_body_rows,
    );
    content = footer_layout.body;
    if !footer_layout.divider.is_empty() {
        frame.render_widget(
            Block::default()
                .borders(Borders::TOP)
                .border_style(style().fg(if human { view::MENU_DIVIDER } else { accent })),
            footer_layout.divider,
        );
    }
    if status_rows > 0 && !footer_layout.feedback.is_empty() {
        copy(
            frame,
            entry
                .as_ref()
                .map_or("Pending questions", |entry| entry.status),
            Rect::new(
                footer_layout.feedback.x,
                footer_layout.feedback.y,
                footer_layout.feedback.width,
                1,
            ),
            SECONDARY,
        );
    }
    if !state.error.is_empty() {
        let error_area = Rect::new(
            footer_layout.feedback.x,
            footer_layout.feedback.y.saturating_add(status_rows),
            footer_layout.feedback.width,
            footer_layout.feedback.height.saturating_sub(status_rows),
        );
        copy(frame, &state.error, error_area, view::RED);
    }
    keycaps::draw_scene_hint(frame, &mut state.scene, footer_layout.hints, shortcut);
    let buttons = footer_layout.actions;
    let mut primary_label = "";
    let mut primary_action = Action::Primary;
    let mut primary_enabled = false;
    if selector {
        copy(
            frame,
            "Choose a question, task or decision",
            rows(&mut content, 2),
            INK,
        );
        let card_height = 4.min(content.height.max(1));
        let visible = usize::from(content.height / card_height).max(1);
        let start = state.selected.saturating_sub(visible / 2)
            .min(state.entries.len().saturating_sub(visible));
        let viewport = content;
        content.width = content.width.saturating_sub(2);
        for index in start..state.entries.len().min(start + visible) {
            let entry = &state.entries[index];
            let rect = rows(&mut content, card_height);
            let action = Action::Select(entry.key);
            let selected = state.focus == Some(action);
            let hovered = state.hovered == Some(rect);
            let selection = menu::selection_style(selected, true);
            let background = if selected {
                selection.bg.unwrap_or(SELECTED)
            } else {
                CARD
            };
            let border = selection.fg.unwrap_or(view::MENU_BORDER);
            let card_style = style().bg(background);
            let block = view::rounded()
                .style(card_style)
                .border_style(card_style.fg(border));
            let inner = block.inner(rect);
            frame.render_widget(block, rect);
            let metadata = format!("{} · {}", entry.project, kind_labels(entry).1);
            let lines = vec![
                control_line(state, &entry.title, INK, background, hovered),
                control_line(
                    state,
                    &metadata,
                    if selected { INK } else { SECONDARY },
                    background,
                    hovered,
                ),
            ];
            frame.render_widget(
                Paragraph::new(lines)
                    .style(card_style)
                    .wrap(Wrap { trim: false }),
                inner,
            );
            if !rect.is_empty() && state.request.is_none() && state.postpone.is_none() {
                state.hits.push((rect, action));
            }
        }
        scroll_indicator(
            frame,
            viewport,
            state
                .entries
                .len()
                .saturating_sub(visible)
                .min(u16::MAX as usize) as u16,
            start.min(u16::MAX as usize) as u16,
        );
        if let Some(entry) = state.entries.get(state.selected) {
            primary_label = "Open";
            primary_action = Action::Open(entry.key);
            primary_enabled = state.request.is_none() && state.postpone.is_none();
        }
    } else if let Some(entry) = &entry {
        let question = match &entry.kind {
            Kind::Dialogue { questions } => questions.get(state.question_index),
            _ => None,
        };
        let title: Cow<'_, str> = if let Some(question) = question {
            if let Some(header) = question
                .header
                .as_deref()
                .filter(|header| !header.is_empty())
            {
                Cow::Owned(format!("{}\n{header}", question.question))
            } else {
                Cow::Borrowed(&question.question)
            }
        } else {
            Cow::Borrowed(match &entry.kind {
                Kind::Task => "",
                Kind::Route { .. } if !entry.body.is_empty() => &entry.body,
                _ => &entry.title,
            })
        };
        let dialogue_blocks = question.map(dialogue_blocks);
        let dialogue_options_height = dialogue_blocks.as_ref().map_or(0, |blocks| {
            blocks.iter().fold(0u16, |height, (text, option)| {
                height.saturating_add(
                    card_height(text, content.width.saturating_sub(2), option.is_some(), true),
                )
            })
        });
        let title_limit = if state.response.expanded && state.editable() {
            1.min(content.height)
        } else if let Kind::Dialogue { questions } = &entry.kind {
            // Reserve actual option rows before spending space on a long prompt
            // or extra editor rows. Even short windows retain the active editor.
            content.height.saturating_sub(
                4 + dialogue_options_height.min(content.height / 2)
                    + u16::from(questions.len() > 1),
            )
        } else {
            content.height / 3
        };
        if !title.is_empty() {
            let title_height = (Paragraph::new(title.as_ref())
                .wrap(Wrap { trim: false })
                .line_count(content.width.saturating_sub(2).max(1)) as u16)
                .min(title_limit)
                .max(1);
            state.title_area = rows(&mut content, title_height);
            let ink = if is_dialogue { style().fg(accent).add_modifier(Modifier::BOLD) } else { style() };
            state.title_max_scroll = scroll_content(
                frame, title.as_ref(), state.title_area, &mut state.title_scroll, ink,
            );
        } else {
            state.title_max_scroll = 0;
        }
        if matches!(entry.kind, Kind::Dialogue { .. })
            && content.height
                > 10u16
                    .saturating_add(dialogue_options_height)
                    .saturating_add(1)
        {
            rows(&mut content, 1);
        }
        if matches!(entry.kind, Kind::Route { .. }) && content.height >= 18 {
            rows(&mut content, 1);
        }
        let blocked = state.request.is_some()
            || state.postpone.is_some()
            || state.uncertain.contains(&entry.key);
        if let Kind::Route { options, .. } = &entry.kind {
            choices(frame, state, options, content);
            primary_label = "Confirm";
        } else {
            if let Kind::Dialogue { questions, .. } = &entry.kind {
                if questions.len() > 1 {
                    let tools = rows(&mut content, 1);
                    let segment = (tools.width.saturating_sub(9) / 2).min(12);
                    let progress = Rect::new(
                        tools.x, tools.y, tools.width.saturating_sub(2 * segment + 1), tools.height,
                    );
                    let position = if progress.width >= 19 {
                        format!("Question {} of {}", state.question_index + 1, questions.len())
                    } else {
                        format!("{}/{}", state.question_index + 1, questions.len())
                    };
                    frame.render_widget(Paragraph::new(position).style(style().fg(INK)), progress);
                    for (index, (label, action, enabled)) in [
                        (
                            "Previous",
                            Action::Question(state.question_index.saturating_sub(1)),
                            state.question_index > 0,
                        ),
                        (
                            "Next",
                            Action::Question(state.question_index + 1),
                            state.question_index + 1 < questions.len(),
                        ),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        control(
                            frame,
                            state,
                            label,
                            action,
                            Rect::new(
                                progress.right() + index as u16 * (segment + 1),
                                tools.y,
                                segment,
                                tools.height,
                            ),
                            !blocked && enabled,
                        );
                    }
                }
            }
            // Give short questions' unused card rows to the editor. Long lists
            // scroll independently and never displace the last editable row.
            let collapsed_input_height = if is_dialogue {
                content.height.saturating_sub(dialogue_options_height.saturating_add(1)).max(4)
            } else if state.information.expanded {
                4
            } else {
                (content.height / 3).max(4)
            };
            let input_height = state.response.presentation_height(
                collapsed_input_height.saturating_sub(1),
                content.height.saturating_sub(2),
            ).saturating_add(1).min(content.height);
            let mut input = Rect::new(
                content.x,
                content.bottom() - input_height,
                content.width,
                input_height,
            );
            content.height -= input_height;
            let reply_gap = u16::from(
                matches!(entry.kind, Kind::Dialogue { .. })
                    && content.height > dialogue_options_height,
            );
            content.height = content.height.saturating_sub(reply_gap);
            if !matches!(entry.kind, Kind::Dialogue { .. }) && content.height >= 7 {
                content.height -= 1;
            }
            if let Kind::Dialogue { .. } = &entry.kind {
                let position = state.scroll;
                let (scroll, maximum, used) = cards(
                    frame,
                    state,
                    dialogue_blocks.as_deref().unwrap_or(&[]),
                    content,
                    position,
                );
                state.scroll = scroll;
                state.max_scroll = maximum;
                input.y = content.y.saturating_add(used).saturating_add(reply_gap);
                primary_label = "Send";
            } else {
                let info_height = state.information.presentation_height(
                    content.height,
                    content.height,
                );
                task_information(frame, state, rows(&mut content, info_height));
                primary_label = "Done";
            }
            composer(frame, state, entry, input, elapsed);
        }
        primary_enabled = state.primary_enabled();
        if state.request.is_some() {
            primary_label = "Sending…";
        }
        if state.uncertain.contains(&entry.key) {
            primary_label = "Reconciled";
            primary_action = Action::Reconcile;
            primary_enabled = state.request.is_none() && state.postpone.is_none()
                && state.applied_refresh >= state.minimum_refresh;
        }
    }
    let available_width = buttons.width.saturating_sub(1);
    let later_width = 18.min(available_width / 2);
    let primary_width = (if human { 18 } else { 14 }).min(available_width.saturating_sub(later_width));
    let primary = Rect::new(
        buttons.right().saturating_sub(primary_width),
        buttons.y,
        primary_width,
        buttons.height,
    );
    let later = Rect::new(
        primary.x.saturating_sub(later_width + 1).max(buttons.x),
        buttons.y,
        later_width,
        buttons.height,
    );
    let status_width = later.x.saturating_sub(buttons.x);
    if !stacked_status && status_width >= 20 {
        let status = match state.question() {
            Some(question) if question.options.is_empty() && !question.allow_custom_input => "Note optional",
            Some(question) if question.multi => "Select any number",
            Some(_) => "Select one answer",
            None => entry.as_ref().map_or("Pending questions", |entry| entry.status),
        };
        copy(
            frame,
            status,
            Rect::new(
                buttons.x,
                buttons.y + buttons.height.saturating_sub(1) / 2,
                status_width,
                1,
            ),
            SECONDARY,
        );
    }
    control(
        frame,
        state,
        primary_label,
        primary_action,
        primary,
        primary_enabled,
    );
    control(
        frame,
        state,
        if state.postpone.is_some() {
            "Pausing…"
        } else {
            match entry.as_ref().map(|entry| &entry.kind) {
                Some(Kind::Task) => "Complete Later",
                Some(Kind::Dialogue { .. }) => "Reply Later",
                _ => "Later",
            }
        },
        Action::Later,
        later,
        state.request.is_none() && state.postpone.is_none(),
    );
    if !state.hits.iter().any(|(rect, action)| !rect.is_empty() && Some(*action) == state.focus) {
        state.focus = (!close.is_empty()).then_some(Action::Close);
        state.editing = false;
    }
    close_control(frame, state, close);
}

#[cfg(test)]
mod tests {
    use super::*;
    use herdr_trackr::types::AskUserPrompt;
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::json;
    use std::sync::mpsc;

    fn question(id: u128, source: Value) -> Question {
        serde_json::from_value(json!({
            "id": Uuid::from_u128(id), "project_id": null, "source": source,
            "title": "Release review", "intent": "Review the deployment evidence.",
            "questions": [{"id":"approval","question":"Approve deployment?","options":[],"multi":false,"allow_custom_input":true}],
            "choices": [], "status":"pending","answer":null,"error":null
        })).unwrap()
    }

    fn ask(id: u128) -> Question {
        question(
            id,
            json!({"kind":"omp","session_id":"personal-session","tool_call_id":format!("ask-{id}")}),
        )
    }

    fn human(id: u128) -> Question {
        question(
            id,
            json!({"kind":"prompt_user_to_complete_task","task_id":Uuid::from_u128(100),"attempt_id":Uuid::from_u128(id + 100)}),
        )
    }

    fn route(id: u128) -> Question {
        let mut question = question(
            id,
            json!({"kind":"routing","decision_id":Uuid::from_u128(id + 100)}),
        );
        question.choices = serde_json::from_value(json!([
            {"id":Uuid::from_u128(200).to_string(),"label":"Repair"},
            {"id":"normal","label":"Yes"}
        ]))
        .unwrap();
        question
    }

    fn refresh(state: &mut State, questions: &[Question]) {
        let serial = state.next_refresh();
        state.refresh(serial, questions, &[]);
        state.open_pending();
    }

    fn render_size(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| draw(frame, app, &mut Geometry::default()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn render(app: &mut App) -> String {
        render_size(app, 96, 32)
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        assert!(app.interventions.key(KeyEvent::new(code, modifiers), &app.work, &mut app.clipboard));
    }

    fn tab_to(app: &mut App, action: Action) {
        for _ in 0..=app.interventions.hits.len() {
            if app.interventions.focus == Some(action) {
                return;
            }
            press(app, KeyCode::Tab, KeyModifiers::NONE);
        }
        panic!("No focus stop for {action:?}");
    }

    #[test]
    fn long_question_keeps_focused_option_readable_in_short_window() {
        let mut question = ask(1);
        question.questions[0].question =
            "Long context requiring independent scrolling. ".repeat(30);
        question.questions[0].options = serde_json::from_value(json!([
            {"label": "Accept", "description": "The revised controls are ready."},
            {"label": "Review again", "description": "Keep the discussion open."}
        ]))
        .unwrap();
        let (mut app, _) = super::super::tests::app(false);
        app.form = None;
        refresh(&mut app.interventions, &[question]);
        render_size(&mut app, 70, 29);
        assert!(app.interventions.title_max_scroll > 0);
        app.interventions.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &app.work,
            &mut app.clipboard,
        );
        let screen = render_size(&mut app, 70, 29);
        assert!(screen.contains("Review again"));
        assert!(screen.contains("Keep the discussion open."));
        let rect = app
            .interventions
            .hits
            .iter()
            .find(|(_, action)| *action == Action::Choice(1))
            .unwrap()
            .0;
        assert!(rect.height >= 4);
    }

    #[test]
    fn focused_multistep_answer_card_is_visible_at_40x16() {
        let mut question = ask(1);
        question.questions[0].header = Some("Approval step".to_owned());
        question.questions[0].question = "Approve the rollout?".to_owned();
        question.questions[0].options = serde_json::from_value(json!([
            {"label": "Alpha", "description": "Ship the first service."},
            {"label": "Beta", "description": "Ship the second service."}
        ]))
        .unwrap();
        let mut second = question.questions[0].clone();
        second.id = "second-step".to_owned();
        question.questions.push(second);
        let (mut app, _) = super::super::tests::app(false);
        app.form = None;
        refresh(&mut app.interventions, &[question]);

        let screen = render_size(&mut app, 40, 16);
        assert!(screen.contains("Alpha"));
        assert!(screen.contains("Next"));
    }

    #[test]
    fn ordinary_dialog_options_fit_above_one_composer() {
        let mut question = ask(1);
        question.questions[0].options = serde_json::from_value(json!([
            {"label": "Accept", "description": "The revised controls are ready."},
            {"label": "Review again", "description": "Keep the discussion open."}
        ]))
        .unwrap();
        let (mut app, _) = super::super::tests::app(false);
        app.form = None;
        refresh(&mut app.interventions, &[question]);
        let screen = render(&mut app);
        assert!(screen.contains("The revised controls are ready."));
        assert!(screen.contains("Keep the discussion open."));
        assert_eq!(app.interventions.max_scroll, 0);
        let choices: Vec<_> = app
            .interventions
            .hits
            .iter()
            .filter(|(_, action)| matches!(action, Action::Choice(_)))
            .collect();
        assert_eq!(choices.len(), 3);
        assert!(screen.contains("Other (type your own)"));
        assert_eq!(
            app.interventions
                .hits
                .iter()
                .filter(|(_, action)| { matches!(action, Action::Input | Action::Note) })
                .count(),
            1
        );
    }

    #[test]
    fn offscreen_ask_focus_preserves_single_and_multi_answers_and_drafts() {
        for multi in [false, true] {
            let mut question = ask(1);
            question.questions[0].header = Some("Review stage".to_owned());
            question.questions[0].multi = multi;
            question.questions[0].options = (0..12)
                .map(|index| herdr_trackr::questions::AskOption {
                    label: format!("Pick {index}"),
                    description: Some(format!("Evidence for target {index}")),
                    preview: None,
                })
                .collect();
            let (mut app, requests) = super::super::tests::app(false);
            app.form = None;
            refresh(&mut app.interventions, std::slice::from_ref(&question));
            let first = render_size(&mut app, 76, 32);
            assert!(!first.contains("Pick 11"));
            app.interventions.key(
                KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
                &app.work,
                &mut app.clipboard,
            );
            for index in 1..12 {
                app.interventions.key(
                    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                    &app.work,
                    &mut app.clipboard,
                );
                let screen = render_size(&mut app, 76, 32);
                assert!(screen.contains(&format!("Pick {index}")), "{screen}");
                assert!(
                    screen.contains(question.questions[0].header.as_ref().unwrap()),
                    "{screen}"
                );
            }
            assert_eq!(app.interventions.answers[0].selected, vec![0]);
            assert!(requests.try_recv().is_err());
            app.interventions.key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &app.work,
                &mut app.clipboard,
            );
            app.interventions.action(Action::Note, &app.work);
            app.interventions.paste("  retained\nnote  ");
            render_size(&mut app, 76, 32);
            let input = app.interventions.input_area;
            app.interventions.mouse(
                MouseEvent {
                    kind: MouseEventKind::ScrollUp,
                    column: input.x,
                    row: input.y,
                    modifiers: KeyModifiers::NONE,
                },
                &app.work,
            );
            app.interventions.key(
                KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
                &app.work,
                &mut app.clipboard,
            );
            assert!(matches!(app.interventions.focus, Some(Action::Note)));
            app.interventions.dismiss();
            app.interventions.open();
            render_size(&mut app, 76, 32);
            assert!(requests.try_recv().is_err());
            app.interventions.action(Action::Primary, &app.work);
            let Work::Intervention(request) = requests.try_recv().unwrap() else {
                panic!("Expected explicit Ask submission");
            };
            let QuestionAnswer::Submit { results } = request.answer else {
                panic!("Expected structured answers");
            };
            let expected = if multi {
                vec!["Pick 0", "Pick 11"]
            } else {
                vec!["Pick 11"]
            };
            assert_eq!(results[0].selected_options, expected);
            assert_eq!(results[0].custom_input, None);
            assert_eq!(results[0].note.as_deref(), Some("  retained\nnote  "));
        }
    }

    #[test]
    fn route_wheel_and_arrows_reveal_offscreen_focus_without_selecting_or_submitting() {
        let mut question = route(1);
        question.choices =
            serde_json::from_value(json!((0..15).map(|index| {
            json!({"id":format!("route-{index}"), "label":format!("Destination {index}")})
        }).collect::<Vec<_>>()))
            .unwrap();
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        refresh(&mut app.interventions, &[question]);
        assert!(!render_size(&mut app, 76, 32).contains("Destination 14"));
        for _ in 0..14 {
            let area = app.interventions.option_area;
            app.interventions.mouse(
                MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: area.x,
                    row: area.y,
                    modifiers: KeyModifiers::NONE,
                },
                &app.work,
            );
            render_size(&mut app, 76, 32);
        }
        assert!(render_size(&mut app, 76, 32).contains("Destination 14"));
        assert_eq!(app.interventions.choice, None);
        assert!(requests.try_recv().is_err());
        app.interventions.key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            &app.work,
            &mut app.clipboard,
        );
        app.interventions.key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &app.work,
            &mut app.clipboard,
        );
        assert!(render_size(&mut app, 76, 32).contains("Destination 13"));
        assert_eq!(app.interventions.choice, Some(14));
        app.interventions.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &app.work,
            &mut app.clipboard,
        );
        assert_eq!(app.interventions.choice, Some(13));
        assert!(requests.try_recv().is_err());
        app.interventions.action(Action::Primary, &app.work);
        let Work::Intervention(request) = requests.try_recv().unwrap() else {
            panic!("Expected explicit route confirmation");
        };
        assert!(
            matches!(request.answer, QuestionAnswer::Routing { choice } if choice == "route-13")
        );
    }

    #[test]
    fn later_preserves_each_question_selection_free_input_and_note() {
        let mut question = ask(1);
        question.project_id = Some(Uuid::from_u128(77));
        question.questions = serde_json::from_value(json!([
            {"id":"targets","question":"Which targets?","options":[{"label":"Alpha"},{"label":"Beta"}],"multi":true,"allow_custom_input":true},
            {"id":"reason","question":"Why?","options":[],"multi":false,"allow_custom_input":true}
        ])).unwrap();
        let (work, requests) = mpsc::channel();
        let mut state = State::default();
        refresh(&mut state, std::slice::from_ref(&question));
        state.action(Action::Choice(0), &work);
        state.action(Action::Choice(1), &work);
        state.action(Action::Note, &work);
        state.paste("  Preserve this note.\nAnd this line.  ");
        state.action(Action::Choice(2), &work);
        state.paste("  Additional target\nGamma  ");
        state.action(Action::Question(1), &work);
        state.action(Action::Choice(0), &work);
        state.action(Action::Input, &work);
        state.paste("Because the staged rollout passed.");
        state.action(Action::Later, &work);
        let Work::Postpone(first) = requests.try_recv().unwrap() else {
            panic!("Expected queue pause");
        };
        assert!(state.modal());
        state.action(Action::Primary, &work);
        assert!(requests.try_recv().is_err());
        assert!(!state.receive_postponed(&PostponeResponse {
            serial: first.serial,
            key: first.key,
            project_id: Uuid::from_u128(78),
            result: Ok(QueueState::default()),
        }));
        assert!(state.modal());
        assert!(state.receive_postponed(&PostponeResponse {
            serial: first.serial,
            key: first.key,
            project_id: first.project_id,
            result: Err(super::super::network::Failure {
                message: "Pause failed".into(),
                uncertain: false,
            }),
        }));
        assert!(state.modal());
        state.action(Action::Later, &work);
        let Work::Postpone(retry) = requests.try_recv().unwrap() else {
            panic!("Expected explicit pause retry");
        };
        assert!(state.receive_postponed(&PostponeResponse {
            serial: retry.serial,
            key: retry.key,
            project_id: retry.project_id,
            result: Ok(QueueState {
                playing: false,
                ..QueueState::default()
            }),
        }));
        refresh(&mut state, std::slice::from_ref(&question));
        assert!(!state.modal());
        state.open();
        state.action(Action::Primary, &work);
        let Work::Intervention(request) = requests.try_recv().unwrap() else {
            panic!("Expected answer")
        };
        assert_eq!(request.key, question.id);
        let QuestionAnswer::Submit { results } = request.answer else {
            panic!("Expected structured Ask result")
        };
        assert_eq!(results[0].selected_options, ["Alpha", "Beta"]);
        assert_eq!(
            results[0].custom_input.as_deref(),
            Some("  Additional target\nGamma  ")
        );
        assert_eq!(results[0].note, None);
        assert_eq!(
            results[1].custom_input.as_deref(),
            Some("Because the staged rollout passed.")
        );
    }

    #[test]
    fn empty_multi_selection_is_valid_but_note_only_single_selection_is_not() {
        let mut multi = ask(1);
        multi.questions[0].multi = true;
        let (work, requests) = mpsc::channel();
        let mut state = State::default();
        refresh(&mut state, &[multi]);
        state.action(Action::Primary, &work);
        let Work::Intervention(request) = requests.try_recv().unwrap() else {
            panic!("Expected select-none answer")
        };
        let QuestionAnswer::Submit { results } = request.answer else {
            panic!("Expected Ask result")
        };
        assert!(results[0].selected_options.is_empty());
        assert_eq!(results[0].custom_input, None);

        let mut state = State::default();
        refresh(&mut state, &[ask(2)]);
        state.action(Action::Note, &work);
        state.paste("This note is not a selected answer.");
        state.action(Action::Primary, &work);
        assert!(requests.try_recv().is_err());
        state.action(Action::Note, &work);
        assert_eq!(state.response.text, "This note is not a selected answer.");
    }

    #[test]
    fn other_capability_and_active_editor_control_submission_without_losing_drafts() {
        for multi in [false, true] {
            for submit_custom in [false, true] {
                let mut question = ask(1);
                question.questions[0].multi = multi;
                question.questions[0].options = serde_json::from_value(json!([
                    {"label":"Alpha","description":"Full description","preview":"Full preview"},
                    {"label":"Beta"}
                ]))
                .unwrap();
                question.questions[0].allow_custom_input = false;
                let (mut app, requests) = super::super::tests::app(false);
                app.form = None;
                refresh(&mut app.interventions, std::slice::from_ref(&question));
                let screen = render(&mut app);
                assert!(screen.contains("Full description"));
                assert!(screen.contains("Full preview"));
                assert!(
                    !app.interventions
                        .hits
                        .iter()
                        .any(|(_, a)| *a == Action::Choice(2))
                );
                app.interventions.action(Action::Choice(2), &app.work);
                assert!(!app.interventions.primary_enabled() || multi);

                question.questions[0].allow_custom_input = true;
                refresh(&mut app.interventions, &[question]);
                app.interventions.action(Action::Choice(0), &app.work);
                app.interventions.paste("note draft");
                app.interventions.action(Action::Choice(2), &app.work);
                assert!(!app.interventions.primary_enabled());
                app.interventions.paste("custom draft");
                app.interventions.action(Action::Choice(1), &app.work);
                assert_eq!(app.interventions.response.text, "note draft");
                if submit_custom {
                    app.interventions.action(Action::Choice(2), &app.work);
                    assert_eq!(app.interventions.response.text, "custom draft");
                }
                render(&mut app);
                let editors: Vec<_> = app
                    .interventions
                    .hits
                    .iter()
                    .filter(|(_, a)| matches!(a, Action::Input | Action::Note))
                    .collect();
                assert_eq!(editors.len(), 1);
                assert!(
                    editors[0].1
                        == if submit_custom {
                            Action::Input
                        } else {
                            Action::Note
                        }
                );
                app.interventions.action(Action::Primary, &app.work);
                let Work::Intervention(request) = requests.try_recv().unwrap() else {
                    panic!("Expected explicit Ask submission")
                };
                let QuestionAnswer::Submit { results } = request.answer else {
                    panic!("Expected structured Ask answer")
                };
                let expected = if multi {
                    vec!["Alpha", "Beta"]
                } else if submit_custom {
                    vec![]
                } else {
                    vec!["Beta"]
                };
                assert_eq!(results[0].selected_options, expected);
                assert_eq!(
                    results[0].custom_input.as_deref(),
                    submit_custom.then_some("custom draft")
                );
                assert_eq!(
                    results[0].note.as_deref(),
                    (!submit_custom).then_some("note draft")
                );
            }
        }
    }

    #[test]
    fn editor_activation_preserves_multiline_selection_and_esc_returns_to_navigation() {
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        refresh(&mut app.interventions, &[ask(1)]);
        render(&mut app);
        assert!(!app.interventions.primary_enabled());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        render(&mut app);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.interventions.focus, Some(Action::Input));
        assert!(!app.interventions.editing);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.interventions.editing);
        assert!(app.interventions.response.text.is_empty());
        app.interventions.paste("first line\nlast line");
        press(&mut app, KeyCode::Left, KeyModifiers::SHIFT);
        assert_eq!(app.interventions.response.selected_text().as_deref(), Some("e"));
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.interventions.focus, Some(Action::Input));
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.interventions.modal() && !app.interventions.editing);
        let cursor = app.interventions.response.cursor;
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.interventions.focus, Some(Action::Choice(0)));
        assert_eq!(app.interventions.response.cursor, cursor);
        render(&mut app);
        tab_to(&mut app, Action::Later);
        press(&mut app, KeyCode::Right, KeyModifiers::NONE);
        assert_eq!(app.interventions.focus, Some(Action::Primary));
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        assert_eq!(app.interventions.focus, Some(Action::Later));
        assert_eq!(app.interventions.response.text, "first line\nlast line");
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn queue_cards_open_and_footer_actions_have_distinct_focus_and_activation() {
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        let second = route(2);
        let id = second.id;
        refresh(&mut app.interventions, &[ask(1), second]);
        app.interventions.open();
        render_size(&mut app, 120, 48);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.interventions.focus, Some(Action::Select(id)));
        render_size(&mut app, 120, 48);
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.interventions.focus, Some(Action::Open(id)));
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        assert_eq!(app.interventions.focus, Some(Action::Later));
        press(&mut app, KeyCode::Right, KeyModifiers::NONE);
        assert_eq!(app.interventions.focus, Some(Action::Open(id)));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.interventions.current().unwrap().key, id);
        assert!(requests.try_recv().is_err());

        render(&mut app);
        assert!(!app.interventions.focus_hits().any(|(_, hit)| hit == Action::Primary));
        tab_to(&mut app, Action::Choice(1));
        assert_eq!(app.interventions.choice, None);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        render(&mut app);
        tab_to(&mut app, Action::Primary);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let Work::Intervention(request) = requests.try_recv().unwrap() else {
            panic!("Expected route confirmation");
        };
        assert_eq!(request.key, id);
        assert!(matches!(request.answer, QuestionAnswer::Routing { choice } if choice == "normal"));
        render(&mut app);
        assert_eq!(app.interventions.focus, Some(Action::Close));
        assert!(app.interventions.focus_hits().all(|(_, action)| action == Action::Close));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!app.interventions.modal());
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn uncertain_answer_only_exposes_reconciliation_after_an_authoritative_refresh() {
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        let pending = human(1);
        let id = pending.id;
        refresh(&mut app.interventions, std::slice::from_ref(&pending));
        render(&mut app);
        tab_to(&mut app, Action::Primary);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let Work::Intervention(request) = requests.try_recv().unwrap() else {
            panic!("Expected task completion");
        };
        app.interventions.receive(Response {
            serial: request.serial,
            key: id,
            result: Err(super::super::network::Failure {
                uncertain: true,
                message: "Disconnected".into(),
            }),
        });
        render(&mut app);
        assert!(!app.interventions.focus_hits().any(|(_, action)| {
            matches!(action, Action::Input | Action::Primary | Action::Reconcile)
        }));
        refresh(&mut app.interventions, &[pending]);
        render(&mut app);
        tab_to(&mut app, Action::Reconcile);
        assert!(app.interventions.uncertain.contains(&id));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!app.interventions.uncertain.contains(&id));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn question_stepper_is_one_stop_and_plain_arrows_do_not_change_the_page() {
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        let mut ask = ask(1);
        for id in ["second", "third"] {
            let mut question = ask.questions[0].clone();
            question.id = id.into();
            ask.questions.push(question);
        }
        refresh(&mut app.interventions, &[ask]);
        render(&mut app);
        tab_to(&mut app, Action::Question(1));
        press(&mut app, KeyCode::Left, KeyModifiers::SHIFT);
        assert_eq!(app.interventions.question_index, 0);
        press(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(app.interventions.question_index, 1);
        render(&mut app);
        assert_eq!(app.interventions.focus_hits().filter(|(_, a)| matches!(a, Action::Question(_))).count(), 1);
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        assert_eq!(app.interventions.question_index, 1);
        tab_to(&mut app, Action::Question(2));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.interventions.question_index, 2);
        render(&mut app);
        press(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(app.interventions.question_index, 2);
        press(&mut app, KeyCode::Char('<'), KeyModifiers::NONE);
        assert_eq!(app.interventions.question_index, 1);
        assert!(app.interventions.answers.iter().all(|answer| answer.selected.is_empty()));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn automatic_open_waits_for_edits_and_never_replaces_an_active_draft() {
        let first = ask(1);
        let second = route(2);
        let (mut app, requests) = super::super::tests::app(false);
        let serial = app.interventions.next_refresh();
        app.interventions
            .refresh(serial, std::slice::from_ref(&first), &[]);
        render(&mut app);
        assert!(!app.interventions.modal());
        app.form = None;
        render(&mut app);
        app.interventions
            .paste("Leave this unfinished answer alone.");
        let first_key = app.interventions.current().unwrap().key;
        let serial = app.interventions.next_refresh();
        app.interventions.refresh(serial, &[first, second], &[]);
        render(&mut app);
        assert_eq!(app.interventions.current().unwrap().key, first_key);
        assert_eq!(
            app.interventions.response.text,
            "Leave this unfinished answer alone."
        );
        app.interventions.dismiss();
        render(&mut app);
        assert!(!app.interventions.modal());
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn composer_click_and_cursor_follow_displayed_text() {
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        app.connections.scene.enabled = true;
        refresh(&mut app.interventions, &[ask(1)]);
        app.interventions.paste("abcdefghij");
        let mut terminal = Terminal::new(TestBackend::new(120, 48)).unwrap();
        let mut geometry = Geometry::default();
        terminal
            .draw(|frame| draw(frame, &mut app, &mut geometry))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let index = buffer
            .content
            .windows(10)
            .position(|cells| {
                cells
                    .iter()
                    .map(|cell| cell.symbol())
                    .eq(["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"])
            })
            .unwrap();
        let x = buffer.area.x + (index % usize::from(buffer.area.width)) as u16;
        let y = buffer.area.y + (index / usize::from(buffer.area.width)) as u16;
        let (column, row) = (x + 5, y);
        app.interventions.mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &app.work,
        );
        app.interventions.key(
            KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
            &app.work,
            &mut app.clipboard,
        );
        assert_eq!(app.interventions.response.text, "abcde!fghij");
        app.started = std::time::Instant::now();
        terminal
            .draw(|frame| draw(frame, &mut app, &mut geometry))
            .unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!((cursor.x, cursor.y), (x + 6, y));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn intervention_destinations_use_snapshot_owner_local_numbers() {
        let (app, _) = super::super::tests::app(false);
        let managed_agents = [41, 42].map(|owner| herdr_trackr::types::ManagedAgent {
            id: Uuid::from_u128(owner),
            project_id: app.project_id.unwrap(),
            name: "Same name".into(),
            model: "provider/same".into(),
            color: "#89b4fa".into(),
            paused: false,
        }).to_vec();
        let tasks = [0, 1, 0, 1, 0, 1, 0].into_iter().enumerate().map(|(index, owner)| {
            let mut task = app.tasks[0].clone();
            task.id = Uuid::from_u128(index as u128 + 1);
            task.title = format!("Item{index}");
            task.agent_id = Some(managed_agents[owner].id);
            task.assigned_agent = Some(managed_agents[owner].clone());
            task
        }).collect();
        let mut snapshot = ActivitySnapshot {
            project: app.projects[0].clone(),
            queue: QueueState::default(),
            tasks,
            managed_agents,
            task_numbers: Vec::new(),
            generations: json!({}),
            decisions: json!({}),
        };
        snapshot.number_tasks(&app.hierarchy, app.roster.hierarchy_available());
        assert_eq!(snapshot.task_numbers, [1, 1, 2, 2, 3, 3, 4]);
        for (index, task) in snapshot.tasks.iter().enumerate() {
            assert_eq!(
                destination(&super::super::connection::task_ref(task.id), &snapshot),
                format!("Task {} · Item{index}", index / 2 + 1)
            );
        }
    }

    #[test]
    fn canonical_listing_does_not_infer_ownership_or_duplicate_legacy_prompts() {
        let question = ask(1);
        let (app, _) = super::super::tests::app(false);
        let task = app.tasks[0].clone();
        let snapshot = ActivitySnapshot {
            project: Project {
                max_agents: 16,
                id: task.project_id,
                name: "Unrelated project".into(),
                max_parallel_tasks: 1,
                workspace_binding: Default::default(),
            },
            queue: QueueState {
                active_task_ids: vec![task.id],
                ask_user_prompt: Some(AskUserPrompt {
                    prompt_id: question.id.to_string(),
                    intent: "Legacy".into(),
                    questions: Vec::new(),
                }),
                ..QueueState::default()
            },
            tasks: vec![task],
            managed_agents: Vec::new(),
            task_numbers: vec![1],
            generations: json!({"generations":[]}),
            decisions: json!({"decisions":[]}),
        };
        let mut state = State::default();
        let serial = state.next_refresh();
        state.refresh(serial, &[question.clone(), question], &[snapshot]);
        state.open();
        assert!(matches!(state.surface, Some(Surface::Detail(_))));
        assert_eq!(state.current().unwrap().project_id, None);
        assert!(!state.project_pending(app.project_id));
    }

    #[test]
    fn route_selection_and_hover_require_explicit_confirmation_and_keep_normal_id() {
        let question = route(1);
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        refresh(&mut app.interventions, std::slice::from_ref(&question));
        render(&mut app);
        let card = app
            .interventions
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::Choice(_)))
            .unwrap()
            .0;
        app.interventions.mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: card.x + 1,
                row: card.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &app.work,
        );
        assert_eq!(app.interventions.choice, None);
        app.interventions.action(Action::Choice(1), &app.work);
        render(&mut app);
        assert!(requests.try_recv().is_err());
        app.interventions.action(Action::Primary, &app.work);
        let Work::Intervention(request) = requests.try_recv().unwrap() else {
            panic!("Expected route confirmation")
        };
        assert_eq!(request.key, question.id);
        assert!(matches!(request.answer, QuestionAnswer::Routing { choice } if choice == "normal"));
    }

    #[test]
    fn remote_resolution_closes_only_its_modal_and_does_not_answer_the_next_question() {
        let first = ask(1);
        let next = ask(2);
        let (work, requests) = mpsc::channel();
        let mut state = State::default();
        refresh(&mut state, std::slice::from_ref(&first));
        state.paste("Old draft");
        refresh(&mut state, std::slice::from_ref(&next));
        state.action(Action::Primary, &work);
        assert!(!state.modal());
        assert!(requests.try_recv().is_err());
        state.open();
        assert_eq!(state.current().unwrap().key, next.id);
        assert!(state.response.text.is_empty());
        let mut resolved = first;
        resolved.status = QuestionStatus::Answered;
        assert!(!state.receive(Response {
            serial: 999,
            key: resolved.id,
            result: Ok(resolved)
        }));
        assert_eq!(state.current().unwrap().key, next.id);
    }

    #[test]
    fn expansion_roundtrip_preserves_the_manually_scrolled_reply_viewport() {
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        refresh(&mut app.interventions, &[human(1)]);
        app.interventions.action(Action::Input, &app.work);
        app.interventions.paste(
            &(0..30)
                .map(|index| format!("Reply line {index:02}\n"))
                .collect::<String>(),
        );
        render_size(&mut app, 160, 50);
        for _ in 0..2 {
            let area = app.interventions.input_area;
            app.interventions.mouse(
                MouseEvent {
                    kind: MouseEventKind::ScrollUp,
                    column: area.x,
                    row: area.y,
                    modifiers: KeyModifiers::NONE,
                },
                &app.work,
            );
        }
        let before = render_size(&mut app, 160, 50);
        app.interventions.key(
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
            &app.work,
            &mut app.clipboard,
        );
        render_size(&mut app, 160, 50);
        app.interventions.key(
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
            &app.work,
            &mut app.clipboard,
        );
        assert_eq!(render_size(&mut app, 160, 50), before);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn long_instructions_scroll_to_the_end_without_changing_composer() {
        let mut question = human(1);
        question.intent = format!(
            "FIRST INSTRUCTION\n{}\nFINAL INSTRUCTION",
            (0..80)
                .map(|index| format!("Step {index}\n"))
                .collect::<String>()
        );
        question.questions.clear();
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        refresh(&mut app.interventions, &[question]);
        app.interventions.action(Action::Input, &app.work);
        app.interventions.paste("Keep these completion notes.");
        app.interventions.action(Action::Information, &app.work);
        assert!(render(&mut app).contains("FIRST INSTRUCTION"));
        for _ in 0..100 {
            app.interventions.key(
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                &app.work,
                &mut app.clipboard,
            );
        }
        assert!(render(&mut app).contains("FINAL INSTRUCTION"));
        assert_eq!(
            app.interventions.response.text,
            "Keep these completion notes."
        );
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn task_information_uses_snapshot_and_supports_selection_without_mutation() {
        let (mut app, requests) = super::super::tests::app(false);
        app.form = None;
        let mut task = app.tasks[0].clone();
        task.id = Uuid::from_u128(100);
        task.title = "Actual task title".into();
        task.description = Some("First description line\nSecond description line".into());
        let mut question = human(1);
        question.project_id = Some(task.project_id);
        let snapshot = ActivitySnapshot {
            project: Project {
                max_agents: 16,
                id: task.project_id,
                name: "Selected project".into(),
                max_parallel_tasks: 1,
                workspace_binding: Default::default(),
            },
            queue: QueueState::default(),
            tasks: vec![task],
            managed_agents: Vec::new(),
            task_numbers: vec![1],
            generations: json!({}),
            decisions: json!({}),
        };
        let serial = app.interventions.next_refresh();
        app.interventions.refresh(serial, &[question], &[snapshot]);
        render(&mut app);
        let expected = "Actual task title\n\nFirst description line\nSecond description line";
        app.interventions.action(Action::Information, &app.work);
        app.interventions.key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            &app.work,
            &mut app.clipboard,
        );
        assert_eq!(
            app.interventions.information.selected_text().as_deref(),
            Some(expected)
        );
        let grip_at = |screen: &str| {
            let offset = screen
                .chars()
                .position(|character| character == '╴')
                .expect("The read-only Information box has a visible resize grip");
            ((offset % 120) as u16, (offset / 120) as u16)
        };
        let original_grip = grip_at(&render_size(&mut app, 120, 50));
        for (kind, column, row) in [
            (
                MouseEventKind::Down(MouseButton::Left),
                original_grip.0,
                original_grip.1,
            ),
            (
                MouseEventKind::Drag(MouseButton::Left),
                original_grip.0,
                original_grip.1.saturating_sub(2),
            ),
            (
                MouseEventKind::Up(MouseButton::Left),
                0,
                original_grip.1.saturating_sub(2),
            ),
        ] {
            app.interventions.mouse(
                MouseEvent {
                    kind,
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
                &app.work,
            );
        }
        let resized = render_size(&mut app, 120, 50);
        assert_eq!(grip_at(&resized).1, original_grip.1 - 2);
        assert_eq!(app.interventions.information.text, expected);
        assert_eq!(
            app.interventions.information.selected_text().as_deref(),
            Some(expected)
        );
        assert!(requests.try_recv().is_err());
        for code in [
            KeyCode::Delete,
            KeyCode::Backspace,
            KeyCode::Enter,
            KeyCode::Char('!'),
        ] {
            app.interventions.key(
                KeyEvent::new(code, KeyModifiers::NONE),
                &app.work,
                &mut app.clipboard,
            );
        }
        app.interventions.paste("Must not replace the selection");
        app.interventions.key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &app.work,
            &mut app.clipboard,
        );
        assert_eq!(app.clipboard.paste().unwrap(), expected);
        assert_eq!(app.interventions.information.text, expected);
        assert_eq!(
            app.interventions.information.selected_text().as_deref(),
            Some(expected)
        );
        app.interventions.action(Action::Input, &app.work);
        app.interventions.paste("Completion note");
        app.interventions.action(Action::Primary, &app.work);
        let Work::Intervention(request) = requests.try_recv().unwrap() else {
            panic!("Expected task completion");
        };
        assert!(
            matches!(request.answer, QuestionAnswer::PromptUserToCompleteTask {
            outcome: HumanOutcome::Finished, response: Some(note)
        } if note == "Completion note")
        );
    }

    #[test]
    fn pre_write_poll_does_not_reopen_a_resolved_intervention() {
        let question = human(1);
        let (work, requests) = mpsc::channel();
        let mut state = State::default();
        refresh(&mut state, std::slice::from_ref(&question));
        state.paste("Completed with the required credentials.");
        state.action(Action::Primary, &work);
        let Work::Intervention(request) = requests.try_recv().unwrap() else {
            panic!("Expected completion")
        };
        assert!(matches!(
            request.answer,
            QuestionAnswer::PromptUserToCompleteTask {
                outcome: HumanOutcome::Finished,
                ..
            }
        ));
        let mut resolved = question.clone();
        resolved.status = QuestionStatus::Answered;
        assert!(state.receive(Response {
            serial: request.serial,
            key: request.key,
            result: Ok(resolved)
        }));
        state.refresh(1, &[question], &[]);
        assert!(!state.has_pending());
        assert!(!state.modal());
    }

}
