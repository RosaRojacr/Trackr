//! Context paper: attested owner authoring and independently scoped historical working copies.
mod runtime;
mod composition;
mod scrollbar;
mod viewer;
mod working;
mod owner;
mod owner_tree;
mod inline;
mod presets;
mod markdown;
mod category_menu;
mod focus;
mod search_source;
mod find;
use composition::{WindowUsage, group_ink};
use super::{Clipboard, NativeKey, summary, view};
use crate::tui::graphics::{HeaderButton, Icon, IconKind, Scene};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use herdr_trackr::types::Task;
use herdr_trackr::inspection::owner::LocalSourceKind;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Style},
    widgets::{Block, BorderType, Borders, Paragraph},
};
use std::time::{Duration, Instant};
use uuid::Uuid;

mod details;
mod tree;
mod grouping;
use tree::Node;

const BG: Color = Color::Rgb(17, 16, 21);
const PAPER: Color = Color::Rgb(21, 19, 26);
const EDGE: Color = Color::Rgb(100, 84, 106);
const FG: Color = Color::Reset;
const LINE_NUMBER: Color = Color::Rgb(170, 164, 176);
const LILAC: Color = Color::Rgb(209, 161, 217);
const ACTIVE: Color = Color::Rgb(48, 35, 55);
const RAIL: Color = Color::Rgb(54, 41, 63);
const UNKNOWN: &str = "Unavailable";
const READ_ONLY_HOLD: Duration = Duration::from_millis(2500);
const READ_ONLY_FADE: Duration = Duration::from_millis(500);
// The final two buckets are reported session measurements, not editable draft destinations.
const DRAFT_GROUPS: usize = 12;
const GROUPS: [(&str, &str); DRAFT_GROUPS + 2] = [
    ("▤", "System Prompt"),
    ("▧", "Instruction Files"),
    ("‹/›", "Skills"),
    ("⚒", "Built-in Tools"),
    ("◇", "Custom Tools"),
    ("◌", "User Messages"),
    ("✧", "Assistant Messages"),
    ("⊘", "Private Reasoning"),
    ("▱", "Tool Calls"),
    ("⬡", "Tool Output"),
    ("⟳", "Auto-Compact Buffer"),
    ("□", "Free Space"),
    ("▥", "Tool Definitions"),
    ("▦", "System Context"),
];
const CATEGORY_ICONS: [IconKind; GROUPS.len()] = [
    IconKind::Document, IconKind::Duplicate, IconKind::Connect, IconKind::Edit,
    IconKind::Orchestrate, IconKind::TaskMessage, IconKind::TaskPerson,
    IconKind::Radio(false), IconKind::Layers, IconKind::Cube, IconKind::Refresh,
    IconKind::Checkbox(false), IconKind::Orchestrate, IconKind::Layers,
];

#[derive(Clone)]
pub(super) enum Owner {
    Managed(Uuid, Uuid),
    Native(NativeKey),
    Task { project: Uuid, id: Uuid, owner: Option<herdr_trackr::inspection::ContextOwner>, session: Option<String> },
}

impl Owner {
    fn task_owner(t: &Task) -> Option<herdr_trackr::inspection::ContextOwner> {
        use herdr_trackr::inspection::ContextOwner;
        if let Some(s) = &t.native_source {
            return Some(ContextOwner::Native { agent_id: s.agent_id.clone(), occupancy_id: s.occupancy_id?, prompt_id: s.prompt_id.clone() });
        }
        t.agent_id.map(|agent_id| ContextOwner::Managed { agent_id })
    }

    pub(super) fn pinned(t: &Task) -> Self {
        Self::Task { project: t.project_id, id: t.id, owner: Self::task_owner(t),
            session: t.native_source.as_ref().map(|s| s.session_id.clone()) }
    }

    fn matches_task(&self, t: &Task) -> bool {
        match self {
            Self::Managed(project, agent) => t.project_id == *project && t.agent_id == Some(*agent) && t.native_source.is_none(),
            Self::Native(key) => Self::native_task(key, t),
            Self::Task { project, id, owner, session } => t.id == *id && t.project_id == *project
                && t.native_source.as_ref().map(|s| s.session_id.as_str()) == session.as_deref()
                && match (owner, &t.native_source) {
                    (Some(herdr_trackr::inspection::ContextOwner::Managed { agent_id }), None) => t.agent_id == Some(*agent_id),
                    (Some(herdr_trackr::inspection::ContextOwner::Native { agent_id, occupancy_id, prompt_id }), Some(s)) =>
                        s.occupancy_id == Some(*occupancy_id) && &s.agent_id == agent_id && &s.prompt_id == prompt_id,
                    (None, _) => Inspector::unbound_task(t),
                    _ => false,
                },
        }
    }

    fn native_task(key: &NativeKey, t: &Task) -> bool {
        t.project_id == key.project && t.native_source.as_ref().is_some_and(|s|
            !s.agent_deleted && s.endpoint == key.endpoint && Some(s.workspace_durable_id) == key.durable_id
            && s.agent_id == key.agent_id && s.tab_id == key.tab_id && key.occupancy_id.is_some()
            && s.occupancy_id == key.occupancy_id && !matches!(s.activity,
                herdr_trackr::types::NativeTaskActivity::Archived | herdr_trackr::types::NativeTaskActivity::Offline))
    }

    fn select_task<'a>(&self, tasks: &'a [Task], chosen: Option<Uuid>) -> (Option<&'a Task>, [Option<Uuid>; 2]) {
        let mut matching = tasks.iter().filter(|t| self.matches_task(t));
        let selected = match chosen {
            Some(id) => matching.clone().find(|t| t.id == id),
            None if matches!(self, Self::Managed(..)) => matching.clone().rev()
                .find(|t| t.execution_state == herdr_trackr::types::ExecutionState::Running)
                .or_else(|| matching.clone().next_back()),
            None => matching.clone().next_back(),
        };
        if matches!(self, Self::Task { .. }) { return (selected, [None; 2]); }
        let mut first = None;
        let mut last = None;
        let mut steps = [None; 2];
        let id = selected.map(|t| t.id);
        for t in &mut matching {
            if Some(t.id) == id { steps[0] = last; }
            if last.is_some() && last == id { steps[1] = Some(t.id); }
            first.get_or_insert(t.id);
            last = Some(t.id);
        }
        if first != last || selected.is_none() {
            steps = [steps[0].or(last), steps[1].or(first)];
        } else { steps = [None; 2]; }
        (selected, steps)
    }
}
enum Presentation {
    Message,
    Checklist(String),
    Tool(viewer::ToolView),
    // An independently attested source, never an assembled entry or an edit target.
    LocalSource { kind: LocalSourceKind, id: String },
}
struct Entry {
    group: usize,
    label: std::borrow::Cow<'static, str>,
    tool: Option<usize>,
    text: String,
    formatted: Option<Presentation>,
    estimate: Option<usize>,
    available: bool,
    truncated: bool,
    timestamp_ms: Option<u64>,
}
impl Entry {
    fn local_source(&self) -> Option<(LocalSourceKind, &str)> {
        match &self.formatted {
            Some(Presentation::LocalSource { kind, id }) => Some((*kind, id.as_str())),
            _ => None,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum InspectorAction { DiscardText, SaveText, SavePreset, LoadPreset, SaveAll, DiscardAll, CopyRaw, Close }

impl InspectorAction {
    const FOOTER: [Self; 4] = [Self::SavePreset, Self::LoadPreset, Self::CopyRaw, Self::Close];
    const fn focus(self) -> usize {
        match self { Self::SavePreset => 23, Self::LoadPreset => 24, Self::CopyRaw => 5,
            Self::Close => 6, Self::SaveText => 28, Self::DiscardText => 29,
            Self::SaveAll => 30, Self::DiscardAll => 31 }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Hit {
    Row(usize),
    Disclosure(usize),
    Owner(Option<bool>),
    Task(Option<bool>),
    Tree,
    TreeView(bool),
    FindStep(bool),
    Summary,
    Work(working::Command),
    Tab(usize),
    Body,
    ToolFold(viewer::ToolFold),
    ReferenceDocs,
    ToolField(usize),
    Wrap,
    Action(InspectorAction),
}
pub(super) enum Exit {
    Step(bool),
    Stay,
    Close,
}
#[derive(Clone, Copy, PartialEq)]
struct Row(usize, Option<usize>);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Page { Live, History, LegacyHistory }

pub(super) struct Inspector {
    pub(super) owner: Owner,
    owner_panel: Option<owner::Panel>,
    owner_tree: owner_tree::OwnerTree,
    preset: Option<Box<presets::Dialog>>,
    rendered_preset: Option<owner::PresetGuard>,
    pub(super) page: Page,
    agent: String,
    pub(super) agent_ink: Color,
    multiple_owners: bool,
    task: String,
    task_id: Option<Uuid>,
    chosen_task: Option<Uuid>,
    task_steps: [Option<Uuid>; 2],
    loaded: bool,
    usage: WindowUsage,
    captured: composition::CapturedText,
    runtime: runtime::Sample,
    public_sources: Vec<find::Public>,
    history_replies: bool,
    working: working::Working,
    category_menu: Option<category_menu::Menu>,
    tools: Vec<String>,
    legend_scroll: u16,
    legend_max: u16,
    entries: Vec<Entry>,
    rows: Vec<Node>,
    category_rows: Vec<tree::CategoryRow>,
    tool_rows: std::collections::HashMap<(usize, usize), tree::Branch>,
    expanded: Vec<bool>,
    grouping: grouping::Grouping,
    collapsed_tools: Vec<(usize, usize)>,
    tree_offset: usize,
    tree_slots: usize,
    row: usize,
    tab: usize,
    auto_tool_tab: bool, // private reader only, until the operator explicitly chooses a presentation
    focused_tab: usize,
    focus: usize,
    focus_row: Option<usize>,
    focus_fold: Option<viewer::ToolFold>,
    reference_view: Option<(Uuid, viewer::ToolView)>,
    focus_field: Option<usize>,
    scroll: usize,
    max_scroll: usize,
    document: viewer::Document,
    paper: viewer::Paper,
    horizontal: usize,
    max_horizontal: usize,
    chronological: bool,
    focused_chronological: bool,
    hits: Vec<(Rect, Hit)>,
    pointer: Option<(u16, u16)>,
    read_only_tip: Option<(Rect, Instant)>,
    pressed_action: Option<InspectorAction>,
    notice: String,
    jump: Option<String>,
    find: Option<find::Find>,
    return_view: Option<ReadingPosition>,
}

struct ReadingPosition {
    focus: usize,
    focus_row: Option<usize>,
    focused_chronological: bool,
    tab: usize,
    focused_tab: usize,
    scroll: usize,
    horizontal: usize,
    mark: Option<viewer::Mark>,
}
impl Inspector {
    pub(super) fn new(owner: Owner, name: String) -> Self {
        Self {
            owner,
            owner_panel: None,
            owner_tree: Default::default(),
            preset: None,
            rendered_preset: None,
            page: Page::History,
            agent: name,
            agent_ink: Color::White,
            multiple_owners: false,
            task: UNKNOWN.into(),
            task_id: None,
            chosen_task: None,
            task_steps: [None; 2],
            loaded: false,
            usage: WindowUsage::default(),
            captured: composition::CapturedText::default(),
            runtime: runtime::Sample::default(),
            public_sources: Vec::new(),
            history_replies: false,
            working: working::Working::default(),
            tools: Vec::new(),
            category_menu: None,
            legend_scroll: 0,
            legend_max: 0,
            entries: vec![],
            rows: vec![],
            category_rows: Vec::new(),
            tool_rows: Default::default(),
            expanded: vec![false; GROUPS.len()],
            grouping: grouping::Grouping::default(),
            collapsed_tools: Vec::new(),
            tree_offset: 0,
            auto_tool_tab: false,
            tree_slots: 0,
            row: 5,
            tab: 1,
            focused_tab: 1,
            focus: 0,
            focus_row: None,
            focus_fold: None,
            reference_view: None,
            focus_field: None,
            scroll: 0,
            max_scroll: 0,
            document: viewer::Document::default(),
            paper: viewer::Paper::default(),
            horizontal: 0,
            max_horizontal: 0,
            chronological: false,
            focused_chronological: false,
            hits: vec![],
            pointer: None,
            read_only_tip: None,
            pressed_action: None,
            notice: String::new(),
            jump: None,
            find: None,
            return_view: None,
        }
    }
    pub(super) fn roster(owner: Owner, name: String, api: &str) -> Self {
        let panel = owner::Panel::new(&owner, api);
        Self { owner_panel: Some(panel), page: Page::Live, auto_tool_tab: true, ..Self::new(owner, name) }
    }

    pub(super) fn show_legacy_history(&mut self, project: Uuid) {
        if self.owner_panel.is_none() || !matches!(self.owner, Owner::Managed(id, _) if id == project) { return; }
        // A positive source descriptor, never a failed owner read, selects this
        // projection. Drop any live reader and bind only to published task data.
        self.owner_panel = None;
        self.page = Page::LegacyHistory;
        self.reset_sample();
    }

    pub(super) fn focus_owner(&mut self) { self.focus = 8; }
    pub(super) fn set_owner_switching(&mut self, enabled: bool) { self.multiple_owners = enabled && !matches!(self.owner, Owner::Task { .. }); }
    pub(super) fn load(&mut self, tasks: &[Task], reader: Option<&(String, std::path::PathBuf)>) {
        if self.page == Page::Live {
            // Do not race a submitted mutation's receipt with a pre-write projection.
            // Otherwise incorporate any new sample before processing chooser results.
            if !self.preset.as_ref().is_some_and(|dialog| dialog.submitted()) { self.poll_owner(); }
            self.poll_preset();
            if self.find.is_some() { self.refresh_find(&[]); }
            return;
        }
        // An assignment is evidence about this task, not proof that its text remains in a provider window.
        let (task, steps) = self.owner.select_task(tasks, self.chosen_task);
        self.task_steps = steps;
        if let Some(reader) = reader.filter(|_| self.page != Page::LegacyHistory) {
            if self.loaded && (self.runtime.basis.is_none() || !self.working.bound_to(task, reader)) {
                self.reset_sample();
            }
            self.load_authorized(task, reader);
            self.working.bind(task, reader);
        } else {
            self.load_public(task);
        }
        if self.find.is_some() {
            self.sync_grouping();
            self.refresh_find(tasks);
        }
    }

    // Public task history is a companion, never part of the loaded snapshot.
    // Keep it out of editing, exports, and owner measurements.
    pub(super) fn sync_public_sources(&mut self, tasks: &[Task], managed: Option<&NativeKey>) {
        let pane = match &self.owner {
            Owner::Managed(_, _) => managed,
            Owner::Native(key) => Some(key),
            Owner::Task { .. } => None,
        };
        // A busy worker may attest the session without supplying a snapshot.
        // Never manufacture a live epoch, loaded entry, or edit grant for history.
        let document = self.owner_panel.as_ref().filter(|p| !p.stored_locked())
            .and_then(owner::Panel::document).filter(|d| d.connected == Some(true));
        let scope = document.and_then(|d| d.live_scope.as_ref())
            .filter(|s| !s.epoch.is_nil() && !s.session_id.is_empty());
        let busy = self.page == Page::Live && document.is_some_and(|d| d.live.is_none()
            || self.owner_panel.as_ref().is_some_and(owner::Panel::future_only));
        let history = busy && pane.zip(scope).is_some_and(|(key, scope)| tasks.iter().any(|t|
            t.execution_output.as_ref().is_some_and(|text| !text.is_empty()) && Owner::native_task(key, t)
            && t.native_source.as_ref().is_some_and(|s| s.session_id == scope.session_id)));
        let session = if history { scope.map(|s| s.session_id.as_str()) } else { self.runtime.session_id.as_deref() };
        let relevant = self.page == Page::Live && self.tab != 2 && !self.selection_projectable()
            && (history && self.rows.get(self.row) == Some(&Node::Category(6))
                || self.runtime.owner_epoch.is_some() && self.runtime.basis != Some(UNKNOWN)
                    && self.owner_panel.as_ref().is_none_or(|_| scope.is_some_and(|s|
                        Some(s.epoch) == self.runtime.owner_epoch && Some(s.session_id.as_str()) == session))
                    && matches!(self.rows.get(self.row), Some(Node::Category(5 | 6 | 9))));
        let mut count = 0;
        let mut changed = false;
        if relevant && let (Some(key), Some(session)) = (pane, session) {
            for task in tasks.iter().filter(|t| Owner::native_task(key, t)
                && t.native_source.as_ref().is_some_and(|s| s.session_id == session))
            {
                if history && !task.execution_output.as_ref().is_some_and(|text| !text.is_empty()) { continue; }
                if let Some(old) = self.public_sources.get_mut(count) {
                    if !old.unchanged(task) { *old = find::Public::new(task); changed = true; }
                } else {
                    self.public_sources.push(find::Public::new(task));
                    changed = true;
                }
                count += 1;
            }
        }
        if self.history_replies != history {
            self.history_replies = history;
            self.rebuild();
            changed = true;
        }
        if changed || count != self.public_sources.len() {
            self.public_sources.truncate(count);
            self.document = viewer::Document::default();
        }
    }

    fn load_public(&mut self, task: Option<&Task>) {
        self.working.unbind();
        if self.runtime.basis.is_some() { self.reset_sample(); }
        if self.loaded && self.task_id == task.map(|t| t.id)
            && (self.runtime.state == task.map(|t| t.execution_state) || self.working.has_snapshot()) { return; }
        self.reset_sample();
        self.runtime.state = task.map(|t| t.execution_state);
        self.loaded = true;
        if let Some(t) = task {
            self.task = if t.native_source.is_some() {
                format!("Last observed: {}", t.title)
            } else {
                t.title.clone()
            };
            self.task_id = Some(t.id);
            search_source::visit_public_task(t, |group, name, label, text| {
                let tool = name.map(|name| {
                    self.tools.push(name.into());
                    self.tools.len() - 1
                });
                let formatted = match label {
                    "Task request" => Some(Presentation::Message),
                    "Task result" if t.native_source.is_some() => Some(Presentation::Message),
                    "Published checklist" => t.native_source.as_ref().and_then(|s| s.todo.as_ref())
                        .map(|todo| Presentation::Checklist(format_checklist(&todo.phases))),
                    _ => None,
                };
                self.entries.push(Entry {
                    group, tool, label: label.into(), text: text.into(), formatted,
                    estimate: Some(text.len().div_ceil(4)), available: true, truncated: false, timestamp_ms: None,
                });
            });
        } else if self.page == Page::LegacyHistory {
            self.task = "No published tasks".into();
        }
        self.captured = composition::CapturedText::from_entries(&self.entries);
        self.expanded[5] = true;
        self.expanded[6] = true;
        self.expanded[9] = true;
        self.rebuild();
        // Show a published tool result when available, without fabricating a response
        // for sessions whose only public evidence is the assigned request.
        let initial = if self.entries.iter().any(|e| e.group == 9) {
            Some(Node::Category(9))
        } else {
            self.entries.iter().position(|e| e.label == "Task request").map(Node::Entry)
        };
        self.row = initial.and_then(|node| self.rows.iter().position(|r| *r == node)).unwrap_or(0);
    }

    fn unbound_task(t: &Task) -> bool {
        t.native_source.as_ref().map_or(t.agent_id.is_none(), |s| s.occupancy_id.is_none())
    }

    fn reset_sample(&mut self) {
        let (multiple, focus, tab) = (self.multiple_owners, self.focus, self.tab);
        let auto_tool_tab = self.auto_tool_tab;
        let (chosen, steps) = (self.chosen_task, self.task_steps);
        let ink = self.agent_ink;
        let panel = self.owner_panel.take();
        let page = self.page;
        *self = Self::new(self.owner.clone(), self.agent.clone());
        self.owner_panel = panel;
        self.page = page;
        self.agent_ink = ink;
        self.chosen_task = chosen;
        self.task_steps = steps;
        self.multiple_owners = multiple;
        self.focus = focus;
        self.set_tab(tab);
        self.auto_tool_tab = auto_tool_tab;
    }
    fn back(&mut self) -> Exit {
        if let Some(saved) = self.return_view.take() {
            self.tab = saved.tab;
            self.focused_tab = saved.focused_tab;
            self.horizontal = saved.horizontal;
            self.focus = saved.focus;
            self.focus_row = saved.focus_row;
            self.focused_chronological = saved.focused_chronological;
            self.scroll = saved.scroll;
            self.paper.restore = saved.mark;
            Exit::Stay
        } else if self.working.has_unsaved() {
            self.working.request_close();
            Exit::Stay
        } else if self.guard_edits() {
            Exit::Stay
        } else {
            Exit::Close
        }
    }
    fn activate(&mut self, hit: Hit, clipboard: &mut Clipboard) -> Exit {
        self.notice.clear();
        if let Hit::Action(action) = hit { self.focus = action.focus(); }
        match hit {
            Hit::Row(n) => {
                self.focus = 0;
                self.focus_row = None;
                self.select_tree_row(n);
            }
            Hit::Disclosure(n) => {
                self.focus = 15;
                self.focus_row = Some(n);
                self.toggle_branch(n);
            }
            Hit::Owner(step) => {
                self.focus_owner();
                if self.multiple_owners && let Some(forward) = step && !self.guard_edits() { return Exit::Step(forward); }
            }
            Hit::Task(step) => {
                self.focus = 20;
                if let Some(id) = step.and_then(|forward| self.task_steps[usize::from(forward)]) {
                    if self.guard_edits() { return Exit::Stay; }
                    self.chosen_task = Some(id);
                    self.reset_sample();
                }
            }
            Hit::FindStep(forward) => {
                if let Some(find) = &mut self.find { find.click_step(forward); }
            }
            Hit::Tree => self.focus = 0,
            Hit::Work(command) => {
                self.focus = match command {
                    working::Command::New => 9, working::Command::Edit => 10,
                    working::Command::Delete => 11, working::Command::Write => 2,
                    working::Command::Browse | working::Command::Move | working::Command::NewSubcategory => 0,
                };
                self.open_work(command);
            }
            Hit::Summary => self.focus = 7,
            Hit::Tab(n) => {
                self.focus = 1;
                self.auto_tool_tab = false;
                self.set_tab(n);
            }
            Hit::Body if self.page != Page::LegacyHistory && self.tab != 2 && self.return_view.is_none() && self.runtime.basis.is_none()
                && self.task_id.is_some() && self.items().next().is_some() => self.open_work(working::Command::Write),
            Hit::Body => self.focus = 2,
            Hit::ToolFold(fold) => self.toggle_tool_fold(fold),
            Hit::ReferenceDocs => self.toggle_reference_docs(),
            Hit::ToolField(field) => self.edit_tool_field(field),
            Hit::Wrap => {
                self.focus = 14;
                self.toggle_wrap();
            }
            Hit::TreeView(chronological) => {
                self.focus = 4;
                self.focused_chronological = chronological;
                self.set_tree_view(chronological);
            }
            Hit::Action(action @ (InspectorAction::DiscardText | InspectorAction::SaveText |
                InspectorAction::SaveAll | InspectorAction::DiscardAll)) => self.edit_action(action),
            Hit::Action(InspectorAction::SavePreset) => self.open_preset(true),
            Hit::Action(InspectorAction::LoadPreset) => {
                if !self.guard_edits() { self.open_preset(false); }
            }
            Hit::Action(InspectorAction::CopyRaw) => self.copy(false, clipboard),
            Hit::Action(InspectorAction::Close) => return self.back(),
        }
        Exit::Stay
    }
    fn copy(&mut self, formatted: bool, clipboard: &mut Clipboard) {
        if self.observation_index() {
            self.notice = "Select one input to copy. This list isn’t the request itself.".into();
            return;
        }
        let (readable, missing, truncated) = self.items().fold((0, 0, false), |(r, m, t), e| {
            (r + usize::from(e.available), m + usize::from(!e.available), t || e.truncated)
        });
        if truncated {
            self.notice = "Can’t copy the selection because some text was cut off.".into();
            return;
        }
        if readable == 0 {
            self.notice = if missing == 0 { "No content to copy" } else { "No text available to copy. Clipboard unchanged." }.into();
            return;
        }
        let value = self.copy_text(formatted);
        self.notice = clipboard.copy(&value).map_or_else(|e| e, |()| match (readable, missing) {
            (_, n) if n > 0 => format!("Copied: {readable}. Skipped (metadata only): {missing}."),
            (1, _) => "Copied".into(),
            _ => format!("Copied {readable} items, separated by blank lines."),
        });
    }
    fn append_query(input: &mut String, chars: impl Iterator<Item = char>) {
        for ch in chars.take_while(|ch| !ch.is_control()) {
            if input.len() + ch.len_utf8() > 256 { break; }
            input.push(ch);
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some(dialog) = &mut self.preset { dialog.paste(text); return; }
        if let Some(panel) = self.owner_panel.as_mut().filter(|p| p.paper_active()) {
            if panel.inline() && (self.tab == 2 || self.focus != 2) { return; }
            panel.paste(text);
            return;
        }
        if self.category_menu.is_some() { return; }
        if self.find.is_some() { self.find_paste(text); return; }
        if self.working.active { self.working.paste(text); self.paper.follow=true; return; }
        if let Some(input) = &mut self.jump {
            Self::append_query(input, text.chars());
        }
    }

    fn open_work(&mut self, command: working::Command) {
        if self.page == Page::LegacyHistory { return; }
        if self.page == Page::Live {
            if self.selected().and_then(|Row(_,i)| i).is_some_and(|i| self.entries[i].local_source().is_some())
                && command != working::Command::New {
                self.notice = "File preview only. Edit or remove the entry under Agent inputs to leave the file unchanged.".into();
                return;
            }
            let node = self.rows.get(self.row).copied();
            if command == working::Command::Delete && let Some(n @ Node::Category(g)) = node
                && let Some(category) = self.input_category(n) {
                if let Some(target) = self.whole_live_entry(n).cloned() {
                    if let Some(panel) = &mut self.owner_panel { panel.paper_command(target,command); }
                } else {
                    let category = category.to_owned();
                    if let Some(panel) = &mut self.owner_panel { panel.remove_group(&category,self.grouping.label(g)); }
                }
                return;
            }
            let target = node.and_then(|n| self.category_command_target(n)).or_else(|| self.owner_target()).unwrap_or(owner::Target::Generated);
            if let Some(panel) = &mut self.owner_panel {
                if panel.observing() { self.notice.clear(); }
                panel.paper_view(self.tab == 0);
                panel.paper_command(target, command);
            }
            return;
        }
        if self.task_id.is_none() && command != working::Command::Browse { return; }
        if command == working::Command::Write && self.runtime.basis.is_some() {
            self.notice = "This snapshot is read-only. Press F4 to open a working copy if you have access.".into();
            return;
        }
        let (category, entry) = match self.selected() {
            Some(Row(group, entry)) => (Some(self.grouping.id(group)), entry),
            None if matches!(command, working::Command::New | working::Command::Browse) => (None, None),
            None => return,
        };
        let public = (self.runtime.basis.is_none() && self.task_id.is_some()).then_some(self.entries.as_slice());
        if command == working::Command::Write { self.paper.follow=true; }
        self.working.launch(command, category, entry, public, self.tab.min(1));
    }

    pub(super) fn key(&mut self, k: KeyEvent, c: &mut Clipboard) -> Exit {
        if k.kind == KeyEventKind::Release {
            return Exit::Stay;
        }
        self.read_only_tip = None;
        if let Some(dialog) = &mut self.preset {
            let action = dialog.key(k);
            self.preset_action(action);
            return Exit::Stay;
        }
        if self.inline_key(k,c) { return Exit::Stay; }
        if let Some(panel) = self.owner_panel.as_mut().filter(|p| p.paper_active()) {
            panel.paper_key(k, c);
            return Exit::Stay;
        }
        if self.category_menu_key(k) { return Exit::Stay; }
        if let Some(find) = &self.find && focus::motion(k) && !find.edits_arrow(k) {
            self.move_cursor(k);
            return Exit::Stay;
        }
        if self.find_key(k) { return Exit::Stay; }
        if k.code == KeyCode::F(8) && self.jump.is_none() && !self.working.modal() {
            self.toggle_wrap();
            return Exit::Stay;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code==KeyCode::Char('c') && !self.working.active
            && let Some(result)=self.copy_read_selection(c) {
            self.notice=result.map_or_else(|err|err,|()|"Copied selection".into());
            return Exit::Stay;
        }
        if self.find.is_none() && !self.working.modal() && self.jump.is_none() && !self.working.active
            && let Some(ch @ ('s' | 'd')) = working::editor::control(k) {
            self.edit_action(if ch == 's' { InspectorAction::SaveText } else { InspectorAction::DiscardText });
            return Exit::Stay;
        }
        if let Some(exit) = self.navigate(k, c) { return exit; }
        if self.working.active {
            if self.paper_move(k) { return Exit::Stay; }
            self.working.key(k, c);
            if self.working.take_close() { return Exit::Close; }
            if self.working.inline() {
                let tab = self.working.paper_mode();
                if tab != self.tab { self.set_tab(tab); }
                self.paper.follow = true;
            }
            return Exit::Stay;
        }
        self.notice.clear();
        if let Some(mut input) = self.jump.take() {
            match k.code {
                KeyCode::Esc => return Exit::Stay,
                KeyCode::Enter => {
                    if let Some((visual, column)) = self.locate_line(&input) {
                        self.scroll = visual.min(self.max_scroll);
                        self.horizontal = column.min(self.max_horizontal);
                        self.focus = 2;
                    } else {
                        self.notice = "No matching line".into();
                    }
                    return Exit::Stay;
                }
                KeyCode::Char(ch) => Self::append_query(&mut input, std::iter::once(ch)),
                KeyCode::Backspace => {
                    input.pop();
                }
                _ => {}
            }
            self.jump = Some(input);
            return Exit::Stay;
        }
        if self.scroll_document_key(k) { return Exit::Stay; }
        match k.code {
            KeyCode::Char('t' | 'T') if self.page == Page::Live && !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                self.toggle_reference_docs();
            }
            KeyCode::F(n @ 5..=7) => {
                self.auto_tool_tab = false;
                self.set_tab(usize::from(n - 5));
            }
            KeyCode::F(4) if self.page == Page::History && self.return_view.is_none() => self.open_work(working::Command::Browse),
            KeyCode::Char('r' | 'R') if self.page == Page::Live && matches!(self.focus, 0 | 15) && k.modifiers.is_empty() => {
                if let Some(row) = self.focus_row.take() { self.select_tree_row(row); }
                if let Some(t @ owner::Target::Request(..)) = self.owner_target() && let Some(panel) = &mut self.owner_panel { panel.restore_request(&t); }
            }
            KeyCode::Char('n' | 'N' | 'm' | 'M') | KeyCode::Delete if matches!(self.focus, 0 | 15) => {
                if let Some(row) = self.focus_row.take() { self.select_tree_row(row); }
                match k.code {
                    KeyCode::Delete => self.open_work(working::Command::Delete),
                    KeyCode::Char('n' | 'N') => self.open_work(working::Command::New),
                    _ if self.page == Page::Live || self.runtime.basis.is_none() && matches!(self.selected(), Some(Row(_, Some(_)))) => self.open_work(working::Command::Move),
                    _ => {}
                }
            }
            KeyCode::Char('e' | 'E') if self.focus == viewer::FIELD_FOCUS => {
                if let Some(i) = self.focus_field && self.hits.iter().any(|(_,h)| *h == Hit::ToolField(i)) {
                    self.edit_tool_field(i);
                }
            }
            KeyCode::Char('e' | 'E') if self.return_view.is_none() => {
                if matches!(self.focus, 0 | 15) && let Some(row) = self.focus_row.take() { self.select_tree_row(row); }
                self.open_work(working::Command::Write);
            }
            KeyCode::F(2) if self.page == Page::Live => self.owner_panel.as_mut().unwrap().refresh(),
            KeyCode::F(2) if self.runtime.basis.is_some() => self.runtime.request_refresh(),
            KeyCode::Esc | KeyCode::Backspace => return self.back(),
            KeyCode::Char('c' | 'C') => self.copy(false, c),
            KeyCode::Char('v' | 'V') => self.copy(true, c),
            KeyCode::Char('g' | 'G') => self.jump = Some(String::new()),
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown |
            KeyCode::Home | KeyCode::End | KeyCode::Left | KeyCode::Right if self.focus == 7 => {
                self.legend_scroll = match k.code {
                    KeyCode::Home => 0,
                    KeyCode::End => self.legend_max,
                    KeyCode::Down | KeyCode::PageDown => self.legend_scroll.saturating_add(1).min(self.legend_max),
                    KeyCode::Up | KeyCode::PageUp => self.legend_scroll.saturating_sub(1),
                    _ => self.legend_scroll,
                };
            }
            KeyCode::PageDown | KeyCode::PageUp | KeyCode::Home | KeyCode::End if self.focus == 0 => {
                let page = self.tree_slots.max(1);
                let row = match k.code {
                    KeyCode::Home => 0, KeyCode::End => self.rows.len().saturating_sub(1),
                    KeyCode::PageUp => self.focus_row.unwrap_or(self.row).saturating_sub(page),
                    _ => self.focus_row.unwrap_or(self.row).saturating_add(page),
                };
                self.focus_row = None;
                self.select_tree_row(row);
            }
            KeyCode::Left | KeyCode::Right if matches!(self.focus, 0 | 15) && k.modifiers == KeyModifiers::SHIFT => {
                if let Some(row) = self.focus_row.take() { self.select_tree_row(row); }
                self.navigate_branch(k.code == KeyCode::Right);
            }
            KeyCode::Enter if k.modifiers.contains(KeyModifiers::SHIFT) => {
                if self.return_view.is_none() {
                    self.return_view = Some(ReadingPosition {
                        focus: self.focus, tab: self.tab, focused_tab: self.focused_tab,
                        focus_row: self.focus_row, focused_chronological: self.focused_chronological,
                        scroll: self.scroll, horizontal: self.horizontal,
                        mark: self.reading_mark(),
                    });
                    self.focus = 2;
                }
            }
            _ => {}
        }
        Exit::Stay
    }
    fn hit_at(&self, x: u16, y: u16) -> Option<Hit> {
        self.hits.iter().rev().find(|(r, _)| view::contains(*r, x, y)).map(|(_, h)| *h)
    }
    pub(super) fn animation_active(&self) -> bool {
        // Include the first expired frame so a stationary cursor leaves no stale tooltip.
        if self.read_only_tip.is_some_and(|(_, start)| start.elapsed() >= READ_ONLY_HOLD) { return true; }
        if self.preset.as_ref().is_some_and(|dialog| dialog.active(self.pointer)) { return true; }
        if self.page == Page::Live && self.owner_panel.as_ref().is_some_and(|panel| panel.due()) { return true; }
        if self.working.due() || self.runtime.due() { return true; }
        if let Some(menu) = &self.category_menu { return menu.hovered.is_some(); }
        self.working.hovering_control() || self.pointer.is_some_and(|(x, y)| matches!(self.hit_at(x, y),
            Some(Hit::Wrap | Hit::Tab(_) | Hit::TreeView(_) | Hit::Action(_) | Hit::Work(_)
                | Hit::Owner(Some(_)) | Hit::Task(Some(_)))))
    }
    pub(super) fn clear_button_press(&mut self) {
        self.pressed_action = None;
    }
    pub(super) fn mouse(&mut self, m: MouseEvent, c: &mut Clipboard) -> Exit {
        if matches!(m.kind, MouseEventKind::Down(_)) { self.read_only_tip = None; }
        if let Some(dialog) = &mut self.preset {
            self.pointer = Some((m.column, m.row));
            let action = dialog.mouse(m);
            self.preset_action(action);
            return Exit::Stay;
        }
        if self.inline_mouse(m,c) { return Exit::Stay; }
        if let Some(panel) = self.owner_panel.as_mut().filter(|p| p.paper_active()) {
            self.pointer = Some((m.column, m.row));
            panel.paper_mouse(m);
            return Exit::Stay;
        }
        if m.kind == MouseEventKind::Moved {
            self.pointer = Some((m.column, m.row));
            self.working.set_pointer(self.pointer);
        }
        if self.find.is_some() {
            match (m.kind, self.hit_at(m.column, m.row)) {
                (MouseEventKind::Down(MouseButton::Left), Some(hit @ Hit::FindStep(_))) => return self.activate(hit, c),
                _ if self.find.as_mut().is_some_and(|find| find.click_overlay(m)) => return Exit::Stay,
                // A click on an existing control leaves Find and uses its ordinary
                // action (including dirty-editor guards and category menus).
                (MouseEventKind::Down(MouseButton::Left | MouseButton::Right), Some(hit)) if !matches!(hit, Hit::FindStep(_)) => self.find = None,
                (MouseEventKind::Down(MouseButton::Left), None) if self.working.active && self.working.targets().any(|(r,_)| view::contains(r,m.column,m.row)) => self.find = None,
                _ => return Exit::Stay,
            }
        }
        if self.category_menu_mouse(m) { return Exit::Stay; }
        if self.paper_mouse(m) { return Exit::Stay; }
        if self.working.active {
            let hit = self.hit_at(m.column, m.row);
            if !self.working.modal() && !self.working.original_under_dialog() && !self.working.writing()
                && let Some(hit) = hit {
                if m.kind == MouseEventKind::Down(MouseButton::Left) {
                    match hit {
                        Hit::Body if self.working.inline() => {
                            self.working.point_focus(working::Action::Editor);
                            return Exit::Stay;
                        }
                        Hit::Owner(_) | Hit::Task(_) | Hit::Row(_) | Hit::Disclosure(_) | Hit::Work(_)
                            | Hit::TreeView(_) | Hit::Tab(_) | Hit::Wrap | Hit::Summary
                            | Hit::Action(_) => return self.activate_reader(hit, c),
                        _ => {}
                    }
                } else if self.working.inline() && self.scroll_reader(hit, m.kind) {
                    return Exit::Stay;
                }
            }
            self.working.mouse(m);
            if self.working.take_close() { return Exit::Close; }
            return Exit::Stay;
        }
        if let Some(hit) = self.hit_at(m.column, m.row) {
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    // Clicks in padding or the line-number gutter focus the paper; only a
                    // projected text position can choose an editable entry in a category.
                    if hit == Hit::Body { self.focus=2; return Exit::Stay; }
                    if let Hit::Action(i) = hit { self.pressed_action = Some(i); }
                    return self.activate(hit, c);
                }
                _ => { self.scroll_reader(hit, m.kind); }
            }
        }
        Exit::Stay
    }

    fn scroll_document_key(&mut self, k: KeyEvent) -> bool {
        if !matches!(self.focus, 1 | 2 | viewer::FIELD_FOCUS | viewer::TOOL_FOCUS) { return false; }
        let page = usize::from(self.paper.area.height.max(1));
        match k.code {
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(page).min(self.max_scroll),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(page),
            KeyCode::Home => self.scroll = 0,
            KeyCode::End => self.scroll = self.max_scroll,
            // Outside inline editing, plain arrows already moved the focus cursor.
            KeyCode::Down if self.focus == 2 && k.modifiers.is_empty() => self.scroll = (self.scroll + 1).min(self.max_scroll),
            KeyCode::Up if self.focus == 2 && k.modifiers.is_empty() => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Left | KeyCode::Right if self.focus == 2 && self.working.nowrap && k.modifiers == KeyModifiers::ALT =>
                self.pan(k.code == KeyCode::Right),
            _ => return false,
        }
        true
    }
    fn scroll_reader(&mut self, hit: Hit, kind: MouseEventKind) -> bool {
        let down = match kind {
            MouseEventKind::ScrollDown => true,
            MouseEventKind::ScrollUp => false,
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight if matches!(hit, Hit::Body | Hit::ToolFold(_) | Hit::ToolField(_)) && self.working.nowrap => {
                self.notice.clear();
                self.pan(kind == MouseEventKind::ScrollRight);
                return true;
            }
            _ => return false,
        };
        match hit {
            Hit::Tree | Hit::Row(_) | Hit::Disclosure(_) => {
                self.tree_offset = if down { (self.tree_offset + 3).min(self.rows.len().saturating_sub(self.tree_slots)) }
                    else { self.tree_offset.saturating_sub(3) };
            }
            Hit::Summary => self.legend_scroll = if down { (self.legend_scroll + 1).min(self.legend_max) }
                    else { self.legend_scroll.saturating_sub(1) },
            Hit::Body | Hit::ToolFold(_) | Hit::ToolField(_) => self.scroll = if down { (self.scroll + 3).min(self.max_scroll) }
                    else { self.scroll.saturating_sub(3) },
            _ => return false,
        }
        self.notice.clear();
        true
    }
    fn draw_action(&mut self, f: &mut Frame, scene: &mut Scene, rect: Rect, action: InspectorAction, label: &str) {
        use InspectorAction::*;
        fn fit<const N: usize>(room: usize, labels: [&str; N]) -> &str {
            labels.into_iter().find(|s| s.len() <= room).unwrap_or("")
        }
        let room = usize::from(rect.width.saturating_sub(if rect.height >= view::MENU_CONTROL_HEIGHT { 2 } else { 0 }));
        if rect.is_empty() || room == 0 { return; }
        let state = crate::tui::menu::ButtonState::new(self.reader_focus(action.focus()), self.pressed_action == Some(action));
        let enabled = match action {
            SaveText => self.can_save_text(),
            DiscardText => self.can_discard_text(),
            SaveAll => self.can_save_all(),
            DiscardAll => self.can_discard_all(),
            SavePreset => self.rendered_preset.as_ref().is_some_and(|g| g.target != owner::PresetTarget::Root),
            LoadPreset => self.rendered_preset.is_some(),
            CopyRaw => self.owner_panel.as_ref().is_none_or(|p| !p.paper_active() || p.inline()),
            Close => self.owner_panel.as_ref().is_none_or(|p| !p.paper_active() || p.can_blur()),
        };
        // Prefer the complete bulk caption to an icon when only one will fit.
        let preset_room = if room >= 3 { room - 3 } else { room };
        let (label, key) = match action {
            SavePreset => (fit(preset_room, [label, "Save Preset", "Save", "S"]), None),
            LoadPreset => (fit(preset_room, [label, "Load Preset", "Load", "L"]), None),
            SaveText => (fit(room, [label, "Save", "S"]), None),
            DiscardText => (fit(room, [label, "Discard", "D"]), None),
            SaveAll => (fit(room, [label, "Save all edits", "Save all", "S all", "S+", "S"]), None),
            DiscardAll => (fit(room, [label, "Discard all context edits", "Discard all edits", "Discard all", "D all", "D+", "D"]), None),
            CopyRaw => match room.checked_sub(1 + crate::tui::keycaps::hint_width("C")) {
                Some(space) => (fit(space, [label, "Raw"]), Some("C")),
                None => ("C", None),
            },
            Close => (fit(room, [label, "Esc", "X"]), None),
        };
        if matches!(action, SaveText | SavePreset | LoadPreset | SaveAll) {
            view::preset_button(f, scene, view::Segment { rect, label, icon: Some(if action == LoadPreset { IconKind::Load } else { IconKind::Save }),
                hovered: self.pointer.is_some_and(|(x, y)| view::contains(rect, x, y)), state, available: enabled,
                rounded_left: true, rounded_right: true });
            if enabled { self.hits.push((rect, Hit::Action(action))); }
        } else if super::roster_button(f, scene, rect, label, key, view::Target::Cancel, state, enabled, self.pointer) {
            self.hits.push((rect, Hit::Action(action)));
        }
    }
    pub(super) fn pin_surface(f: &mut Frame, scene: &mut Scene) {
        scene.fixed_screen = true;
        Self::pin_region(f, scene, f.area(), BG);
    }
    fn pin_region(f: &mut Frame, scene: &mut Scene, area: Rect, default_background: Color) {
        if !scene.enabled { return; }
        scene.tab_exclusion = scene.native_text;
        // Keep the same styled cells for native presentation after SIXEL, but
        // don't also paint a second font into the image below them.
        let mut surface = scene.take_graph_buffer();
        if area == f.area() { surface.clone_from(f.buffer_mut()); }
        else {
            surface.resize(area);
            for y in area.y..area.bottom() { for x in area.x..area.right() {
                surface[(x,y)].clone_from(&f.buffer_mut()[(x,y)]);
            }}
        }
        if default_background != Color::Reset {
            for cell in &mut surface.content {
                if cell.bg == Color::Reset { cell.bg = default_background; }
            }
        }
        let captions = scene.native_captions.intersection(surface.area);
        for y in captions.y..captions.bottom() {
            for x in captions.x..captions.right() {
                let cell = &mut surface[(x,y)];
                cell.skip |= cell.symbol() != " ";
            }
        }
        scene.set_graph(surface, crate::tui::graphics::GraphTransform {
            viewport: area, scale: 1.0, offset_x: -f64::from(area.x), offset_y: -f64::from(area.y),
        });
    }

    fn show_read_only(&mut self, m: MouseEvent) {
        self.read_only_tip = Some((Rect::new(m.column, m.row, 1, 1), Instant::now()));
    }

    pub(super) fn draw_dialog(&mut self, f: &mut Frame, scene: &mut Scene) {
        if let Some((anchor, start)) = self.read_only_tip {
            let fade = start.elapsed().saturating_sub(READ_ONLY_HOLD);
            if fade >= READ_ONLY_FADE {
                self.read_only_tip = None;
            } else {
                let (rect, _) = view::hover_box(f, anchor, "This context is read only.", &mut 0, scene);
                if !fade.is_zero() {
                    scene.fade_tooltip(f.buffer_mut(), rect, fade.as_secs_f32() / READ_ONLY_FADE.as_secs_f32());
                }
                // The fixed Context surface replays native text after SIXEL. Reserve
                // the popup footprint and replay the message above it, not the paper.
                if scene.enabled && !rect.is_empty() {
                    scene.native_overlay = true;
                    scene.native_text = view::rounded().inner(rect);
                    Self::pin_region(f, scene, rect, Color::Reset);
                }
                return;
            }
        }
        if let Some(dialog) = &mut self.preset {
            if let Some(panel) = dialog.draw(f, scene, self.pointer) { Self::pin_region(f, scene, panel, BG); }
            return;
        }
        if self.page == Page::Live && let Some(owner) = self.owner_panel.as_mut().filter(|p| p.category_dialog()) {
            owner.draw_category_dialog(f, scene, self.pointer);
            Self::pin_region(f, scene, scene.clip, Color::Reset);
            return;
        }
        if self.page == Page::Live
            && let Some(owner) = self.owner_panel.as_mut().filter(|p| p.conflict_open())
        {
            owner.draw_conflict(f, scene, self.pointer);
            // Shared workspace dialog: the same terminal-owned background as
            // Rename and Delete, not the inspector paper beneath the overlay.
            Self::pin_region(f, scene, scene.clip, Color::Reset);
            return;
        }
        if self.working.active && self.working.modal() {
            self.working.dialog(f,scene);
            Self::pin_region(f, scene, scene.clip, BG);
        }
        if let Some(menu) = &mut self.category_menu {
            let panel = menu.draw(f, scene);
            Self::pin_region(f, scene, panel, BG);
        }
    }

    pub(super) fn draw(&mut self, f: &mut Frame, scene: &mut crate::tui::graphics::Scene) {
        use Constraint::{Length as L, Min as M};
        self.hits.clear();
        let area = f.area();
        if scene.enabled { scene.extend_clip(area); }
        f.render_widget(Block::default().style(Style::default().bg(Color::Rgb(16, 15, 20))), area);
        self.working.begin_frame();
        if self.page != Page::Live { self.sync_grouping(); }
        if self.return_view.is_some() {
            scene.native_captions = area;
            self.draw_expanded(f, scene, area);
            return;
        }
        let cell = scene.enabled.then(crate::tui::graphics::Metrics::current).flatten();
        // Keep the shared editor's bottom inset, including on a partial-cell resize.
        let inside = view::editor_header(f, scene, ratatui::text::Line::styled(" Context ", view::normal()), Some(IconKind::Layers), None);
        scene.native_captions = inside;
        if inside.is_empty() { return; }
        let compact = summary::compact(inside);
        let owner = self.owner_panel.as_ref().filter(|p| self.page == Page::Live && p.paper_active());
        let owner_target = (self.page == Page::Live).then(|| self.rows.get(self.row).and_then(|&n| self.owner_tree.target(n))).flatten();
        let hint = if let Some(panel) = owner {
            panel.hint()
        } else if matches!(owner_target, Some(owner::Target::Request(..) | owner::Target::RequestRoot | owner::Target::RequestGroup))
            && self.owner_panel.as_ref().is_some_and(owner::Panel::observing) {
            "Request in progress · read-only receipt · F2: refresh · Esc: close"
        } else if matches!(owner_target, Some(owner::Target::Request(_, id))
            if self.owner_panel.as_ref().and_then(|p| p.editable_inputs()).and_then(|i| i.row(id)).is_none_or(|r|
                r.effect == herdr_trackr::inspection::owner::RequestEffect::Protected)) {
            "Read-only input · F2: refresh · Esc: close"
        } else if matches!(owner_target, Some(owner::Target::Request(..) | owner::Target::RequestRoot | owner::Target::RequestGroup)) {
            "Future requests · click text to edit · Ctrl+S: save · Del: remove · R: restore original · F2: refresh · Esc: close"
        } else if self.page == Page::LegacyHistory && self.find.is_none() {
            "Read-only history · Shift+←/→: switch agent or task · Ctrl+F: find · Esc: close"
        } else if self.find.is_none() && self.page == Page::Live && self.rows.get(self.row)
            .is_some_and(|&node| !self.related_inputs(node).is_empty()) {
            "Click a future input to edit · loaded snapshot and source files stay unchanged · Ctrl+S: save · Esc: close"
        } else if self.find.is_none() && self.page == Page::Live && self.rows.get(self.row)
            .is_some_and(|&node| self.owner_tree.builtin_target(node).is_some()) {
            "Click an editable input to change future requests · E: rename · Del: remove editable inputs · F2: refresh · Esc: close"
        } else if self.find.is_none() && self.page == Page::Live && owner_target.is_none() {
            "Read-only snapshot · select an editable row under Agent inputs to change future requests · Esc: close"
        } else if self.page == Page::Live && self.find.is_none() {
            "Click text to edit · Ctrl+S: save · N: new · E: rename or replace · M: move · Del: delete · F2: refresh · Ctrl+F: find · Esc: close"
        } else if self.owner_panel.is_some() && !self.working.active && self.find.is_none() {
            "Task details · F4: working copy · Esc: close"
        } else if self.find.is_some() {
            "Enter: next · Shift+Enter: previous · Esc: close Find"
        } else if self.working.inline() {
            "Ctrl+S: save · Ctrl+D: discard · Tab: focus · Esc: finish editing"
        } else if self.reader_focus(8) && self.multiple_owners {
            "Shift+←/→: agent · Arrows: focus · F4: working copy · Esc: close"
        } else if self.reader_focus(20) {
            "Shift+←/→: task · Arrows: focus · Esc: close"
        } else if self.reader_focus(4) {
            "Arrows: focus · Enter: select · Esc: close"
        } else if self.reader_focus(0) && self.runtime.basis.is_none() && matches!(self.selected(), Some(Row(_, Some(_)))) {
            "M: move entry · Tab: focus · Enter: select · V: copy formatted · Esc: close"
        } else if inside.width >= 155 {
            "Tab: focus · Enter: select · Shift+Enter: full view · C: copy raw · V: copy formatted · Ctrl+F: find · G: jump · F4: working copy · Esc: close"
        } else if inside.width >= 96 {
            "Tab: focus · Enter: select · Shift+Enter: full view · F4: working copy · Esc: close"
        } else { "F4: working copy · Shift+Enter: full view · Esc: close" };
        let hint_rows = crate::tui::keycaps::hint_rows(hint, inside.width).max(1);
        // Status changes on the first click/keystroke. Keep the paper and its
        // pointer coordinates fixed when the editor starts reporting draft state.
        let feedback = inside.height >= 24;
        let footer = crate::tui::menu_layout::action_bar(inside, u16::from(feedback), hint_rows, 0);
        let (actions, hints) = (footer.actions, footer.hints);
        let band = summary::Band::new(footer.body, compact);
        let body = band.body;
        let number = |n: Option<u64>| n.map_or_else(|| UNKNOWN.into(), |n| n.to_string());
        let usage_number = |n: Option<u64>| match (n, &self.usage.reported) {
            (Some(n), Some(_)) => format!("~{n}"),
            _ => number(n),
        };
        let used = usage_number(self.usage.used());
        let until_compaction = usage_number(match &self.usage.reported {
            Some(window) => window.headroom, None => self.usage.category(11),
        });
        let capacity = number(self.usage.capacity());
        let (saved, applied);
        let fields = if let Some(panel) = owner {
            saved = number(panel.policy_revision());
            applied = panel.applied_revision().map_or_else(|| "Unconfirmed".into(), |n| n.to_string());
            [("Agent", self.agent.as_str()), ("Scope", panel.kind()), ("Policy revision", saved.as_str()),
                ("Policy applied", applied.as_str()), ("Connection", panel.connection())]
        } else if self.page == Page::Live {
            let source = if self.history_replies && self.rows.get(self.row) == Some(&Node::Category(6))
                || self.owner_tree.is_private(self.rows.get(self.row).copied())
                || matches!(self.selected(), Some(Row(_, Some(i))) if self.entries[i].local_source().is_some()) {
                self.selection_source()
            } else { self.runtime.basis.unwrap_or(UNKNOWN) };
            [("Agent", self.agent.as_str()), ("Source", source), ("Context used", used.as_str()),
                ("Until compaction", until_compaction.as_str()), ("Capacity", capacity.as_str())]
        } else {
            [("Agent", self.agent.as_str()), ("Task", self.task.as_str()), ("Context used", used.as_str()),
                ("Until compaction", until_compaction.as_str()), ("Capacity", capacity.as_str())]
        };
        for (i, (field, (label, value))) in band.fields(cell).into_iter().zip(fields)
            .enumerate()
        {
            let (l, v, edges) = (field.label, field.control, field.edges);
            let label = match (label, usize::from(l.width)) {
                ("Context used", w) if w < 13 => "Used",
                ("Until compaction", w) if w < 9 => "Left",
                ("Capacity", w) if w < 9 => "Cap",
                ("Until compaction", w) if w < 17 => if w >= 11 { "To compact" } else { "To limit" },
                _ => label,
            };
            summary::label(f, scene, l, label, "");
            if i == 0 || (i == 1 && self.task_steps[0].is_some()) {
                let [left, center, right] = summary::selector(v);
                // Keep the full name and its keyboard steps when the arrows
                // would leave only an ellipsis.
                let name_only = center.width < 8;
                let center = if name_only { v } else { center };
                for (slot, step) in [(left, Some(false)), (center, None), (right, Some(true))] {
                    if slot.is_empty() || (name_only && step.is_some()) { continue; }
                    let enabled = step.is_none() || i == 1 || self.multiple_owners;
                    let width = slot.width.saturating_sub(if compact { 0 } else { 2 });
                    let clipped;
                    let name = match step {
                        None if unicode_width::UnicodeWidthStr::width(value) > usize::from(width) => {
                            clipped = view::ellipsis(value, usize::from(width)); &clipped
                        }
                        None => value, Some(false) => "‹", Some(true) => "›",
                    };
                    let hovered = enabled && step.is_some() && self.pointer.is_some_and(|(x,y)| view::contains(slot,x,y));
                    let ink = if !enabled { view::MUTED } else if i == 0 && step.is_none() { self.agent_ink } else { Color::White };
                    let line = view::menu_control_line(name, ink,
                        hovered.then_some(view::MenuTextAnimation::Neutral), scene.elapsed_ms);
                    crate::tui::menu::scene_button(f, scene, line, slot, self.reader_focus(if i == 0 { 8 } else { 20 }), enabled, compact);
                    if enabled { self.hits.push((slot, if i == 0 { Hit::Owner(step) } else { Hit::Task(step) })); }
                }
                continue;
            }
            let inner = if compact { v } else { edged_panel(f, scene, v, BG, EDGE, edges) };
            let icon_width = if scene.enabled && inner.width >= if value == UNKNOWN { 16 } else { 12 } { 4 } else { 0 };
            let [icon, _, label] = Layout::horizontal([L(icon_width), L(u16::from(icon_width > 0)), M(0)]).areas(inner);
            if icon_width > 0 {
                scene.icons.push(Icon {
                    rect: Rect { y: v.y, height: v.height, ..icon },
                    kind: [
                        IconKind::Bot,
                        IconKind::Calendar,
                        IconKind::Layers,
                        IconKind::FastForward,
                        IconKind::Database,
                    ][i],
                    heading: true,
                    color: LILAC,
                    background: BG,
                    gradient: None,
                });
            }
            let cols = usize::from(label.width);
            let value = if value == UNKNOWN && cols < UNKNOWN.len() {
                if cols >= 7 { "Unknown" } else { "Unk" }
            } else { value };
            let label = Rect { y: v.y, height: v.height, ..label };
            if unicode_width::UnicodeWidthStr::width(value) > cols {
                menu_text(f, scene, label, &view::ellipsis(value, cols), FG, BG);
            } else { menu_text(f, scene, label, value, FG, BG); }
        }
        band.divider(f, scene);
        if self.working.active && !self.working.inline() && !self.working.original_under_dialog() {
            if self.find.is_some() {
                self.draw_find(f, scene, body);
                crate::tui::keycaps::draw_scene_hint(f,scene,hints,hint);
                return;
            }
            self.working.draw(f, scene, body, actions, hints, &self.runtime, &self.usage, self.category_menu.is_none());
            text(f, footer.feedback, self.working.notice(), LINE_NUMBER, BG);
            return;
        }
        let [tree, right] = inspector_columns(body);
        let body_edges = [0; 4];
        let tree = panel(f, scene, tree, BG, EDGE);
        let (mode, tree, controls) = tree_controls(tree);
        let modes = tree_view_tabs(f, scene, mode, self.chronological,
            self.reader_focus(4).then_some(self.focused_chronological), self.pointer, true);
        self.hits.extend(modes.into_iter().zip([false, true]).filter(|(r, _)| !r.is_empty())
            .map(|(r, chronological)| (r, Hit::TreeView(chronological))));
        let selected_owner = self.rows.get(self.row).and_then(|&n| self.owner_tree.target(n));
        for (rect, cmd, label, focus, target) in [
            (controls[0], working::Command::New, "New", 9, view::Target::New),
            (controls[1], working::Command::Edit, "Rename", 10, view::Target::Edit),
            (controls[2], working::Command::Delete, "Delete", 11, view::Target::Delete),
        ] {
            let label = match (cmd, selected_owner) {
                (working::Command::Edit, Some(owner::Target::Request(_, id))) =>
                    if self.owner_panel.as_ref().and_then(|p| p.request_row(id))
                        .is_some_and(|r| r.effect == herdr_trackr::inspection::owner::RequestEffect::Excluded) { "Restore" } else { "Replace" },
                (working::Command::Edit, Some(owner::Target::Live(_) | owner::Target::Note(_))) => "Replace",
                (working::Command::Edit, Some(owner::Target::Add)) => "Add",
                (working::Command::Delete, Some(owner::Target::Origin(_, _))) => "Exclude",
                (working::Command::Edit | working::Command::Delete, Some(owner::Target::Exclusion(_, _))) => "Restore",
                _ => label,
            };
            let enabled = if self.page == Page::Live {
                self.owner_command_allowed(cmd)
            } else { self.page != Page::LegacyHistory && self.task_id.is_some() && (cmd == working::Command::New || self.selected().is_some_and(|Row(g, _)|
                cmd != working::Command::Delete || self.grouping.id(g) != herdr_trackr::inspection::draft::UNCATEGORIZED)) };
            if super::roster_button(f, scene, rect, label, None, target, crate::tui::menu::ButtonState::new(self.reader_focus(focus), false), enabled, self.pointer) {
                self.hits.push((rect, Hit::Work(cmd)));
            }
        }
        self.draw_tree(f, scene, tree);
        let [summary, reader, details] = inspector_panes(right);
        self.hits.push((summary, Hit::Summary));
        let edge = if self.reader_focus(7) { view::MENU_SELECTED_BORDER } else { EDGE };
        let [heading, bar, legend] = composition_slots(f, scene, summary, edge);
        self.draw_composition_panel(f, scene, heading, bar, legend, cell);
        if self.find.is_some() { self.draw_find(f, scene, reader); }
        else if let Some(panel) = self.owner_panel.as_mut().filter(|p| p.paper_active() && !p.category_dialog() && !p.inline()) {
            panel.draw_paper(f, scene, reader);
        } else { self.draw_viewer(f, scene, reader, body_edges); }
        if !details.is_empty() {
            self.draw_details(f, scene, details);
        }
        if !footer.divider.is_empty() {
            f.render_widget(Block::default().borders(Borders::TOP).border_style(view::normal().fg(view::MENU_DIVIDER)), footer.divider);
        }
        let live = self.page == Page::Live;
        let bulk = live || (self.page == Page::History && self.working.has_snapshot());
        // Content widths, from keycaps and initials to complete labels and icons.
        // Grow every visible button through each tier before expanding the next.
        let controls = [
            (InspectorAction::SavePreset, "Save Context Preset", true, [1, 4, 7, 14, 22, 22]),
            (InspectorAction::LoadPreset, "Load Context Preset", true, [1, 4, 7, 14, 22, 22]),
            (InspectorAction::SaveAll, "Save all context edits", bulk, [2, 5, 8, 14, 25, 25]),
            (InspectorAction::DiscardAll, "Discard all unsaved context edits", bulk, [2, 5, 11, 17, 33, 33]),
            (InspectorAction::CopyRaw, "Copy Raw", true, [4, 4, 4, 7, 7, 12]),
            (InspectorAction::Close, "Close", true, [1, 3, 5, 5, 5, 5]),
        ];
        // If boxes would crowd out the shortcut hints, center a single compact row.
        let minimum: u16 = controls.iter().filter(|c| c.2).map(|c| c.3[0] + 3).sum();
        let compact_footer = actions.width < 64 && (actions.height < view::MENU_CONTROL_HEIGHT || actions.width < minimum + 2);
        let padding = u16::from(!compact_footer && actions.width < 96);
        let mut area = actions.inner(Margin::new(padding, 0));
        if compact_footer && area.height > 1 {
            area.y += area.height / 2;
            area.height = 1;
        }
        let overhead = if area.height >= view::MENU_CONTROL_HEIGHT { 3 } else { 1 }; // border and gutter
        let mut widths = controls.map(|(_, _, visible, _)| if visible { overhead + 1 } else { 0 });
        let mut spare = area.width.saturating_sub(widths.iter().sum());
        for tier in 0..controls[0].3.len() {
            if spare == 0 { break; }
            for (width, (_, _, visible, sizes)) in widths.iter_mut().zip(&controls) {
                if !visible { continue; }
                let extra = spare.min(sizes[tier] + overhead - *width);
                *width += extra;
                spare -= extra;
            }
        }
        // Restore the usual spacious roster buttons on wide terminals.
        for (width, (_, _, visible, _)) in widths.iter_mut().zip(&controls) {
            if spare == 0 { break; }
            if !visible { continue; }
            let extra = spare.min(super::ROSTER_ACTION_SLOT.saturating_sub(*width));
            *width += extra;
            spare -= extra;
        }
        self.bind_preset_footer();
        let slots = super::roster_action_slots(area, widths, 0, compact_footer);
        for ((action, label, visible, _), rect) in controls.into_iter().zip(slots) {
            if visible { self.draw_action(f, scene, rect, action, label); }
        }
        let message = if feedback { footer.feedback } else { hints };
        let edit_status;
        let status: &str = if self.working.inline() && self.notice.is_empty() {
            self.working.paper_status()
        } else if self.page == Page::Live && self.notice.is_empty() && self.find.is_none()
            && let Some(p) = &self.owner_panel && p.edit_count() != 0 && p.feedback().is_empty() {
            edit_status = format!("Unsaved context edits: {} · Save applies only to the selected entry.", p.edit_count());
            &edit_status
        } else if self.page == Page::LegacyHistory && self.notice.is_empty() {
            "This workspace only shows task history. For live context, create an agent in an Editable workspace."
        } else if self.page == Page::Live && self.notice.is_empty() && self.find.is_none()
            && self.runtime.basis == Some("Live OMP context")
            && self.owner_panel.as_ref().is_some_and(|p| p.preset_available(owner::PresetTarget::Session) && p.feedback().is_empty()) {
            match self.preset_target(false) {
                Some(owner::PresetTarget::Category(_)) => "Save this category and its contents, or load a preset inside it.",
                Some(owner::PresetTarget::Root) => "Load a preset as a top-level category in Authored context.",
                Some(owner::PresetTarget::Session) => "Save or replace the full session, including its conversation.",
                None => "Select a category in Authored context or select Agent context to use presets.",
            }
        } else if self.page == Page::Live && let Some(panel) = &self.owner_panel
            && (feedback || !panel.feedback().is_empty() || self.runtime.basis != Some("Live OMP context")) && self.notice.is_empty() {
            if panel.feedback().is_empty() { panel.status() } else { panel.feedback() }
        } else { &self.notice };
        if let Some(s) = &self.jump {
            text(f, message, &format!("Jump to line: {s}▏"), LILAC, BG);
        } else if !status.is_empty() {
            text(f, message, status, LILAC, BG);
        }
        if feedback || (status.is_empty() && self.jump.is_none()) {
            crate::tui::keycaps::draw_scene_hint(
                f,
                scene,
                hints,
                hint,
            );
        }
    }
}

fn tree_view_tabs(
    f: &mut Frame, scene: &mut Scene, area: Rect, chronological: bool,
    focused: Option<bool>, pointer: Option<(u16, u16)>, enabled: bool,
) -> [Rect; 2] {
    let tabs = [(false, ["Breakdown View", "Breakdown", "B"]), (true, ["Chronological View", "Chrono", "C"])]
        .map(|(mode, labels)| view::FooterTab {
            labels, available: enabled,
            state: crate::tui::menu::ButtonState::new(focused == Some(mode), chronological == mode),
        });
    view::joined_footer_tabs(f, scene, scene.elapsed_ms, area, tabs, |_, rect| {
        pointer.is_some_and(|(x, y)| view::contains(rect, x, y))
    })
}

fn tree_controls(area: Rect) -> (Rect, Rect, [Rect; 3]) {
    let height = if area.height >= 14 { 3 } else { 1 };
    let [mode, list, actions] = Layout::vertical([Constraint::Length(height), Constraint::Min(1), Constraint::Length(height)]).areas(area);
    (mode, list, Layout::horizontal([Constraint::Fill(1); 3]).areas(actions))
}

fn inspector_columns(body: Rect) -> [Rect; 2] {
    // Give compact names enough cells to stay useful; extra width goes to the paper.
    let left = (u32::from(body.width) * 28 / 100) as u16;
    let left = left.max(24.min(body.width / 2));
    Layout::horizontal([Constraint::Length(left), Constraint::Min(0)])
        .spacing(u16::from(body.width > 80)).areas(body)
}

// Keep enough columns for the document before offering in-place Details.
// Metadata remains reachable even when the sidebar does not fit.
fn inspector_panes(right: Rect) -> [Rect; 3] {
    let min_chart = if right.height >= 26 { 7 } else { 3 };
    let height = (right.height / 5).clamp(min_chart, 7).min(right.height.saturating_sub(4));
    let [global, lower] = Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(right);
    if right.width < 102 || lower.height < 17 { return [global, lower, Rect::default()]; }
    let [reader, details] = Layout::horizontal([Constraint::Fill(55), Constraint::Fill(17)]).spacing(1).areas(lower);
    [global, reader, details]
}

fn composition_slots(f: &mut Frame, scene: &mut Scene, area: Rect, edge: Color) -> [Rect; 3] {
    let inner = if area.height >= 5 { panel(f, scene, area, BG, edge) } else { area };
    let gap = u16::from(inner.height >= 5);
    let [heading, _, bar, _, legend] = Layout::vertical([Constraint::Length(1), Constraint::Length(gap),
        Constraint::Length(1), Constraint::Length(gap), Constraint::Min(1)]).areas(inner);
    [heading, bar, legend]
}

fn details_panel(f: &mut Frame, scene: &mut Scene, area: Rect) -> Rect {
    let inner = panel(f, scene, area, BG, EDGE);
    let [head, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    menu_text(f, scene, head, "Details", LILAC, BG);
    body
}
fn format_checklist(phases: &[herdr_trackr::todos::NativeTodoPhase]) -> String {
    use crate::tui::todos::ChecklistPhase;
    use std::fmt::Write;
    let mut out = String::new();
    for (i, phase) in phases.iter().enumerate() {
        let phase = ChecklistPhase::Observed(phase);
        if i != 0 { out.push_str("\n\n"); }
        out.push_str(phase.title());
        for index in 0..phase.len() {
            let item = phase.item(index);
            write!(out, "\n  [{}] {}", item.status, item.content).unwrap();
            if let Some(reason) = item.blocker {
                write!(out, "\n    Blocker: {reason}").unwrap();
            }
        }
    }
    out
}
fn panel(f: &mut Frame, scene: &mut Scene, r: Rect, bg: Color, edge: Color) -> Rect {
    edged_panel(f, scene, r, bg, edge, [0; 4])
}
fn edged_panel(f: &mut Frame, scene: &mut Scene, r: Rect, bg: Color, edge: Color, pixel_edges: [i32; 4]) -> Rect {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(edge))
        .style(Style::default().bg(bg));
    let inner = block.inner(r);
    if scene.enabled && !r.is_empty() {
        scene.extend_clip(r);
        scene.buttons.push(HeaderButton {
            rect: r,
            label: inner,
            pixel_edges,
            center_contents: false,
            background: bg,
            border: edge,
            rounded_left: true,
            rounded_right: true,
        });
        f.render_widget(Block::default().style(Style::default().bg(bg)), inner);
    } else {
        f.render_widget(block, r);
    }
    inner
}
fn text(f: &mut Frame, r: Rect, s: &str, fg: Color, bg: Color) {
    f.render_widget(Paragraph::new(s).style(Style::default().fg(fg).bg(bg)), r);
}
/// An even-height slot has its center between terminal rows. In graphics mode
/// center the regular menu face in the whole slot rather than rounding down a row.
fn menu_text(f: &mut Frame, scene: &mut Scene, r: Rect, value: &str, color: Color, bg: Color) {
    if r.is_empty() || value.is_empty() { return; }
    if scene.enabled && r.height % 2 == 0 {
        scene.extend_clip(r);
        scene.menu_labels.push(crate::tui::graphics::MenuLabel::regular(r, value, color, bg));
        return;
    }
    let line = Rect::new(r.x, r.y + r.height / 2, r.width, 1);
    text(f, line, value, color, bg);
    if scene.enabled { scene.extend_clip(line); }
}
const HEADING_ICON_WIDTH: u16 = 5;

fn heading_icon(f: &mut Frame, scene: &mut Scene, rect: Rect, kind: Option<IconKind>, symbol: &str, color: Color, bg: Color) {
    if rect.is_empty() { return; }
    if scene.enabled && let Some(kind) = kind {
        scene.extend_clip(rect);
        scene.icons.push(Icon { rect, kind, heading: true, color, background: bg, gradient: None });
    } else {
        let width = unicode_width::UnicodeWidthStr::width(symbol) as u16;
        let line = Rect::new(rect.x + rect.width.saturating_sub(width) / 2, rect.y + rect.height / 2,
            width.min(rect.width), 1);
        text(f, line, symbol, color, bg);
    }
}


fn category_heading(f: &mut Frame, scene: &mut Scene, r: Rect, category: &grouping::Grouping, group: usize, value: &str) {
    let [icon, _, label] = Layout::horizontal([Constraint::Length(HEADING_ICON_WIDTH), Constraint::Length(1), Constraint::Min(0)]).areas(r);
    let (kind, symbol) = category.icon(group);
    heading_icon(f, scene, icon, kind, symbol, category.ink(group), BG);
    menu_text(f, scene, label, value, FG, BG);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{menu::FOCUSED_FILL, roster::{Action, State}};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    #[test]
    fn policy_and_context_share_summary_rules_columns_and_selector_hits() {
        fn caption(buf: &Buffer, title: &str) -> (u16, u16) {
            for y in 0..buf.area.height {
                for x in 0..buf.area.width.saturating_sub(title.len() as u16 - 1) {
                    if title.bytes().enumerate().all(|(i, byte)| buf[(x + i as u16, y)].symbol().as_bytes() == [byte]) {
                        assert!((0..title.len() as u16).all(|i| buf[(x + i, y)].fg == Color::White));
                        return (x, y);
                    }
                }
            }
            panic!("missing caption {title:?}");
        }
        fn divider(buf: &Buffer, x: u16, y: u16) -> (u16, u16) {
            let is_rule = |x: u16| buf[(x, y)].fg == view::MENU_DIVIDER && buf[(x, y)].symbol() == "─";
            assert!(is_rule(x), "no rule at {x}, {y}");
            ((0..=x).rev().take_while(|&x| is_rule(x)).last().unwrap(),
             (x..buf.area.width).take_while(|&x| is_rule(x)).last().unwrap())
        }

        for (width, height, aligned) in [(160, 50, true), (112, 32, true), (44, 20, false), (52, 50, false)] {
            let mut policy = State { project: Some(Uuid::nil()), capacity: Some(7), focus: 5,
                project_playback_available: true, ..State::default() };
            let mut reader = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "Owner".into());
            reader.set_owner_switching(true);
            reader.task_steps = [Some(Uuid::from_u128(1)), Some(Uuid::from_u128(2))];
            reader.focus = 8;
            let mut roster = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut context = Terminal::new(TestBackend::new(width, height)).unwrap();
            roster.draw(|f| policy.draw(f, &mut Scene::default(), &[], &[], &[], false, false, 3)).unwrap();
            context.draw(|f| reader.draw(f, &mut Scene::default())).unwrap();
            let (a, c) = (roster.backend().buffer(), context.backend().buffer());
            let (x, y) = caption(a, "Project concurrency:");
            assert_eq!((x, y), caption(c, "Agent:"));
            let top_rule = divider(a, x, y - 1);
            assert_eq!(top_rule, divider(c, x, y - 1));
            let policy_hit = |action| policy.hits.iter().find(|(_, h)| *h == action).unwrap().0;
            let reader_hit = |hit| reader.hits.iter().find(|(_, h)| *h == hit).unwrap().0;
            let playback = policy_hit(Action::ProjectPlayback);
            let agent = reader_hit(Hit::Owner(None));
            let task = reader_hit(Hit::Task(None));
            assert_eq!(top_rule, divider(a, x, playback.bottom()));
            assert_eq!(top_rule, divider(c, x, agent.bottom()));
            for (buf, rect) in [(a, policy_hit(Action::LimitFocus(true))), (c, agent)] {
                assert_eq!(buf[(rect.x + rect.width / 2, rect.y + rect.height / 2)].bg, FOCUSED_FILL);
            }
            let (limit, managed) = (caption(a, "Project agent limit:"), caption(a, "Managed agents: (0/7)"));
            if aligned {
                assert_eq!(limit, caption(c, "Task:"));
                assert_eq!(managed, caption(c, "Context used:"));
                assert_eq!((playback.x, playback.y, playback.height), (managed.0, task.y, task.height));
                for (forward, step) in [(false, Some(false)), (true, Some(true))] {
                    assert_eq!(policy_hit(Action::ParallelStep(forward)), reader_hit(Hit::Owner(step)));
                    assert_eq!(policy_hit(Action::CapacityStep(forward)), reader_hit(Hit::Task(step)));
                }
                assert_eq!(policy_hit(Action::LimitFocus(true)), agent);
                assert_eq!(policy_hit(Action::LimitFocus(false)), task);
                if width == 160 {
                    assert_eq!(caption(c, "Until compaction:").1, y);
                    assert_eq!(caption(c, "Capacity:").1, y);
                }
            } else {
                assert!(y < limit.1 && limit.1 < managed.1);
                let band = Rect::new(top_rule.0, y, top_rule.1 - top_rule.0 + 1, playback.bottom() - y);
                let mut seen = Vec::new();
                for action in [Action::ParallelStep(false), Action::LimitFocus(true), Action::ParallelStep(true),
                    Action::CapacityStep(false), Action::LimitFocus(false), Action::CapacityStep(true), Action::ProjectPlayback] {
                    let rect = policy_hit(action);
                    assert!(!rect.is_empty() && rect.intersection(band) == rect);
                    assert!(seen.iter().all(|&r| rect.intersection(r).is_empty()));
                    seen.push(rect);
                }
            }
        }
    }

    #[test]
    fn context_click_adds_under_clicked_category_without_leaving_the_reader() {
        let mut inspector = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        inspector.task_id = Some(Uuid::nil());
        let mut clipboard = Clipboard::Memory(String::new());
        let mut tty = Terminal::new(TestBackend::new(160, 45)).unwrap();
        inspector.set_tab(2);
        for group in [0, 2] {
            inspector.entries.push(Entry { group, tool: None, label: "Entry".into(), text: "value".into(),
                formatted: None, estimate: None, available: true, truncated: false, timestamp_ms: None });
        }
        inspector.rebuild();
        tty.draw(|f| inspector.draw(f, &mut Scene::default())).unwrap();
        let target = inspector.rows.iter().position(|n| *n == Node::Category(2)).unwrap();
        assert_ne!(target, inspector.row);
        let rect = inspector.hits.iter().find(|(_, h)| *h == Hit::Row(target)).unwrap().0;
        inspector.category_menu_mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Right),
            column: rect.x + 3, row: rect.y, modifiers: KeyModifiers::NONE });
        let enter = KeyEvent::from(KeyCode::Enter);
        tty.draw(|f| inspector.draw_dialog(f, &mut Scene::default())).unwrap();
        inspector.key(enter, &mut clipboard);
        tty.draw(|f| inspector.draw_dialog(f, &mut Scene::default())).unwrap();
        inspector.paste("Compiler");
        inspector.key(enter, &mut clipboard);
        tty.draw(|f| inspector.draw(f, &mut Scene::default())).unwrap();
        assert_eq!(inspector.selection_path(), "Skills / Compiler");
        assert_eq!(inspector.tab, 2);
        assert!(!inspector.working.active);
        inspector.key(KeyEvent::new(KeyCode::F(10), KeyModifiers::SHIFT), &mut clipboard);
        inspector.key(KeyEvent::from(KeyCode::Delete), &mut clipboard);
        assert!(inspector.working.modal());
        inspector.key(KeyEvent::from(KeyCode::Esc), &mut clipboard);
        tty.draw(|f| inspector.draw(f, &mut Scene::default())).unwrap();
        assert_eq!(inspector.selection_path(), "Skills / Compiler");
        inspector.key(KeyEvent::from(KeyCode::Menu), &mut clipboard);
        inspector.key(KeyEvent::from(KeyCode::Char('n')), &mut clipboard);
        tty.draw(|f| inspector.draw_dialog(f, &mut Scene::default())).unwrap();
        inspector.paste("Linker");
        inspector.key(enter, &mut clipboard);
        tty.draw(|f| inspector.draw(f, &mut Scene::default())).unwrap();
        assert_eq!(inspector.selection_path(), "Skills / Linker");
        inspector.key(KeyEvent::from(KeyCode::Menu), &mut clipboard);
        tty.draw(|f| inspector.draw_dialog(f, &mut Scene::default())).unwrap();
        inspector.key(KeyEvent::from(KeyCode::Down), &mut clipboard);
        inspector.key(enter, &mut clipboard);
        assert!(inspector.working.modal());
        tty.draw(|f| inspector.draw_dialog(f, &mut Scene::default())).unwrap();
        let form: String = tty.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
        assert!(form.contains("Linker"));
    }

    #[test]
    fn creating_a_group_keeps_the_reader_and_clipboard_action_on_screen() {
        let mut inspector = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        inspector.task_id = Some(Uuid::nil());
        inspector.set_tab(2);
        let mut clipboard = Clipboard::Memory(String::new());
        inspector.open_work(working::Command::New);
        Terminal::new(TestBackend::new(80, 24)).unwrap().draw(|f| inspector.draw_dialog(f, &mut Scene::default())).unwrap();
        inspector.paste("Test Context");
        inspector.key(KeyEvent::from(KeyCode::Enter), &mut clipboard);
        for width in [160, 54] {
            let mut tty = Terminal::new(TestBackend::new(width, 45)).unwrap();
            tty.draw(|f| inspector.draw(f, &mut Scene::default())).unwrap();
            assert_eq!(inspector.selection_label(), "Test Context");
            assert_eq!(inspector.tab, 2);
            assert!(inspector.hits.iter().any(|(_, h)| *h == Hit::Tab(2)));
            assert!(inspector.hits.iter().any(|(_, h)| *h == Hit::Action(InspectorAction::CopyRaw)));
            assert!(inspector.hits.iter().any(|(_, h)| *h == Hit::Action(InspectorAction::Close)));
        }
    }

    #[test]
    fn tree_category_edit_can_be_opened_by_tab_then_enter() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        v.task_id = Some(Uuid::nil());
        let mut c = Clipboard::Memory(String::new());
        v.entries.push(Entry { group: 5, tool: None, label: "Request".into(), text: "value".into(),
            formatted: None, estimate: None, available: true, truncated: false, timestamp_ms: None });
        v.rebuild();
        Terminal::new(TestBackend::new(120, 40)).unwrap().draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        for _ in 0..v.hits.len() {
            v.key(KeyEvent::from(KeyCode::Tab), &mut c);
            if v.focus == 10 { break; }
        }
        assert_eq!(v.focus, 10);
        v.key(KeyEvent::from(KeyCode::Enter), &mut c);
        assert!(v.working.original_under_dialog());
        assert!(matches!(v.key(KeyEvent::from(KeyCode::Esc), &mut c), Exit::Stay));
        assert!(!v.working.active);
        assert!(matches!(v.key(KeyEvent::from(KeyCode::Esc), &mut c), Exit::Close));
    }

    #[test]
    fn task_selector_never_steps_into_a_different_scope_or_replaces_a_missing_selection() {
        let id=Uuid::from_u128;
        let project=id(10);
        let make=|n:u128, owner:u128, state:&str| -> Task {
            serde_json::from_value(serde_json::json!({"id":id(n),"project_id":project,
                "title":format!("Synthetic {n}"),"task_kind":"standard","model":"provider/synthetic",
                "status":"todo","execution_state":state,"agent_id":id(owner)})).unwrap()
        };
        let tasks=[make(1,5,"running"),make(2,6,"idle"),make(3,5,"succeeded"),make(4,5,"idle")];
        let owner=Owner::Managed(project,id(5));
        let pick=|chosen| { let (task,steps)=owner.select_task(&tasks,chosen);(task.map(|t|t.id),steps) };
        assert_eq!(pick(None),(Some(id(1)),[Some(id(4)),Some(id(3))]));
        assert_eq!(pick(Some(id(3))),(Some(id(3)),[Some(id(1)),Some(id(4))]));
        assert!(pick(Some(id(2))).0.is_none());
        assert_eq!(Owner::pinned(&tasks[2]).select_task(&tasks,None).1,[None,None]);
    }

    #[test]
    fn confirmed_legacy_owner_shows_only_published_task_history_without_a_grant_or_editor() {
        let id = Uuid::from_u128;
        let task = |project, owner, n, text| -> Task {
            serde_json::from_value(serde_json::json!({"id":id(n), "project_id":id(project), "agent_id":id(owner),
                "title":"Same title", "description":text, "task_kind":"standard", "status":"done", "execution_state":"succeeded"})).unwrap()
        };
        let tasks = [task(1, 2, 3, "Published request"), task(1, 4, 5, "Other owner"), task(6, 2, 7, "Other project")];
        let mut view = Inspector::roster(Owner::Managed(id(1), id(2)), "Owner".into(), "private");
        view.show_legacy_history(id(6));
        assert!(view.page == Page::Live && view.owner_panel.is_some());
        view.show_legacy_history(id(1));
        let unused_grant = (String::from("private"), std::path::PathBuf::from("/no-legacy-reader"));
        view.load(&tasks, Some(&unused_grant));
        assert!(view.page == Page::LegacyHistory && view.owner_panel.is_none());
        assert_eq!(view.selection_source(), "Historical public task snapshot (not live OMP context)");
        assert_eq!(view.task_id, Some(id(3)));
        assert_eq!(view.copy_text(false), "Published request");
        assert_eq!(view.task_steps, [None; 2]);
        assert!(view.usage.used().is_none() && view.runtime.basis.is_none());
        let mut clipboard = Clipboard::Memory(String::new());
        for code in [KeyCode::F(3), KeyCode::F(4), KeyCode::Char('e')] {
            view.key(KeyEvent::from(code), &mut clipboard);
            assert!(view.page == Page::LegacyHistory && !view.working.active);
        }
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|f| view.draw(f, &mut Scene::default())).unwrap();
        assert!(!view.hits.iter().any(|(_, hit)| matches!(hit, Hit::Work(_) | Hit::Action(
            InspectorAction::SavePreset | InspectorAction::LoadPreset))));
        view.load(&tasks[1..], Some(&unused_grant));
        assert!(view.entries.is_empty() && view.task_id.is_none());
        assert_eq!(view.task, "No published tasks");
    }

    #[test]
    fn footer_copies_the_requested_representation_regardless_of_active_tab() {
        let mut viewer = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        viewer.entries.push(Entry {
            group: 5, tool: None, label: "Task request".into(), estimate: Some(2), text: "do this".into(),
            formatted: None, available: true, truncated: false, timestamp_ms: None,
        });
        viewer.rows = vec![Node::Category(5)];
        viewer.row = 0;
        let mut clipboard = Clipboard::Memory(String::new());
        for (width, height) in [(120, 40), (40, 20)] {
            viewer.set_tab(2); // Neither copy action should put metadata on the clipboard.
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| viewer.draw(f, &mut Scene::default())).unwrap();
            let rect = viewer.hits.iter().find(|(_, h)| *h == Hit::Action(InspectorAction::CopyRaw)).unwrap().0;
            viewer.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: rect.x,
                row: rect.y, modifiers: KeyModifiers::NONE }, &mut clipboard);
            assert!(matches!(&clipboard, Clipboard::Memory(s) if s == "do this"));
            viewer.key(KeyEvent::from(KeyCode::Char('v')), &mut clipboard);
            assert!(matches!(&clipboard, Clipboard::Memory(s) if s == "Task request\ndo this"));
            assert_eq!(viewer.tab, 2);
            viewer.key(KeyEvent::from(KeyCode::Tab), &mut clipboard);
            assert!(matches!(viewer.key(KeyEvent::from(KeyCode::Enter), &mut clipboard), Exit::Close));
        }
    }

    #[test]
    fn expanded_reader_keeps_return_hint_visible_on_a_narrow_terminal() {
        let mut viewer = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        viewer.load(&[], None);
        viewer.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), &mut Clipboard::Memory(String::new()));
        let mut terminal = Terminal::new(TestBackend::new(34, 16)).unwrap();
        terminal.draw(|f| viewer.draw(f, &mut Scene::default())).unwrap();
        let body = viewer.hits.iter().find(|(_, h)| *h == Hit::Body).unwrap().0;
        let buffer = terminal.backend().buffer();
        assert!((body.bottom()..15).any(|y| (1..33).map(|x| buffer[(x,y)].symbol()).collect::<String>().contains("return")));
    }

    #[test]
    fn expanded_navigation_reaches_logical_line_after_wrapping() {
        let mut viewer = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        let raw = format!("{}\nTARGET\n{}", "wide line ".repeat(90), "tail\n".repeat(30));
        viewer.entries.push(Entry {
            group: 5, tool: None, label: "Task request".into(), estimate: Some(raw.len().div_ceil(4)), text: raw.clone(), formatted: None,
            available: true, truncated: false, timestamp_ms: None,
        });
        viewer.rebuild();
        let mut terminal = Terminal::new(TestBackend::new(44, 14)).unwrap();
        let mut scene = Scene::default();
        let mut clipboard = Clipboard::Memory(String::new());
        viewer.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), &mut clipboard);
        terminal.draw(|f| viewer.draw(f, &mut scene)).unwrap();
        for ch in "g2".chars() {
            viewer.key(KeyEvent::from(KeyCode::Char(ch)), &mut clipboard);
        }
        viewer.key(KeyEvent::from(KeyCode::Enter), &mut clipboard);
        terminal.draw(|f| viewer.draw(f, &mut scene)).unwrap();
        let frame = terminal.backend().buffer();
        let body = viewer.paper.area; // text viewport excludes the line-number gutter
        let first: String = (body.x..body.x+6).map(|x| frame[(x,body.y)].symbol()).collect();
        assert_eq!(first, "TARGET");
        viewer.key(KeyEvent::from(KeyCode::Char('c')), &mut clipboard);
        assert!(matches!(&clipboard, Clipboard::Memory(text) if text == &raw));
    }
}
