//! Snapshot grouping and separately authorized working copies never mutate provider context.
use super::*;
use crate::tui::input::Input;
use herdr_trackr::{
    context_client::{DraftAuthorizationRefused, PrivateGrant},
    inspection::{ContextOwner, draft::*},
};
use std::{
    path::PathBuf,
    sync::mpsc::{Receiver, TryRecvError},
    time::{Duration, Instant},
};
mod surface;
mod focus;
pub(super) mod editor;
mod preview;
mod snapshot;
use snapshot::Document;
pub(super) use snapshot::{Command, source_category_id, user_created_category};
use editor::{Editor, control};

#[derive(Clone)]
struct Scope {
    origin: String,
    file: PathBuf,
    project: Uuid,
    task: Uuid,
    owner: ContextOwner,
    state: herdr_trackr::types::ExecutionState,
    attempt: Option<Uuid>,
    native_session: Option<String>,
}
#[derive(Clone, Copy, PartialEq)]
enum RowKey {
    Category(usize),
    Entry(usize),
}
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Action {
    Back,
    Close,
    Timeline(bool),
    Open,
    Start,
    New,
    NewSubcategory,
    CategoryCommand(Command),
    Edit,
    Delete,
    Move,
    Select(usize),
    Editor,
    View(usize),
    Wrap,
    SaveText,
    DiscardText,
    Name,
    Previous,
    Next,
    Choose,
    Palette(bool),
    ColorFocus,
    Hex,
    Save,
    Cancel,
}
enum Form {
    Start,
    Rename {
        id: String,
        child: bool,
        name: Input,
        name_hits: Vec<view::Hit>,
    },
    Category {
        parent_id: Option<String>,
        name: Input,
        symbol: String,
        color: Input,
    },
    Move {
        entry: Uuid,
        target: usize,
    },
    Delete {
        id: String,
        question: String,
    },
    Discard {
        next: Action,
        previous: (usize, Option<usize>, bool),
    },
}
enum SelectAfter {
    Category(String),
    Entry(Uuid),
}
type Reply = Result<Option<ContextDraft>, anyhow::Error>;
struct Pending {
    reply: Receiver<Reply>,
    saving_text: bool,
    writing: bool,
}
#[derive(Default)]
pub(super) struct Working {
    scope: Option<Scope>,
    pub(super) active: bool,
    inline: bool,
    close_requested: bool,
    chronological: bool,
    original_under_dialog: bool,
    doc: Option<Document>,
    command: Option<(Command, Option<String>)>,
    menu_target: Option<String>,
    snapshot_selection: Option<String>,
    root_notice: Option<String>,
    after_save: Option<Action>,
    pending: Option<Pending>,
    check_at: Option<Instant>,
    empty: bool,
    message: String,
    form: Option<Form>,
    rows: Vec<RowKey>,
    row: usize,
    offset: usize,
    slots: usize,
    chart: Rect,
    legend_row: u16,
    legend_end: u16,
    metadata_area: Rect,
    metadata_end: u16,
    metadata_row: u16,
    focus: usize,
    focused_row: Option<usize>,
    editing_field: bool,
    after: Option<SelectAfter>,
    editor: Option<Editor>,
    mode: usize,
    pub(super) nowrap: bool,
    stale: bool,
    hits: Vec<(Rect, Action)>,
    pointer: Option<(u16, u16)>,
}

impl Working {
    pub(super) fn modal(&self) -> bool { self.form.is_some() }
    pub(super) fn set_pointer(&mut self, pointer: Option<(u16, u16)>) { self.pointer = pointer; }
    pub(super) fn hovering_control(&self) -> bool {
        self.active && self.pointer.is_some_and(|(x, y)| self.hits.iter().rev()
            .find(|(r, _)| view::contains(*r, x, y))
            .is_some_and(|&(_, a)| self.enabled(a) && !matches!(a, Action::Select(_) | Action::Editor
                | Action::Name | Action::Hex | Action::ColorFocus)))
    }
    pub(super) fn writing(&self) -> bool { self.pending.as_ref().is_some_and(|p| p.writing) }
    pub(super) fn inline(&self) -> bool { self.active && self.inline && self.editor.is_some() }
    pub(super) fn can_save_text(&self) -> bool { self.inline() && !self.writing() && self.enabled(Action::SaveText) }
    pub(super) fn save_text(&mut self) { if self.can_save_text() { self.act(Action::SaveText); } }
    pub(super) fn can_discard_text(&self) -> bool { self.inline() && self.enabled(Action::DiscardText) }
    pub(super) fn discard_text(&mut self) { if self.can_discard_text() { self.act(Action::DiscardText); } }
    pub(super) fn paper_mode(&self) -> usize { self.mode }
    pub(super) fn toggle_wrap(&mut self) {
        self.nowrap = !self.nowrap;
        if let Some(editor) = &mut self.editor { editor.follow(); }
    }
    pub(super) fn paper_focused(&self) -> bool { self.form.is_none() && self.inline() && self.is_focused(Action::Editor) && self.editing_field }
    pub(super) fn paper_status(&self) -> &str {
        if !self.message.is_empty() { &self.message }
        else if self.dirty() { "Unsaved draft · not sent" }
        else if self.has_unsaved() { "Unsaved edits in other entries · not sent" }
        else if self.is_snapshot() { "Local snapshot copy · not sent" }
        else { "Working copy · not sent" }
    }
    pub(super) fn paper_tab(&mut self, tab: usize) { self.act(Action::View(tab)); }
    pub(super) fn paper_entry(&self) -> Option<usize> {
        match (self.inline(), self.rows.get(self.row)) { (true, Some(RowKey::Entry(i))) => Some(*i), _ => None }
    }
    pub(super) fn paper_input(&mut self) -> Option<&mut Input> {
        if self.form.is_some() || self.stale || self.pending.as_ref().is_some_and(|p| p.writing) { return None; }
        self.focus = self.editor_focus();
        self.editing_field = true;
        self.editor.as_mut().map(|e| &mut e.input)
    }
    pub(super) fn paper_pose(&self) -> Option<(usize, usize, Option<(usize,usize)>)> {
        let i = self.paper_entry()?;
        let input = &self.editor.as_ref()?.input;
        Some((i, input.cursor, input.selection()))
    }
    pub(super) fn paper_text<'a>(&'a self, i: usize, original: &'a str) -> &'a str {
        if !self.is_snapshot() { return original; }
        self.doc.as_ref().and_then(|d| d.entries.get(i)).and_then(|e| self.find_draft_text(e)).unwrap_or(original)
    }
    pub(super) fn has_snapshot(&self) -> bool { self.is_snapshot() }
    pub(super) fn find_draft(&self) -> Option<(&[DraftCategory], &[DraftEntry])> {
        let d = self.doc.as_ref().filter(|_| self.active && !self.inline())?;
        Some((&d.categories, &d.entries))
    }
    pub(super) fn find_draft_text<'a>(&'a self, entry: &'a DraftEntry) -> Option<&'a str> {
        self.editor.as_ref().filter(|e| e.entry == entry.id)
            .or_else(|| self.doc.as_ref()?.parked.get(&entry.id))
            .map(|e| e.input.text.as_str()).or(entry.markdown.as_deref())
    }
    pub(super) fn find_version(&self) -> Option<(Uuid, i64, Option<(Uuid, u64)>, bool)> {
        let d = self.doc.as_ref()?;
        Some((d.id, d.revision, self.editor.as_ref().map(|e| (e.entry, e.generation)), self.active))
    }
    pub(super) fn paper_version(&self) -> (i64, Option<(usize,u64)>) {
        (self.doc.as_ref().map_or(0, |d| d.revision), self.paper_entry().zip(self.editor.as_ref().map(|e| e.generation)))
    }
    pub(super) fn original_under_dialog(&self) -> bool {
        self.active && self.original_under_dialog
    }
    pub(super) fn take_snapshot_selection(&mut self) -> Option<String> { self.snapshot_selection.take() }
    pub(super) fn take_root_notice(&mut self) -> Option<String> { self.root_notice.take() }

    // Root-launched commands borrow the working controls, not their navigation surface.
    fn finish_root_action(&mut self) {
        if !self.original_under_dialog || self.form.is_some() || self.command.is_some() || self.pending.is_some() { return; }
        self.original_under_dialog = false;
        self.active = false;
        self.editor = None;
        self.focus = 0;
        self.root_notice = (!self.message.is_empty()).then(|| std::mem::take(&mut self.message));
        if !self.is_snapshot() {
            self.doc = None;
            self.rows.clear();
            self.check_at = None;
        }
    }
    pub(super) fn notice(&self) -> &str { &self.message }
    pub(super) fn take_close(&mut self) -> bool { std::mem::take(&mut self.close_requested) }
    pub(super) fn leave_inline(&mut self) -> bool {
        if self.inline() && self.is_snapshot() {
            if self.modal() { return false; }
            if self.dirty() {
                let editor = self.editor.take().unwrap();
                let doc = self.doc.as_mut().unwrap();
                doc.parked.insert(editor.entry, editor);
                // Find and the paper can skip frames between two entry switches.
                doc.revision += 1;
            }
        }
        self.act(Action::Back);
        !self.active
    }
    pub(super) fn bound_to(&self, task: Option<&Task>, reader: &(String, PathBuf)) -> bool {
        let Some(task) = task else { return self.scope.is_none(); };
        if self.scope.is_none() { return Owner::task_owner(task).is_none(); }
        self.scope.as_ref().is_some_and(|s| {
            s.task == task.id
                && s.project == task.project_id
                && s.origin == reader.0
                && s.file == reader.1
                && s.state == task.execution_state
                && s.native_session.as_deref() == task.native_source.as_ref().map(|n| n.session_id.as_str())
                && match (&s.owner, &task.native_source) {
                    (ContextOwner::Managed { agent_id }, None) => Some(*agent_id) == task.agent_id,
                    (ContextOwner::Native { agent_id, occupancy_id, prompt_id }, Some(source)) =>
                        agent_id == &source.agent_id && Some(*occupancy_id) == source.occupancy_id && prompt_id == &source.prompt_id,
                    _ => false,
                }
        })
    }
    pub(super) fn bind(&mut self, task: Option<&Task>, reader: &(String, PathBuf)) {
        let Some(task) = task else {
            if self.scope.is_some() { *self = Self::default(); }
            return;
        };
        if self.bound_to(Some(task), reader) {
            self.poll();
            return;
        }
        *self = Self::default();
        self.scope = Owner::task_owner(task).map(|owner| Scope {
            origin: reader.0.clone(),
            file: reader.1.clone(),
            project: task.project_id,
            task: task.id,
            owner,
            state: task.execution_state,
            attempt: None,
            native_session: task.native_source.as_ref().map(|source| source.session_id.clone()),
        });
    }

    // The board does not expose the internal attempt ID. Learn it only from
    // the operator-authorized report, and fence the independently polled copy.
    pub(super) fn observe_attempt(&mut self, attempt: Option<Uuid>) {
        let Some(scope) = &mut self.scope else { return; };
        let previous = scope.attempt.or_else(|| self.doc.as_ref()?.source.as_ref()?.attempt);
        scope.attempt = attempt;
        if previous.is_some() && previous != attempt {
            let scope = self.scope.take();
            *self = Self { scope, ..Self::default() };
        }
    }

    pub(super) fn unbind(&mut self) {
        if self.scope.is_some() { *self = Self::default(); }
    }

    fn saved_text(&self, id: Uuid) -> Option<&str> {
        self.doc.as_ref()?.entries.iter().find(|e| e.id == id)?.markdown.as_deref()
    }

    fn dirty(&self) -> bool {
        self.editor.as_ref().is_some_and(|edit| edit.input.text != self.saved_text(edit.entry).unwrap_or(""))
    }

    fn editor_focus(&self) -> usize { self.actions().len() + 1 }

    fn sync_editor(&mut self, force: bool) {
        let Some(&RowKey::Entry(index)) = self.rows.get(self.row) else { self.editor = None; return; };
        let doc = self.doc.as_mut().unwrap();
        let entry = &doc.entries[index];
        let id = entry.id;
        if !force && self.editor.as_ref().is_some_and(|edit| edit.entry == id) { return; }
        let other_bytes: usize = doc.entries.iter().filter(|e| e.id != id).map(|e| {
            let saved = e.markdown.as_ref().map_or(0, String::len);
            doc.parked.get(&e.id).map_or(saved, |edit| saved.max(edit.input.text.len()))
        }).sum();
        let limit = MAX_ENTRY_BYTES.min(MAX_MARKDOWN_BYTES.saturating_sub(other_bytes));
        self.editor = Some(if let Some(mut edit) = doc.parked.remove(&id) {
            edit.limit = limit;
            edit
        } else {
            Editor::new(id, entry.markdown.as_deref(), limit)
        });
    }

    fn scroll_metadata(&mut self, key: KeyCode) {
        self.metadata_row = match key {
            KeyCode::Down => self.metadata_row.saturating_add(1),
            KeyCode::PageDown => self.metadata_row.saturating_add(self.metadata_area.height),
            KeyCode::Up => self.metadata_row.saturating_sub(1),
            KeyCode::PageUp => self.metadata_row.saturating_sub(self.metadata_area.height),
            KeyCode::Home => 0, KeyCode::End => self.metadata_end, _ => self.metadata_row,
        }.min(self.metadata_end);
    }

    fn select(&mut self, row: usize) {
        if row >= self.rows.len() { return; }
        if row != self.row && self.dirty() {
            self.confirm_discard(Action::Select(row));
        } else {
            if self.row != row { self.metadata_row = 0; }
            self.row = row;
            self.sync_editor(false);
        }
        self.reveal_row(row);
    }

    fn reveal_row(&mut self, cursor: usize) {
        if self.slots > 0 {
            self.offset = self.offset.min(self.rows.len().saturating_sub(self.slots))
                .min(cursor).max((cursor + 1).saturating_sub(self.slots));
        }
    }

    fn confirm_discard(&mut self, next: Action) {
        self.form = Some(Form::Discard { next, previous: (self.focus, self.focused_row, self.editing_field) });
        self.hits.clear();
        self.focus = 1;
    }

    fn discard(&mut self) {
        self.stale = false;
        self.message.clear();
        self.sync_editor(true);
    }
    pub(super) fn due(&self) -> bool {
        self.pending.is_some() || self.check_at.is_some_and(|at| Instant::now() >= at)
    }
    pub(super) fn open(&mut self) {
        self.active = true;
        if self.stale && !self.dirty() { self.discard(); }
        self.message.clear();
        self.request(None);
    }
    fn request(&mut self, change: Option<DraftChange>) {
        if self.pending.is_some() {
            return;
        }
        let Some(s) = self.scope.clone() else {
            self.message="To create a working copy, you need access to this task’s entries and permission to save drafts.".into();
            return;
        };
        let saving_text = matches!(&change, Some(DraftChange::Edit { edits, .. })
            if matches!(edits.as_slice(), [DraftEdit::SetMarkdown { .. }]));
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.pending = Some(Pending { reply: rx, saving_text, writing: change.is_some() });
        self.check_at = None;
        std::thread::spawn(move || {
            let result = PrivateGrant::load(&s.file).map_err(|_| DraftAuthorizationRefused.into())
                .and_then(|g| match change {
                Some(c) => g
                    .save_draft_blocking(&s.origin, s.project, s.task, &s.owner, &c)
                    .map(Some),
                None => g
                    .open_draft_blocking(&s.origin, s.project, s.task, &s.owner)
                    .map(|slot| slot.draft),
            });
            let _ = tx.send(result);
        });
    }
    fn poll(&mut self) {
        self.poll_reply();
        self.finish_root_action();
    }

    fn poll_reply(&mut self) {
        if self.pending.is_none() && self.check_at.is_some_and(|at| Instant::now() >= at) {
            self.request(None);
        }
        let Some(rx) = &self.pending else {
            return;
        };
        let result = match rx.reply.try_recv() {
            Ok(v) => v,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("Lost the connection. Reopen the working copy before editing.")),
        };
        let saving_text = rx.saving_text;
        let root_write = self.original_under_dialog && rx.writing && self.command.is_none();
        let dirty = self.dirty();
        self.pending = None;
        let after_save = if saving_text { self.after_save.take() } else { None };
        match result {
            Ok(Some(d)) => {
                if self.scope.as_ref().is_none_or(|s| s.attempt.is_some_and(|id| Some(id) != d.source.attempt)
                    || s.native_session.as_ref().is_some_and(|session| session != &d.source.session_id)) {
                    self.clear_document("The source changed. Select the task again and reopen its working copy.".into(), false);
                    return;
                }
                self.check_at = Some(Instant::now() + Duration::from_secs(5));
                if self
                    .doc
                    .as_ref()
                    .is_some_and(|previous| previous.id == d.id && previous.revision == d.revision)
                {
                    if saving_text { self.message = "Working copy already saved.".into(); }
                    self.run_private_command();
                    return;
                }
                let same_source = self.doc.as_ref().is_some_and(|old| old.id == d.id
                    && old.source.as_ref().is_some_and(|s| s.session_id == d.source.session_id && s.attempt == d.source.attempt));
                let keep_editor = same_source && (saving_text || dirty);
                self.stale = keep_editor && dirty && !saving_text;
                let conflict = self.form.take().is_some() || self.stale;
                self.message = if root_write {
                    "Working copy saved. Confirmed context is unchanged.".into()
                } else if saving_text {
                    "Working copy saved. Nothing was sent to the agent.".into()
                } else if conflict {
                    "This draft changed elsewhere. Copy any edits you want to keep, then discard and reopen.".into()
                } else { String::new() };
                if self.after.is_none() && same_source && let Some(editor) = &self.editor {
                    self.after = Some(SelectAfter::Entry(editor.entry));
                }
                self.empty = false;
                self.doc = Some(d.into());
                self.rebuild_rows();
                if !keep_editor { self.sync_editor(true); self.focus = 0; }
                else if conflict { self.focus = self.editor_focus(); }
                self.run_private_command();
                if same_source && !self.dirty() && let Some(next) = after_save { self.act(next); }
            }
            Err(error) if saving_text && !error.is::<DraftAuthorizationRefused>() => {
                // Keep local unsaved bytes; don't retry or overwrite a newer revision.
                self.after = None;
                self.stale = true;
                self.check_at = Some(Instant::now() + Duration::from_secs(5));
                self.message = format!("{error}. Your edits are still here. Copy them before discarding or reopening.");
            }
            other => {
                let empty = matches!(other, Ok(None));
                let mut message = other.err().map(|e| e.to_string())
                    .unwrap_or_else(|| "No working copy yet. Start copies the entry names but leaves the text blank.".into());
                if dirty { message.push_str(" Local edits were cleared because Trackr couldn’t verify the source."); }
                self.clear_document(message, empty);
            }
        }
    }

    fn clear_document(&mut self, message: String, empty: bool) {
        self.empty = empty;
        self.message = message;
        self.doc = None;
        self.editor = None;
        self.stale = false;
        self.rows.clear();
        self.after = None;
        if !empty { self.command = None; }
        self.form = None;
        self.hits.clear();
        self.check_at = None;
        self.focus = 0;
        if empty && self.original_under_dialog && self.command.is_some() {
            self.form = Some(Form::Start);
            self.focus = 1; // Creating a persisted working copy needs explicit confirmation.
        }
        self.row = 0;
        self.offset = 0;
    }
    fn submit(&mut self, edit: DraftEdit, after: SelectAfter) {
        if self.is_snapshot() {
            let doc = self.doc.as_mut().unwrap();
            let grouping = !matches!(&edit, DraftEdit::SetMarkdown { .. });
            match edit_draft_rows(&mut doc.categories, &mut doc.entries, edit) {
                Ok(()) => {
                    doc.revision += 1;
                    doc.grouping_changed |= grouping;
                    if grouping { doc.refresh_visibility(); }
                    self.after = Some(after);
                    self.rebuild_rows();
                    if self.original_under_dialog && grouping {
                        self.snapshot_selection = self.selected_category().map(|c| c.id.clone());
                    } else { self.sync_editor(false); }
                    self.message = "Saved in this window only. The original is unchanged.".into();
                }
                Err(err) => self.message = err,
            }
            return;
        }
        let Some(doc) = &self.doc else {
            return;
        };
        let change = DraftChange::Edit {
            draft_id: doc.id,
            expected_revision: doc.revision,
            edits: vec![edit],
        };
        self.after = Some(after);
        self.request(Some(change));
    }
    fn category(&self) -> Option<&DraftCategory> {
        let doc = self.doc.as_ref()?;
        match *self.rows.get(self.row)? {
            RowKey::Category(i) => doc.categories.get(i),
            RowKey::Entry(_) => None,
        }
    }
    fn selected_category(&self) -> Option<&DraftCategory> {
        self.category().or_else(|| {
            let id = &self.entry()?.category_id;
            self.doc.as_ref()?.categories.iter().find(|c| &c.id == id)
        })
    }
    fn selected_root(&self) -> Option<&DraftCategory> {
        let categories = &self.doc.as_ref()?.categories;
        let mut category = self.selected_category()?;
        for _ in 0..categories.len() {
            let Some(parent) = &category.parent_id else { return Some(category); };
            category = categories.iter().find(|c| &c.id == parent)?;
        }
        None
    }
    fn entry(&self) -> Option<&DraftEntry> {
        let doc = self.doc.as_ref()?;
        match *self.rows.get(self.row)? {
            RowKey::Entry(i) => doc.entries.get(i),
            RowKey::Category(_) => None,
        }
    }
    fn enabled(&self, a: Action) -> bool {
        match a {
            Action::Cancel => true,
            _ if self.pending.as_ref().is_some_and(|p| p.writing) => false,
            Action::Back | Action::Close => true,
            Action::Timeline(_) => self.doc.is_some() && !self.dirty(),
            Action::Select(i) => i < self.rows.len(),
            Action::View(_) | Action::Editor => self.editor.is_some(),
            Action::DiscardText => self.dirty(),
            _ if self.pending.is_some() => false,
            Action::SaveText => !self.stale && (self.dirty()
                || matches!(self.form, Some(Form::Discard { next: Action::Close, .. })) && self.has_unsaved()),
            Action::Open => self.scope.is_some(),
            Action::Start => self.empty,
            Action::New => self.doc.is_some(),
            Action::NewSubcategory => self.selected_category().is_some(),
            Action::Edit => self.selected_category().is_some(),
            Action::Delete => self.selected_category().is_some_and(|c| c.id != UNCATEGORIZED),
            Action::Move => self.entry().is_some(),
            _ => true,
        }
    }
    fn new_color(&self) -> String {
        // Reuse roster pastels, avoiding inks already used by the document's 32 categories.
        let categories = &self.doc.as_ref().unwrap().categories;
        for brightness in [100, 88, 76, 64] {
            for hex in super::super::PASTELS {
                let Some(Color::Rgb(r, g, b)) = super::super::color(hex) else { continue };
                let shade = |v: u8| u32::from(v) * brightness / 100u32;
                let ink = format!("#{:02x}{:02x}{:02x}", shade(r), shade(g), shade(b));
                if !categories.iter().any(|c| c.presentation.color.eq_ignore_ascii_case(&ink)) {
                    return ink;
                }
            }
        }
        unreachable!("more palette inks than permitted categories")
    }
    fn act(&mut self, a: Action) {
        if !self.enabled(a) {
            return;
        }
        if a == Action::Close && self.has_unsaved()
            || self.dirty() && matches!(a, Action::Back | Action::Close | Action::Open | Action::New | Action::NewSubcategory | Action::CategoryCommand(..) | Action::Edit | Action::Delete | Action::Move | Action::DiscardText) {
            if a == Action::Close && self.is_snapshot() { self.message.clear(); }
            self.confirm_discard(a);
            return;
        }
        match a {
            Action::Timeline(chronological) => {
                if chronological == self.chronological { return; }
                let selected = self.rows.get(self.row).copied();
                self.chronological = chronological;
                self.rebuild_rows();
                self.row = self.rows.iter().position(|&r| Some(r) == selected).unwrap_or(0);
                self.reveal_row(self.row);
                self.sync_editor(false);
            }
            Action::Close => {
                self.act(Action::Back);
                self.close_requested = !self.active;
            }
            Action::Back => {
                if self.is_snapshot() {
                    self.active = false;
                    self.original_under_dialog = false;
                    self.form = None;
                    self.editor = None;
                    return;
                }
                let scope = self.scope.take();
                *self = Self {
                    scope,
                    nowrap: self.nowrap,
                    ..Self::default()
                };
            }
            Action::Open => self.open(),
            Action::Start => self.request(Some(DraftChange::Start)),
            Action::Select(i) => {
                self.focused_row = None;
                if i == self.row || !self.dirty() { self.focus = 0; }
                self.select(i);
            }

            Action::Editor => {
                self.focus = self.editor_focus();
                self.editing_field = true;
                if let Some(edit) = &mut self.editor { edit.follow(); }
            }
            Action::View(mode) => {
                self.mode = mode;
                self.act(Action::Editor);
            }
            Action::Wrap => self.toggle_wrap(),
            Action::SaveText => {
                if let Some(Form::Discard { next, previous }) = self.form {
                    if next == Action::Close && self.is_snapshot() {
                        self.save_all();
                        if !self.has_unsaved() {
                            self.form = None;
                            self.act(Action::Close);
                        }
                        return;
                    }
                    self.after_save = Some(next);
                    (self.focus, self.focused_row, self.editing_field) = previous;
                    self.form = None;
                }
                let Some(edit) = &self.editor else { return; };
                let id = edit.entry;
                self.message = "Saving working copy…".into();
                self.submit(DraftEdit::SetMarkdown { entry_id: id, markdown: edit.input.text.clone() }, SelectAfter::Entry(id));
                if self.pending.is_none() && let Some(next) = self.after_save.take() && !self.dirty() { self.act(next); }
            }
            Action::DiscardText => {}
            Action::CategoryCommand(cmd) => {
                if let Some(id) = self.menu_target.take() { self.category_command(cmd, &id); }
            }
            Action::Edit => {
                let Some(c) = self.selected_category() else { return };
                self.form = Some(Form::Rename { id: c.id.clone(), child: c.parent_id.is_some(),
                    name: Input::new(&c.presentation.name), name_hits: Vec::new() });
                self.message.clear();
                self.focus = 0;
                self.editing_field = true;
                self.hits.clear();
            }
            Action::New | Action::NewSubcategory => {
                let parent_id = if a == Action::NewSubcategory {
                    let Some(root) = self.selected_root() else { return };
                    Some(root.id.clone())
                } else { None };
                self.form = Some(Form::Category {
                    parent_id,
                    name: Input::default(),
                    symbol: GROUPS[4].0.to_owned(),
                    color: Input::new(self.new_color()),
                });
                self.focus = 0;
                self.editing_field = true;
                self.hits.clear();
            }
            Action::Delete => {
                if let (Some(c), Some(d)) = (self.selected_category(), &self.doc) {
                    let count = d.entries.iter().filter(|e| e.category_id == c.id).count();
                    let dest = d
                        .categories
                        .iter()
                        .find(|c| c.id == UNCATEGORIZED)
                        .map_or("Uncategorized", |c| c.presentation.name.as_str());
                    let children = if d.categories.iter().any(|child| child.parent_id.as_deref() == Some(c.id.as_str())) {
                        " Child categories move up one level."
                    } else { "" };
                    self.form = Some(Form::Delete {
                        id: c.id.clone(),
                        question: format!(
                            "Delete “{}”? In this copy, {count} {} will move to “{dest}”.{children} The original context and files stay unchanged.",
                            c.presentation.name,
                            if count == 1 { "entry" } else { "entries" }
                        ),
                    });
                    self.hits.clear();
                    self.focus = 1;
                }
            }
            Action::Move => {
                if let (Some(e), Some(d)) = (self.entry(), &self.doc) {
                    self.form = Some(Form::Move {
                        entry: e.id,
                        target: d
                            .categories
                            .iter()
                            .position(|c| c.id == e.category_id)
                            .unwrap_or(0),
                    });
                    self.hits.clear();
                    self.focus = 0;
                }
            }
            Action::Previous | Action::Next => {
                let step =
                    |i: usize, len: usize| (i + if a == Action::Next { 1 } else { len - 1 }) % len;
                match &mut self.form {
                    Some(Form::Category { symbol, .. }) => {
                        let symbols = &GROUPS[..DRAFT_GROUPS];
                        let i = symbols.iter().position(|(s, _)| *s == symbol).unwrap_or(0);
                        *symbol = symbols[step(i, symbols.len())].0.into();
                        self.focus = 1;
                    }
                    Some(Form::Move { target, .. }) => {
                        *target = step(*target, self.doc.as_ref().unwrap().categories.len());
                        self.focus = 0;
                    }
                    _ => {}
                }
            }
            Action::ColorFocus => self.focus = 2,
            Action::Hex => { self.focus = 3; self.editing_field = true; }
            Action::Palette(forward) => {
                if let Some(Form::Category { color, .. }) = &mut self.form {
                    let palette = &super::super::PASTELS;
                    let index = palette.iter().position(|hex| color.text.eq_ignore_ascii_case(hex));
                    let next = match (index, forward) {
                        (Some(i), true) => (i + 1) % palette.len(),
                        (Some(i), false) => (i + palette.len() - 1) % palette.len(),
                        (None, true) => 0,
                        (None, false) => palette.len() - 1,
                    };
                    *color = Input::new(palette[next]);
                    self.focus = 2;
                }
            }
            Action::Name => { self.focus = 0; self.editing_field = true; }
            Action::Choose => {
                self.focus = usize::from(matches!(self.form, Some(Form::Category { .. })))
            }
            Action::Cancel => {
                match self.form.take() {
                    Some(Form::Discard { previous, .. }) => {
                        (self.focus, self.focused_row, self.editing_field) = previous;
                    }
                    Some(_) if self.original_under_dialog => {
                        self.command = None;
                        self.pending = None; // Cancel an access recheck along with the dialog.
                        self.message.clear();
                        self.focus = 0;
                    }
                    _ => self.focus = 0,
                }
                self.finish_root_action();
            }
            Action::Save => {
                if let Some(Form::Rename { name, .. } | Form::Category { name, .. }) = &self.form
                    && (name.text.is_empty() || name.text.len() > 128 || name.text != name.text.trim()) {
                    self.message = "Enter a name up to 128 UTF-8 bytes without leading or trailing spaces.".into();
                    self.focus = 0;
                    self.editing_field = true;
                    return;
                }
                if let Some(Form::Category { color, .. }) = &self.form {
                    let hex = color.text.as_bytes();
                    if hex.len() != 7 || hex[0] != b'#' || !hex[1..].iter().all(u8::is_ascii_hexdigit) {
                        self.message = "Enter a color as #RRGGBB.".into();
                        self.focus = 3;
                        self.editing_field = true;
                        return;
                    }
                }
                let Some(form) = self.form.take() else { return };
                self.message.clear();
                match form {
                    Form::Start => self.request(Some(DraftChange::Start)),
                    Form::Rename { id, name, .. } => {
                        // The draft edit replaces the whole presentation; only its name is editable.
                        let c = self.doc.as_ref().unwrap().categories.iter().find(|c| c.id == id).unwrap();
                        if c.presentation.name != name.text {
                            let presentation = DraftPresentation { name: name.text,
                                symbol: c.presentation.symbol.clone(), color: c.presentation.color.clone() };
                            self.submit(DraftEdit::EditCategory { id: id.clone(), presentation }, SelectAfter::Category(id));
                        }
                    }
                    Form::Category { parent_id, name, symbol, color } => {
                        let id = Uuid::new_v4();
                        let presentation = DraftPresentation { name: name.text, symbol, color: color.text };
                        self.submit(match parent_id {
                            Some(parent_id) => DraftEdit::AddSubcategory { id, parent_id, presentation },
                            None => DraftEdit::AddCategory { id, presentation },
                        }, SelectAfter::Category(id.to_string()));
                    }
                    Form::Move { entry, target } => {
                        let id = self.doc.as_ref().unwrap().categories[target].id.clone();
                        self.submit(
                            DraftEdit::MoveEntry {
                                entry_id: entry,
                                category_id: id,
                            },
                            SelectAfter::Entry(entry),
                        );
                    }
                    Form::Delete { id, .. } => self.submit(
                        DraftEdit::DeleteCategory { id },
                        SelectAfter::Category(UNCATEGORIZED.into()),
                    ),
                    Form::Discard { next, previous } => {
                        let reopen = self.stale && !matches!(next, Action::Back | Action::Close);
                        if next == Action::Close && self.is_snapshot() { self.discard_all(); }
                        else { self.discard(); }
                        (self.focus, self.focused_row, self.editing_field) = previous;
                        if reopen {
                            self.request(None);
                            if matches!(next, Action::DiscardText | Action::Open) { return; }
                        }
                        self.act(next);
                        return;
                    }
                }
                self.focus = 0;
                self.finish_root_action();
            }
        }
    }
    pub(super) fn paste(&mut self, value: &str) {
        if self.focus == 0
            && let Some(Form::Category { name, .. } | Form::Rename { name, .. }) = &mut self.form
        {
            self.message.clear();
            name.insert(value, 128, false);
            self.editing_field = true;
        }
        if self.focus == 3 && let Some(Form::Category { color, .. }) = &mut self.form {
            color.insert(value, 7, false);
            self.editing_field = true;
        }
        if self.form.is_none() && self.mode < 2 && self.focus == self.editor_focus()
            && !self.pending.as_ref().is_some_and(|p| p.writing) && !self.stale
            && let Some(editor) = &mut self.editor {
            self.editing_field = true;
            self.message = editor.replace_selection(value).err().unwrap_or_default().into();
        }
    }
    fn actions(&self) -> &'static [Action] {
        if self.inline() {
            &[Action::SaveText, Action::DiscardText, Action::Close]
        } else if self.editor.is_some() {
            &[Action::Timeline(false), Action::Timeline(true), Action::New, Action::Edit, Action::Delete, Action::SaveText, Action::DiscardText, Action::Back]
        } else if self.doc.is_some() {
            &[Action::Timeline(false), Action::Timeline(true), Action::New, Action::Edit, Action::Delete, Action::Back]
        } else if self.empty {
            &[Action::Start, Action::Back]
        } else {
            &[Action::Open, Action::Back]
        }
    }
    pub(super) fn key(&mut self, k: KeyEvent, clipboard: &mut Clipboard) {
        if self.pending.as_ref().is_some_and(|p| p.writing) { return; }
        if self.original_under_dialog && self.form.is_none() {
            if k.code == KeyCode::Esc {
                self.command = None;
                self.pending = None; // A read may finish, but can no longer open a form.
                self.message.clear();
                self.finish_root_action();
            }
            return;
        }
        if k.code == KeyCode::Esc {
            if self.modal() { self.act(Action::Cancel); }
            else if self.inline() && !self.paper_focused() && self.has_unsaved() { self.request_close(); }
            else { self.act(Action::Back); }
            return;
        }
        if self.form.is_some() {
            let decision = matches!(self.form, Some(Form::Start | Form::Discard { .. } | Form::Delete { .. }));
            if control(k) == Some('s') {
                if matches!(self.form, Some(Form::Discard { .. })) {
                    self.act(Action::SaveText);
                } else { self.act(Action::Save); }
                return;
            }
            if self.form_navigation(k) { return; }
            match k.code {
                KeyCode::Char('y' | 'Y') if decision => self.act(Action::Save),
                KeyCode::Char('n' | 'N') if decision => self.act(Action::Cancel),
                _ if self.focus == 0 => {
                    if let Some(Form::Category { name, .. } | Form::Rename { name, .. }) = &mut self.form {
                        self.editing_field = true;
                        self.message.clear();
                        if control(k) == Some('v') {
                            match clipboard.paste() {
                                Ok(text) => name.insert(&text, 128, false),
                                Err(error) => self.message = error,
                            }
                        } else { name.key(k, 128, false); }
                    }
                }
                _ if self.focus == 3 => {
                    if let Some(Form::Category { color, .. }) = &mut self.form {
                        self.editing_field = true;
                        color.key(k, 7, false);
                    }
                }
                _ => {}
            }
            return;
        }
        if k.modifiers == KeyModifiers::ALT && matches!(k.code, KeyCode::PageDown | KeyCode::PageUp) {
            self.scroll_legend(k.code == KeyCode::PageDown);
            return;
        }
        match (k.code, control(k)) {
            (KeyCode::F(2), _) => { self.act(Action::Open); return; }
            (KeyCode::F(n @ 5..=7), _) => { self.act(Action::View(usize::from(n - 5))); return; }
            (_, Some('s')) => {
                if self.pending.is_some() && self.dirty() { self.message = "Checking access. Save again when the check finishes.".into(); }
                else { self.act(Action::SaveText); }
                return;
            }
            (_, Some('d')) => { self.act(Action::DiscardText); return; }
            _ => {}
        }
        if self.is_focused(Action::Editor) && (self.editing_field || self.mode == 2) {
            if self.mode < 2 && !self.stale && let Some(editor) = &mut self.editor {
                self.message = editor.key(k, self.mode == 0, clipboard).err().unwrap_or_default();
            }
            if self.mode == 2 { self.scroll_metadata(k.code); }
            return;
        }
        match k.code {
            KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
                if self.focus == 0 && !self.rows.is_empty() =>
            {
                let row = match k.code {
                    KeyCode::Home => 0,
                    KeyCode::End => self.rows.len().saturating_sub(1),
                    KeyCode::PageUp => self.row_cursor().saturating_sub(self.slots.max(1)),
                    _ => self.row_cursor().saturating_add(self.slots.max(1)).min(self.rows.len().saturating_sub(1)),
                };
                self.focused_row = Some(row);
                self.reveal_row(row);
            }
            KeyCode::Char('n' | 'N') if self.focus == 0 || self.rows.is_empty() => self.act(Action::New),
            KeyCode::Char('e' | 'E' | 'm' | 'M') | KeyCode::Delete if self.focus == 0 && self.enabled(Action::Select(self.row_cursor())) => {
                self.act(Action::Select(self.row_cursor()));
                if !self.modal() { self.act(match k.code {
                    KeyCode::Delete => Action::Delete, KeyCode::Char('m' | 'M') => Action::Move, _ => Action::Edit,
                }); }
            }
            _ => {}
        }
    }
    pub(super) fn mouse(&mut self, m: MouseEvent) {
        self.set_pointer(Some((m.column, m.row)));
        if self.pending.as_ref().is_some_and(|p| p.writing) { return; }
        if self.original_under_dialog && self.form.is_none() { return; }
        if let Some(Form::Rename { name, name_hits, .. }) = &mut self.form
            && m.kind == MouseEventKind::Down(MouseButton::Left)
            && category_menu::point_name(name_hits, name, m) {
            self.act(Action::Name);
            return;
        }
        if self.form.is_none() && view::contains(self.chart, m.column, m.row)
            && matches!(m.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) {
            self.scroll_legend(m.kind == MouseEventKind::ScrollDown);
            return;
        }
        if !self.inline() && self.form.is_none() && self.editor.is_some() && self.mode == 2 && view::contains(self.metadata_area, m.column, m.row) {
            match m.kind {
                MouseEventKind::ScrollDown => self.scroll_metadata(KeyCode::Down),
                MouseEventKind::ScrollUp => self.scroll_metadata(KeyCode::Up),
                MouseEventKind::Down(MouseButton::Left) => self.focus = self.editor_focus(),
                _ => {}
            }
            return;
        }
        if !self.inline() && self.form.is_none() && self.mode < 2 && !self.stale
            && let Some(editor) = &mut self.editor && editor.mouse(m, self.mode == 0) {
            if matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) { self.focus = self.editor_focus(); self.editing_field = true; }
            return;
        }
        if let Some((_, a)) = self
            .hits
            .iter()
            .rev()
            .find(|(r, _)| view::contains(*r, m.column, m.row))
        {
            let a = *a;
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) if self.enabled(a) => self.activate_focus(a),
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    if matches!(a, Action::Select(_)) =>
                {
                    self.offset = if m.kind == MouseEventKind::ScrollUp { self.offset.saturating_sub(3) }
                        else { (self.offset + 3).min(self.rows.len().saturating_sub(self.slots)) };
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::*;

    fn render_dialog(w: &mut Working) {
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap()
            .draw(|f| w.dialog(f, &mut Scene::default())).unwrap();
    }

    fn public_entry(group: usize) -> Entry {
        Entry { group, tool: None, label: "Disclosed entry".into(), text: "original".into(),
            estimate: None, formatted: None, available: true, truncated: false, timestamp_ms: None }
    }

    fn visible_ids(w: &Working) -> Vec<&str> {
        let d = w.doc.as_ref().unwrap();
        w.rows.iter().filter_map(|row| match *row {
            RowKey::Category(i) => Some(d.categories[i].id.as_str()),
            RowKey::Entry(_) => None,
        }).collect()
    }

    #[test]
    fn empty_document_has_no_row_actions_but_can_create_a_category() {
        let mut w = Working::default();
        w.launch(Command::Browse, None, None, Some(&[]), 0);
        assert!(w.active && w.rows.is_empty());
        for action in [Action::Select(0), Action::Edit, Action::NewSubcategory, Action::Delete, Action::Move] {
            assert!(!w.enabled(action));
            w.act(action);
            assert!(!w.modal());
        }
        assert!(!w.is_focused(Action::Select(0)));
        w.category_command(Command::Edit, "user");
        assert!(!w.modal());

        w.point_focus(Action::New);
        w.key(KeyEvent::from(KeyCode::Char('n')), &mut Clipboard::Memory(String::new()));
        w.paste("Review");
        w.act(Action::Save);
        let category = w.category().unwrap();
        assert_eq!(category.presentation.name, "Review");
        assert!(user_created_category(&category.id));
        assert_eq!(visible_ids(&w), [category.id.as_str()]);
    }

    #[test]
    fn private_draft_shows_disclosed_labels_and_empty_custom_children_without_source_text() {
        let id = Uuid::new_v4();
        let custom = Uuid::new_v4().to_string();
        let category = |id: &str, parent: Option<&str>| DraftCategory {
            id: id.into(), parent_id: parent.map(str::to_owned),
            presentation: DraftPresentation { name: id.into(), symbol: "◇".into(), color: "#abcdef".into() },
        };
        let draft = ContextDraft {
            id, project_id: id, task_id: id, owner: ContextOwner::Managed { agent_id: id }, revision: 1,
            source: DraftSource { basis: herdr_trackr::inspection::ContextBasis::ActiveRuntime,
                session_id: "test".into(), attempt: None, sampled_at_ms: None },
            categories: vec![category("user", None), category("assistant", None), category("tool_calls", None),
                category(UNCATEGORIZED, None), category(&custom, Some("tool_calls"))],
            entries: vec![DraftEntry { id, category_id: "user".into(), source_category_id: "user".into(),
                source_label: "User message".into(), source_timestamp_ms: None, markdown: None }],
        };
        let mut w = Working { active: true, doc: Some(draft.into()), ..Working::default() };
        w.rebuild_rows();
        assert_eq!(visible_ids(&w), ["user", "tool_calls", custom.as_str()]);
        assert!(w.rows.contains(&RowKey::Entry(0)));
        assert!(w.find_draft_text(&w.find_draft().unwrap().1[0]).is_none());
        w.command = Some((Command::Edit, Some("assistant".into())));
        w.run_private_command();
        assert!(!w.modal());
        let row = w.rows.iter().position(|r| *r == RowKey::Entry(0)).unwrap();
        w.act(Action::Select(row));
        w.act(Action::Editor);
        w.paste("private edit");
        assert!(!w.can_save_all() && !w.can_discard_all());
        assert!(!w.leave_inline() && w.modal());
        w.act(Action::Cancel);
        assert_eq!(w.find_draft_text(w.entry().unwrap()), Some("private edit"));
        assert_eq!(w.paper_text(0, "confirmed"), "confirmed");
    }

    #[test]
    fn moving_the_last_entry_hides_its_source_but_preserves_visible_descendants() {
        let mut w = Working::default();
        let entries = [Entry { available: false, ..public_entry(5) }];
        w.launch(Command::Browse, Some("user"), None, Some(&entries), 0);
        assert_eq!(visible_ids(&w), ["user"]);
        assert!(w.doc.as_ref().unwrap().entries[0].markdown.is_none());

        let move_to = |w: &mut Working, id: &str| {
            let row = w.rows.iter().position(|r| *r == RowKey::Entry(0)).unwrap();
            w.act(Action::Select(row));
            w.act(Action::Move);
            let d = w.doc.as_ref().unwrap();
            let destination = d.categories.iter().position(|c| c.id == id).unwrap();
            let count = d.categories.len();
            for _ in 0..count {
                if matches!(w.form, Some(Form::Move { target, .. }) if target == destination) {
                    w.act(Action::Save);
                    return;
                }
                w.act(Action::Next);
            }
            panic!("hidden destination {id} was not available");
        };
        move_to(&mut w, UNCATEGORIZED);
        assert_eq!(visible_ids(&w), [UNCATEGORIZED]);
        w.category_command(Command::NewSubcategory, UNCATEGORIZED);
        w.paste("Child");
        w.act(Action::Save);
        let child = w.category().unwrap().id.clone();
        move_to(&mut w, "custom"); // The built-in Custom Tools group has a slug, not a user-created UUID.
        assert_eq!(visible_ids(&w), ["custom", UNCATEGORIZED, child.as_str()]);
        w.act(Action::Timeline(true));
        assert!(visible_ids(&w).is_empty());
        let d = w.doc.as_ref().unwrap();
        let searchable: Vec<_> = d.categories.iter().enumerate().filter(|(i, _)| w.visible_draft_category(*i))
            .map(|(_, c)| c.id.as_str()).collect();
        assert_eq!(searchable, ["custom", UNCATEGORIZED, child.as_str()]);
        w.act(Action::Timeline(false));
        w.category_command(Command::Delete, &child);
        w.act(Action::Save);
        assert_eq!(visible_ids(&w), ["custom"]);
        assert!(w.doc.as_ref().unwrap().entries[0].markdown.is_none());
    }

    #[test]
    fn subcategory_color_controls_render_edit_and_keep_the_selected_parent() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut w = Working::default();
        let mut clipboard = Clipboard::Memory(String::new());
        w.launch(Command::NewSubcategory, Some("user"), None, Some(&[public_entry(5)]), 0);
        render_dialog(&mut w);
        w.paste("Review");
        let tab = KeyEvent::from(KeyCode::Tab);
        w.key(tab, &mut clipboard);
        assert!(w.is_focused(Action::Choose));
        let symbol = match &w.form { Some(Form::Category { symbol, .. }) => symbol.clone(), _ => unreachable!() };
        w.key(KeyEvent::from(KeyCode::Right), &mut clipboard);
        assert!(w.is_focused(Action::ColorFocus));
        assert!(matches!(&w.form, Some(Form::Category { symbol: value, .. }) if *value == symbol));
        w.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT), &mut clipboard);
        assert!(w.is_focused(Action::ColorFocus));
        w.key(KeyEvent::from(KeyCode::Right), &mut clipboard);
        assert!(w.is_focused(Action::Hex));
        let select_all = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        w.key(select_all, &mut clipboard);
        w.paste("invalid");
        let enter = KeyEvent::from(KeyCode::Enter);
        w.key(enter, &mut clipboard);
        assert!(w.modal() && w.focus == 3 && w.message.contains("#RRGGBB"));
        w.key(select_all, &mut clipboard);
        w.paste("#2A4c6E");
        let expected_symbol = symbol;
        for width in [26, 42, 56, 80] {
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            terminal.draw(|f| w.dialog(f, &mut Scene::default())).unwrap();
            let hit = |action| w.hits.iter().find(|(_, a)| *a == action).unwrap().0;
            let hex = hit(Action::Hex);
            let swatch = hit(Action::ColorFocus);
            let symbol = hit(Action::Choose);
            assert_eq!(swatch.y == symbol.y, width >= 56);
            for (a, b) in [(Action::Previous, Action::Palette(false)), (Action::Choose, Action::ColorFocus),
                (Action::Next, Action::Palette(true))] {
                assert_eq!((hit(a).width, hit(a).height), (hit(b).width, hit(b).height));
            }
            assert_eq!(hit(Action::Previous).right(), symbol.x);
            assert_eq!(symbol.right(), hit(Action::Next).x);
            assert!(swatch.right() <= hex.x);
            let buffer = terminal.backend().buffer();
            let middle = |r: Rect| (r.x + r.width / 2, r.y + r.height / 2);
            let caption_x = |button: Rect, caption: &str| {
                let (_, y) = middle(button);
                (0..button.x).find(|&x| caption.chars().enumerate().all(|(i, ch)| {
                    buffer[(x + i as u16, y)].symbol().chars().eq([ch])
                })).unwrap()
            };
            let prev = hit(Action::Previous);
            let palette = hit(Action::Palette(false));
            let color_x = caption_x(palette, "Color:");
            let symbol_x = caption_x(prev, "Symbol:");
            assert_eq!(prev.x - (symbol_x + 7), palette.x - (color_x + 6));
            if symbol.y == swatch.y {
                assert_eq!(color_x - hit(Action::Next).right(), 3);
            }
            assert_eq!(buffer[middle(symbol)].symbol(), expected_symbol.as_str());
            let sample = &buffer[middle(swatch)];
            assert_eq!((sample.symbol(), sample.fg), ("■", Color::Rgb(42, 76, 110)));
            w.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: hex.x,
                row: hex.y, modifiers: KeyModifiers::NONE });
            assert_eq!(w.focus, 3);
        }
        w.key(enter, &mut clipboard);
        let id = w.take_snapshot_selection().unwrap();
        let c = w.snapshot_layout().unwrap().0.iter().find(|c| c.id == id).unwrap();
        assert_eq!(c.parent_id.as_deref(), Some("user"));
        assert_eq!(c.presentation.color, "#2A4c6E");

        w.launch(Command::Edit, Some(&id), None, Some(&[]), 0);
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| w.dialog(f, &mut Scene::default())).unwrap();
        let frame: String = term.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
        assert!(frame.contains("Rename Subcategory") && !frame.contains("Symbol:") && !frame.contains("Color:"));
        let name = w.hits.iter().find(|(_, a)| *a == Action::Name).unwrap().0;
        w.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: name.x + 3,
            row: name.y + 1, modifiers: KeyModifiers::NONE });
        w.paste("vised ");
        w.key(tab, &mut clipboard);
        assert!(w.is_focused(Action::Save));
        w.key(enter, &mut clipboard);
        assert_eq!(w.take_snapshot_selection().as_deref(), Some(id.as_str()));
        let c = w.snapshot_layout().unwrap().0.iter().find(|c| c.id == id).unwrap();
        assert_eq!(c.parent_id.as_deref(), Some("user"));
        assert_eq!(c.presentation.name, "Revised view");
        assert_eq!(c.presentation.symbol, expected_symbol);
        assert_eq!(c.presentation.color, "#2A4c6E");
    }

    #[test]
    fn new_subcategory_uses_the_root_without_reparenting_existing_rows() {
        let mut w = Working::default();
        let add = |w: &mut Working, target: &str, name: &str| {
            w.launch(Command::NewSubcategory, Some(target), None, Some(&[public_entry(5)]), 0);
            w.paste(name);
            w.act(Action::Save);
            w.take_snapshot_selection().unwrap()
        };
        let first = add(&mut w, "user", "First");
        let second = add(&mut w, &first, "Second");
        assert_eq!(w.snapshot_layout().unwrap().0.iter().find(|c| c.id == second).unwrap().parent_id.as_deref(), Some("user"));
        // An older working copy may already contain multiple levels.
        w.doc.as_mut().unwrap().categories.iter_mut().find(|c| c.id == second).unwrap().parent_id = Some(first.clone());
        let third = add(&mut w, &second, "Third");
        let categories = w.snapshot_layout().unwrap().0;
        let parent = |id: &str| categories.iter().find(|c| c.id == id).unwrap().parent_id.as_deref();
        assert_eq!(parent(&first), Some("user"));
        assert_eq!(parent(&second), Some(first.as_str()));
        assert_eq!(parent(&third), Some("user"));
    }

    #[test]
    fn graphical_category_form_shares_the_pencil_column() {
        use ratatui::{Terminal, backend::TestBackend};
        for command in [Command::New, Command::NewSubcategory] {
            let mut w = Working::default();
            w.launch(command, Some("user"), None, Some(&[public_entry(5)]), 0);
            for width in [42, 80] {
                let mut term = Terminal::new(TestBackend::new(width, 24)).unwrap();
                let mut scene = Scene::default();
                scene.enabled = true;
                term.draw(|f| w.dialog(f, &mut scene)).unwrap();
                let pencil = scene.icons.iter().find(|i| i.kind == IconKind::Edit).unwrap().rect;
                let column = pencil.x + pencil.width / 2;
                let symbol = w.hits.iter().find(|(_, a)| *a == Action::Choose).unwrap().0;
                assert_eq!(term.backend().buffer()[(column, symbol.y + symbol.height / 2)].symbol(), "S");
                let name = w.hits.iter().find(|(_, a)| *a == Action::Name).unwrap().0;
                assert_eq!(term.backend().buffer()[(column, name.y + name.height / 2)].symbol(), "N");
                assert_eq!(w.hits.iter().find(|(_, a)| *a == Action::Save).unwrap().0.x, column);
            }
        }
    }

    #[test]
    fn snapshot_category_controls_commit_to_root_by_id() {
        let entries = [public_entry(5), public_entry(0)];
        let mut w = Working::default();
        let mut clipboard = Clipboard::Memory(String::new());
        let enter = KeyEvent::from(KeyCode::Enter);
        w.launch(Command::New, None, None, Some(&entries), 1);
        render_dialog(&mut w);
        w.key(enter, &mut clipboard);
        assert!(w.modal() && w.original_under_dialog()); // Invalid name stays over the inspector.
        assert!(w.snapshot_layout().is_none());
        w.paste("Review");
        w.key(enter, &mut clipboard);
        let id = w.take_snapshot_selection().unwrap();
        assert!(!w.active && !w.modal());
        assert_eq!(w.snapshot_layout().unwrap().0.last().unwrap().id, id);
        w.launch(Command::Write, Some("user"), Some(0), Some(&entries), 1);
        assert!(w.inline() && w.leave_inline());
        w.launch(Command::Move, Some("user"), Some(0), Some(&entries), 1);
        assert!(w.original_under_dialog());
        w.key(KeyEvent::from(KeyCode::Esc), &mut clipboard);
        assert!(!w.active && w.take_snapshot_selection().is_none());
        assert_eq!(w.snapshot_layout().unwrap().1[0].category_id, "user");
        w.launch(Command::Write, Some(&id), None, Some(&entries), 1);
        assert!(!w.active && w.take_root_notice().unwrap().contains("available snapshot entry"));

        // Deleting an earlier category shifts the custom category's row, not its identity.
        w.launch(Command::Delete, Some("system"), None, Some(&entries), 1);
        w.key(KeyEvent::from(KeyCode::Char('y')), &mut clipboard);
        assert_eq!(w.take_snapshot_selection().as_deref(), Some(UNCATEGORIZED));
        w.launch(Command::Edit, Some(&id), None, Some(&entries), 1);
        render_dialog(&mut w);
        assert!(matches!(&w.form, Some(Form::Rename { id: selected, .. }) if selected == &id));
        w.key(KeyEvent::from(KeyCode::End), &mut clipboard);
        w.paste(" notes");
        w.key(enter, &mut clipboard);
        assert_eq!(w.snapshot_layout().unwrap().0.last().unwrap().presentation.name, "Review notes");
        assert_eq!(w.take_snapshot_selection().as_ref(), Some(&id));
        assert!(!w.active);

        w.launch(Command::Move, Some("user"), Some(0), Some(&entries), 1);
        render_dialog(&mut w);
        let cats = w.snapshot_layout().unwrap().0;
        let from = cats.iter().position(|c| c.id == "user").unwrap();
        for _ in from..cats.len() - 1 { w.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT), &mut clipboard); }
        w.key(enter, &mut clipboard); // The selector center is not Save.
        assert!(w.modal());
        w.key(KeyEvent::from(KeyCode::Tab), &mut clipboard);
        assert!(w.is_focused(Action::Save));
        w.key(enter, &mut clipboard);
        assert!(!w.active);
        assert_eq!(w.take_snapshot_selection().as_ref(), Some(&id));
        assert_eq!(w.snapshot_layout().unwrap().1[0].category_id, id);

        w.launch(Command::Delete, Some(&id), None, Some(&entries), 1);
        render_dialog(&mut w);
        w.key(enter, &mut clipboard); // Cancel is the default destructive-dialog action.
        assert!(!w.active && w.take_snapshot_selection().is_none());
        assert_eq!(w.snapshot_layout().unwrap().1[0].category_id, id);
        w.launch(Command::Delete, Some(&id), None, Some(&entries), 1);
        w.key(KeyEvent::from(KeyCode::Char('y')), &mut clipboard);
        assert!(!w.active);
        assert_eq!(w.take_snapshot_selection().as_deref(), Some(UNCATEGORIZED));
        let (categories, saved) = w.snapshot_layout().unwrap();
        assert!(!categories.iter().any(|c| c.id == id));
        assert_eq!(saved[0].category_id, UNCATEGORIZED);
        assert_eq!(saved[0].markdown.as_deref(), Some("original"));
        assert_eq!(saved[0].source_category_id, "user");

        w.launch(Command::Edit, Some(&id), None, Some(&entries), 1);
        assert!(!w.active && w.take_root_notice().unwrap().contains("does not exist"));
        w.launch(Command::Browse, Some("user"), None, Some(&entries), 1);
        w.act(Action::New);
        w.paste("Explicit working surface");
        w.act(Action::Save);
        assert!(w.active && !w.original_under_dialog() && !w.modal());
        assert!(w.take_snapshot_selection().is_none());
    }

    #[test]
    fn private_category_open_requires_consent_before_start_and_never_projects() {
        let (tx, reply) = std::sync::mpsc::channel();
        let mut w = Working { active: true, original_under_dialog: true,
            command: Some((Command::New, None)),
            pending: Some(Pending { reply, saving_text: false, writing: false }), ..Working::default() };
        tx.send(Ok(None)).unwrap();
        w.poll();
        assert!(w.original_under_dialog() && matches!(w.form, Some(Form::Start)));
        render_dialog(&mut w);
        w.key(KeyEvent::from(KeyCode::Enter), &mut Clipboard::Memory(String::new()));
        assert!(!w.active && w.command.is_none() && w.snapshot_layout().is_none());

        let id = Uuid::nil();
        let owner = ContextOwner::Managed { agent_id: id };
        let (tx, reply) = std::sync::mpsc::channel();
        w.active = true;
        w.original_under_dialog = true;
        w.scope = Some(Scope { origin: String::new(), file: PathBuf::new(), project: id, task: id,
            owner: owner.clone(), state: herdr_trackr::types::ExecutionState::Running, attempt: None, native_session: None });
        w.pending = Some(Pending { reply, saving_text: false, writing: true });
        tx.send(Ok(Some(ContextDraft { id, project_id: id, task_id: id, owner, revision: 2,
            source: DraftSource { basis: herdr_trackr::inspection::ContextBasis::ActiveRuntime,
                session_id: "synthetic".into(), attempt: None, sampled_at_ms: None },
            categories: Vec::new(), entries: Vec::new() }))).unwrap();
        w.poll();
        assert!(!w.active && w.doc.is_none() && w.take_snapshot_selection().is_none());
        assert!(w.take_root_notice().unwrap().contains("Confirmed context is unchanged"));
    }

    #[test]
    fn parked_snapshot_edits_follow_entries_across_moves_and_save_independently() {
        let entries = [public_entry(5), public_entry(6)];
        let mut w = Working::default();
        w.launch(Command::Write, Some("user"), Some(0), Some(&entries), 1);
        w.paste("-one");
        w.paper_input().unwrap().place_text_position(5, Some(1));
        let pose = w.paper_pose();
        assert!(w.leave_inline() && !w.modal());
        w.launch(Command::Write, Some("assistant"), Some(1), Some(&entries), 1);
        w.paste("-two");
        assert!(w.leave_inline());
        w.launch(Command::Move, Some("user"), Some(0), Some(&entries), 1);
        w.act(Action::Next);
        w.act(Action::Save);
        assert_eq!(w.snapshot_layout().unwrap().1[0].category_id, "assistant");
        assert_eq!(w.paper_text(0, ""), "original-one");
        assert_eq!(w.paper_text(1, ""), "original-two");
        w.resume_snapshot(0, 0);
        assert_eq!(w.paper_pose(), pose);
        assert!(w.can_save_text() && !w.paper_focused());
        w.paste("ignored while blurred");
        w.save_text();
        assert_eq!(w.snapshot_layout().unwrap().1[0].markdown.as_deref(), Some("original-one"));
        assert_eq!(w.snapshot_layout().unwrap().1[1].markdown.as_deref(), Some("original"));
        assert!(w.has_unsaved() && w.leave_inline());
        w.resume_snapshot(1, 1);
        w.discard_text();
        assert!(w.modal());
        w.act(Action::Save);
        assert_eq!(w.paper_text(1, ""), "original");
        assert_eq!(w.paper_text(0, ""), "original-one");
        assert!(!w.has_unsaved());
        assert!(entries.iter().all(|e| e.text == "original"));
    }

    #[test]
    fn snapshot_bulk_actions_cover_parked_and_active_edits_without_replacing_the_task() {
        let entries = [public_entry(5), public_entry(6)];
        let mut w = Working::default();
        w.launch(Command::Write, Some("user"), Some(0), Some(&entries), 1);
        w.paste("-one");
        assert!(w.leave_inline());
        w.launch(Command::Write, Some("assistant"), Some(1), Some(&entries), 1);
        w.paste("-two");
        assert!(w.can_save_all() && w.can_discard_all());
        w.save_all();
        assert!(!w.can_save_all() && !w.can_discard_all());
        w.paste("!");
        assert!(w.leave_inline());
        w.launch(Command::Write, Some("user"), Some(0), Some(&entries), 1);
        w.paste("?");
        w.discard_all();
        assert!(!w.has_unsaved());
        assert_eq!(w.paper_text(0, ""), "original-one");
        assert_eq!(w.paper_text(1, ""), "original-two");
        assert!(entries.iter().all(|e| e.text == "original"));
    }

    #[test]
    fn closing_with_only_parked_edits_can_cancel_then_resolve_the_whole_snapshot() {
        let entries = [public_entry(5), public_entry(6)];
        for (decision, suffix) in [(Action::SaveText, "!"), (Action::Save, "")] {
            let mut w = Working::default();
            for (i, category) in ["user", "assistant"].into_iter().enumerate() {
                w.launch(Command::Write, Some(category), Some(i), Some(&entries), 1);
                w.paste("!");
                assert!(w.leave_inline());
            }
            w.request_close();
            assert!(w.modal() && w.enabled(Action::SaveText));
            w.act(Action::Cancel);
            assert!(!w.active && w.has_unsaved() && !w.take_close());
            w.request_close();
            w.act(decision);
            assert!(w.take_close() && !w.active && !w.has_unsaved());
            for i in 0..2 { assert_eq!(w.paper_text(i, ""), format!("original{suffix}")); }
        }
    }

    #[test]
    fn invalid_parked_text_cannot_partially_save_or_close_the_snapshot() {
        let entries = [public_entry(5), Entry { text: "invalid\x1b".into(), ..public_entry(6) }];
        let mut w = Working::default();
        for (i, category) in ["user", "assistant"].into_iter().enumerate() {
            w.launch(Command::Write, Some(category), Some(i), Some(&entries), 1);
            w.paste("!");
            assert!(w.leave_inline());
        }
        w.request_close();
        w.act(Action::SaveText);
        assert!(w.modal() && !w.take_close());
        assert_eq!(w.paper_text(0, ""), "original!");
        assert_eq!(w.paper_text(1, ""), "invalid\x1b!");
        w.act(Action::Cancel);
        w.discard_all();
        assert_eq!(w.paper_text(0, ""), "original");
        assert_eq!(w.paper_text(1, ""), "invalid\x1b");
    }

    #[test]
    fn closing_an_inline_edit_waits_for_save_or_discard() {
        let entry = Entry {
            group: 5, tool: None, label: "Task request".into(), text: "original".into(),
            estimate: None, formatted: None, available: true, truncated: false, timestamp_ms: None,
        };
        for (decision, expected) in [(Action::SaveText, "changed"), (Action::Save, "original")] {
            let mut working = Working::default();
            working.launch(Command::Write, Some("user"), Some(0), Some(std::slice::from_ref(&entry)), 1);
            working.editor.as_mut().unwrap().input.text = "changed".into();
            working.act(Action::Close);
            assert!(working.modal() && !working.take_close());
            working.act(Action::Cancel);
            assert!(working.inline() && working.dirty());
            working.act(Action::Close);
            working.act(decision);
            assert!(working.take_close() && !working.active);
            assert_eq!(working.doc.as_ref().unwrap().entries[0].markdown.as_deref(), Some(expected));
        }
    }

    #[test]
    fn working_tree_wheel_leaves_the_draft_and_cancel_restores_editor_focus() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        v.task_id = Some(Uuid::nil());
        for n in 0..40 {
            v.entries.push(Entry { group: 5, tool: None, label: format!("Entry {n}").into(),
                text: "original".into(), formatted: None, estimate: None, available: true,
                truncated: false, timestamp_ms: None });
        }
        v.rebuild();
        v.open_work(Command::Browse);
        let row = v.working.rows.iter().position(|r| *r == RowKey::Entry(0)).unwrap();
        v.working.act(Action::Select(row));
        v.working.act(Action::Editor);
        let mut c = Clipboard::Memory(String::new());
        v.paste("-draft");
        let mut tty = Terminal::new(TestBackend::new(100, 26)).unwrap();
        let draw = |tty: &mut Terminal<TestBackend>, v: &mut Inspector| {
            tty.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        };
        let mouse = |kind, rect: Rect| MouseEvent { kind, column: rect.x, row: rect.y, modifiers: KeyModifiers::NONE };
        draw(&mut tty, &mut v);
        let rendered = |v: &Inspector| v.working.targets().find_map(|(rect, action)|
            matches!(action, Action::Select(i) if i != row).then_some(rect)).unwrap();
        let original_offset = v.working.offset;
        let target = rendered(&v);
        v.mouse(mouse(MouseEventKind::ScrollDown, target), &mut c);
        draw(&mut tty, &mut v);
        assert!(v.working.offset > original_offset && v.working.row == row && !v.working.modal());
        assert!(v.working.dirty() && v.working.is_focused(Action::Editor));
        let target = rendered(&v);
        v.mouse(mouse(MouseEventKind::Down(MouseButton::Left), target), &mut c);
        assert!(v.working.modal());
        v.key(KeyEvent::from(KeyCode::Esc), &mut c);
        v.key(KeyEvent::from(KeyCode::Char('!')), &mut c);
        v.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut c);
        assert_eq!(v.working.entry().unwrap().markdown.as_deref(), Some("original-draft!"));
        assert_eq!(v.entries[0].text, "original");
    }

    #[test]
    fn deleting_an_earlier_working_category_keeps_the_reader_on_its_exact_category() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        v.task_id = Some(Uuid::nil());
        v.entries.extend([public_entry(0), public_entry(7), public_entry(8)]);
        v.rebuild();
        v.row = v.rows.iter().position(|&n| n == Node::Category(7)).unwrap();
        v.focus_row = v.rows.iter().position(|&n| n == Node::Category(8));
        v.scroll = 3;
        v.open_work(Command::Browse);
        v.working.category_command(Command::Delete, "system");
        assert!(v.working.modal());
        v.working.act(Action::Save);
        v.sync_grouping();
        assert_eq!(v.grouping.id(v.selected().unwrap().0), "reasoning");
        let Node::Category(focused) = v.rows[v.focus_row.unwrap()] else { panic!("category focus lost") };
        assert_eq!(v.grouping.id(focused), "tool_calls");
        assert_eq!(v.scroll, 3);
    }
}
