//! The editor targets the context-clicked tab, not necessarily the active board.
use super::{App, MenuHover, ProjectAction, Target, Work, input::Input, network::Failure, scrollbar::Rail, view};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use herdr_trackr::types::{MAX_PROJECT_GOALS_CHARS, ProjectGoals, UpdateProjectGoals};
use ratatui::layout::Position;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Editor {
    pub input: Input,
    pub completion: super::completion::Panel,
    revision: Option<u64>,
    decision_revision: Option<u64>,
    rewrite_original: Option<String>,
    pub saving: bool,
    blocked: bool,
    pub status: String,
    pub first_row: usize,
    pub follow_cursor: bool,
    pub rail: Rail,
    dragging: bool,
}

/// Insert plain text verbatim, or leave the whole selection intact on overflow.
pub(super) fn insert_goals(input: &mut Input, text: &str) -> Result<(), &'static str> {
    if text.is_empty() { return Ok(()); }
    let (start, end) = input.selection().unwrap_or((input.cursor, input.cursor));
    let capacity = MAX_PROJECT_GOALS_CHARS.saturating_sub(input.text.chars().count() - (end - start));
    if text.chars().nth(capacity).is_some() {
        return Err("Workspace goals can have up to 10000 characters. Nothing was inserted.");
    }
    input.replace_exact(start, end, text);
    Ok(())
}

impl Editor {
    pub fn editable(&self) -> bool { self.revision.is_some() && !self.saving }
    pub fn can_save(&self) -> bool {
        self.editable() && !self.completion.goals_locked && !self.blocked && self.rewrite_original.as_ref().is_none_or(|original| {
            !self.input.text.trim().is_empty() && self.input.text.trim() != original.trim()
        })
    }

    pub fn reset_pointer(&mut self) {
        self.dragging = false;
        self.rail = Rail::default();
    }

    pub fn insert(&mut self, text: &str) {
        if !self.editable() || self.completion.goals_locked || text.is_empty() { return; }
        if let Err(error) = insert_goals(&mut self.input, text) {
            self.status = error.into();
            return;
        }
        if !self.blocked { self.status.clear(); }
        self.follow_cursor = true;
    }
}

impl App {
    pub(super) fn begin_project_goals(&mut self, id: Uuid) {
        if self.busy || self.provisional_project(id) || !self.projects.iter().any(|p| p.id == id) { return; }
        let session = Uuid::new_v4();
        self.project_action = Some(ProjectAction::Goals { id, session });
        self.project_goals = Editor { status: "Loading workspace goals…".into(), ..Editor::default() };
        self.menu_focus = 0;
        self.set_menu_hover(None);
        if self.work.send(Work::ReadProjectGoals(id, session)).is_err() {
            self.project_goals.status = "Could not load goals. The API worker stopped. Restart the dashboard.".into();
        }
    }

    pub(super) fn apply_goals_choice(&mut self) {
        let Some((id, revision, autofill)) = self.interventions.take_goals_choice() else { return; };
        if self.project_id != Some(id) || self.busy || self.provisional_project(id) { return; }
        if autofill {
            let session = Uuid::new_v4();
            self.project_action = Some(ProjectAction::Goals { id, session });
            self.project_goals = Editor { revision: Some(revision), decision_revision: Some(revision), ..Editor::default() };
            self.menu_focus = 0;
            self.set_menu_hover(None);
            self.save_project_goals(id, session);
        } else {
            self.begin_project_goals(id);
            self.project_goals.decision_revision = Some(revision);
        }
    }

    fn close_project_goals(&mut self) {
        self.project_action = None;
        self.project_goals = Editor::default();
        self.set_menu_hover(None);
    }

    fn save_project_goals(&mut self, id: Uuid, session: Uuid) {
        if self.project_action != Some(ProjectAction::Goals { id, session }) || !self.project_goals.can_save() { return; }
        let Some(expected_revision) = self.project_goals.revision else { return; };
        if !self.projects.iter().any(|project| project.id == id) {
            self.project_goals.blocked = true;
            self.project_goals.status = "This workspace is no longer available. Copy your draft before closing.".into();
            return;
        }
        let request = UpdateProjectGoals { expected_revision, goals: self.project_goals.input.text.clone() };
        if self.work.send(Work::SaveProjectGoals(id, session, request)).is_err() {
            self.project_goals.blocked = true;
            self.project_goals.status = "Goals not saved. The API worker stopped. Copy your draft before restarting the dashboard.".into();
            return;
        }
        self.project_goals.saving = true;
        self.project_goals.status = "Saving workspace goals…".into();
    }

    pub(super) fn receive_project_goals(&mut self, id: Uuid, session: Uuid, result: Result<ProjectGoals, Failure>) {
        // Canceled reads and late responses from previous openings cannot unlock or
        // replace any later editor, including a new opening for the same project.
        if self.project_action != Some(ProjectAction::Goals { id, session }) { return; }
        let editor = &mut self.project_goals;
        let saving = std::mem::take(&mut editor.saving);
        match result {
            Ok(goals) if saving && goals.goals == editor.input.text
                && editor.revision.is_some_and(|base| goals.revision >= base)
                && editor.decision_revision.is_none_or(|base| goals.revision > base) => {
                if self.project_id == Some(id) {
                    self.interventions.goals_saved(id, goals.revision);
                }
                self.close_project_goals();
                self.message = "Workspace goals saved.".into();
            }
            Ok(_) if saving => {
                editor.blocked = true;
                editor.status = "Save not confirmed. Copy your draft, then cancel and reopen to check the current goals.".into();
            }
            Ok(goals) => {
                if editor.decision_revision.is_some_and(|expected| expected != goals.revision) {
                    editor.status = "These goals have changed. Cancel to review the current decision.".into();
                    self.menu_focus = 2;
                    return;
                }
                if editor.decision_revision.is_some() {
                    editor.rewrite_original = Some(goals.goals.clone());
                }
                editor.input = Input::new(goals.goals);
                editor.input.place_text_position(0, None);
                editor.revision = Some(goals.revision);
                editor.status.clear();
                editor.follow_cursor = true;
                self.menu_focus = 0;
            }
            Err(error) if saving => {
                // In particular, never rebase a stale draft by quietly adopting a new revision.
                editor.blocked = true;
                let outcome = if error.uncertain { "Save not confirmed." } else { "Goals not saved." };
                editor.status = format!("{outcome} {} Your draft is still here. Copy it before reopening to check the saved goals.", error.message);
            }
            Err(error) => {
                editor.status = format!("Could not load goals: {} Cancel and reopen to retry.", error.message);
                self.menu_focus = 2;
            }
        }
    }

    pub(super) fn project_goals_key(&mut self, id: Uuid, session: Uuid, key: KeyEvent) {
        let editor = &mut self.project_goals;
        if editor.saving { return; }
        if editor.completion.key(key, id, session, &self.work, &mut self.clipboard) { return; }
        if key.code == KeyCode::Esc { self.close_project_goals(); return; }
        if key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('s' | 'S')) {
            self.save_project_goals(id, session);
            return;
        }
        let stops = self.geometry.hits.iter().filter_map(|hit| Some((match hit.target {
            Target::ProjectGoalsInput { .. } => 0, Target::ProjectGoalsSave => 1,
            Target::ProjectCancel => 2, _ => return None,
        }, hit.rect))).filter(|(_, rect)| !rect.is_empty());
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            let backward = key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
            let next = if backward {
                stops.clone().filter(|(i, _)| *i < self.menu_focus).last().or_else(|| stops.clone().last())
            } else {
                stops.clone().find(|(i, _)| *i > self.menu_focus).or_else(|| stops.clone().next())
            };
            if let Some((i, _)) = next {
                self.menu_focus = i;
                if i == 0 { editor.follow_cursor = true; }
            }
            return;
        }
        if self.menu_focus != 0 {
            if key.code == KeyCode::Enter {
                match view::dialog_destination(stops, self.menu_focus, key.code) {
                    Some(1) => self.save_project_goals(id, session),
                    Some(2) => self.close_project_goals(),
                    _ => {}
                }
            } else if key.modifiers.is_empty()
                && let Some(i) = view::dialog_destination(stops, self.menu_focus, key.code) {
                self.menu_focus = i;
                if i == 0 { editor.follow_cursor = true; }
            }
            return;
        }
        if !editor.editable() { return; }
        let input = &mut editor.input;
        match key.code {
            KeyCode::Char('v' | 'V') if key.modifiers == KeyModifiers::CONTROL => match self.clipboard.paste() {
                Ok(text) => editor.insert(&text), Err(error) => editor.status = error,
            },
            KeyCode::Char(c @ ('c' | 'C' | 'x' | 'X')) if key.modifiers == KeyModifiers::CONTROL => {
                if let Some(selected) = input.selected_text() {
                    match self.clipboard.copy(&selected) {
                        Ok(_) if c.eq_ignore_ascii_case(&'x') && !editor.completion.goals_locked => { input.delete_selection(); editor.follow_cursor = true; }
                        Err(error) => editor.status = error,
                        _ => {}
                    }
                }
            }
            KeyCode::Up | KeyCode::Down if !key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SUPER) => {
                editor.follow_cursor = true;
                let width = self.geometry.hits.iter().find(|h| matches!(h.target, Target::ProjectGoalsInput { .. }))
                    .map_or(1, |h| usize::from(h.content.width.max(1)));
                if !input.move_vertical_selecting(key.code == KeyCode::Down, width, key.modifiers.contains(KeyModifiers::SHIFT))
                    && key.modifiers.is_empty() && let Some(i) = view::dialog_destination(stops, 0, key.code) {
                    self.menu_focus = i;
                }
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                let Some(hit) = self.geometry.hits.iter().find(|h| matches!(h.target, Target::ProjectGoalsInput { .. })) else { return; };
                let lines = input.lines(usize::from(hit.content.width));
                let (row, column) = input.cursor_position(&lines);
                let page = usize::from(hit.content.height.saturating_sub(1).max(1));
                let down = key.code == KeyCode::PageDown;
                let to = if down { (row + page).min(lines.len() - 1) } else { row.saturating_sub(page) };
                let selecting = key.modifiers.contains(KeyModifiers::SHIFT);
                if selecting && input.selection().is_none() { input.begin_selection(); }
                input.place_cursor_selecting(&lines, to, column, selecting);
                editor.first_row = if down { editor.first_row.saturating_add(page) } else { editor.first_row.saturating_sub(page) };
                editor.follow_cursor = true;
            }
            KeyCode::Delete | KeyCode::Backspace if editor.completion.goals_locked => {}
            KeyCode::Enter => editor.insert("\n"),
            KeyCode::Char(c) if c.is_control() => {}
            KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) => {
                editor.insert(c.encode_utf8(&mut [0; 4]));
            }
            _ => { editor.follow_cursor |= input.key(key, MAX_PROJECT_GOALS_CHARS, true); }
        }
    }

    pub(super) fn project_goals_mouse(&mut self, id: Uuid, session: Uuid, mouse: MouseEvent) {
        if self.project_goals.saving { return; }
        if self.project_goals.completion.mouse(mouse, &self.geometry.hits, id, session, &self.work) { return; }
        let point = Position::new(mouse.column, mouse.row);
        let hit = self.geometry.hits.iter().rev().find(|h| h.rect.contains(point));
        if mouse.kind == MouseEventKind::Moved {
            let hover = hit.and_then(|h| match h.target {
                Target::ProjectGoalsSave => Some(MenuHover::ProjectGoals), Target::ProjectCancel => Some(MenuHover::ProjectCancel),
                _ => None,
            });
            self.set_menu_hover(hover);
            return;
        }
        let editor = &mut self.project_goals;
        if editor.editable() && editor.rail.mouse(mouse, true, &mut editor.first_row) {
            editor.dragging = false;
            editor.follow_cursor = false;
            self.menu_focus = 0;
            return;
        }
        let drag = mouse.kind == MouseEventKind::Drag(MouseButton::Left) && editor.dragging;
        if mouse.kind == MouseEventKind::Up(MouseButton::Left) { editor.dragging = false; return; }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) { editor.dragging = false; }
        let Some(hit) = hit else { return; };
        match (&hit.target, mouse.kind) {
            (target, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) => {
                let maximum = match target {
                    Target::ProjectGoalsInput { lines } => lines.len().saturating_sub(usize::from(hit.content.height)),
                    Target::ProjectGoalsRail { maximum } => *maximum,
                    _ => return,
                };
                if maximum == 0 { return; }
                editor.first_row = if mouse.kind == MouseEventKind::ScrollDown {
                    (editor.first_row + 3).min(maximum)
                } else { editor.first_row.saturating_sub(3) };
                editor.follow_cursor = false;
            }
            (Target::ProjectGoalsInput { lines }, _) if editor.editable() && (drag || mouse.kind == MouseEventKind::Down(MouseButton::Left)) => {
                self.menu_focus = 0;
                editor.follow_cursor = true;
                let row = editor.first_row + usize::from(mouse.row.saturating_sub(hit.content.y).min(hit.content.height.saturating_sub(1)));
                let col = usize::from(mouse.column.saturating_sub(hit.content.x));
                editor.input.place_cursor_selecting(lines, row, col, drag);
                if !drag { editor.input.begin_selection(); editor.dragging = true; }
            }
            (Target::ProjectGoalsSave, MouseEventKind::Down(MouseButton::Left)) => self.save_project_goals(id, session),
            (Target::ProjectCancel, MouseEventKind::Down(MouseButton::Left)) => self.close_project_goals(),
            _ => {}
        }
    }
}
