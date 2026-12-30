//! A second sheet of the current Goals/Orchestrate editor, not a project selector.
use super::{Clipboard, Work, input::Input, network::Failure, view::{Hit, Target}};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use herdr_trackr::types::{CompletionCheckState, CompletionCheckStatus, SubmitCompletionCandidate};
use ratatui::layout::Position;
use std::sync::{Arc, mpsc::Sender};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Control { Open, Input(usize), Submit, Back, Reload }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Pending { Read, Write }

#[derive(Clone, Debug, Default)]
pub(super) struct Panel {
    record: Option<Arc<CompletionCheckState>>,
    pub goals_locked: bool,
    pub summary: String,
    pub details: Arc<str>,
    pub feedback: String,
    pub input: Input,
    pub open: bool,
    pub scroll: u16,
    pub focus: usize, // candidate, Submit, Back
    pending: Option<Pending>,
}

fn hexadecimal(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Panel {
    pub fn editable(&self) -> bool { self.record.is_some() && self.pending.is_none() }
    pub fn can_submit(&self) -> bool {
        self.editable() && self.input.text.len() == 64 && hexadecimal(&self.input.text)
            && self.record.as_ref().and_then(|s| s.candidate_sha256.as_deref()) != Some(self.input.text.as_str())
    }
    pub fn busy(&self) -> bool { self.pending.is_some() }
    fn error(&mut self, message: String) {
        self.pending = None;
        self.goals_locked = true;
        self.record = None;
        self.details = "Current verdict unavailable.".into();
        self.summary = "F6 Completion check: unavailable".into();
        self.feedback = format!("{message} Press F5 to reload and reset the draft before submitting.");
    }
    pub fn receive(&mut self, project: Uuid, result: Result<CompletionCheckState, Failure>) {
        let writing = self.pending.take() == Some(Pending::Write);
        let state = match result {
            Ok(s) if s.project_id == project && (!writing || self.record.as_ref().is_some_and(|old|
                old.goals_revision == s.goals_revision && old.checker_id == s.checker_id && old.criteria == s.criteria
                    && s.candidate_sha256.as_deref() == Some(self.input.text.as_str()))) => s,
            Ok(_) => { self.error("The server response didn't match this completion check.".into()); return; }
            Err(error) => {
                let action = if !writing { "Could not load completion check" } else if error.uncertain { "Candidate submission not confirmed" } else { "Candidate rejected" };
                self.error(format!("{action}: {}", error.message)); return;
            }
        };
        if state.status == CompletionCheckStatus::Unconfigured { *self = Self::default(); return; }
        self.goals_locked = true;
        let (Some(checker), Some(criteria)) = (&state.checker_id, &state.criteria) else {
            self.error("The completion check is missing its checker ID or criteria.".into()); return;
        };
        self.summary = format!("F6 Completion check: {}", state.status);
        let mut details = format!("Checker: {checker}\nGoals revision: {}\nCriteria: {criteria}\nSubmitted SHA-256: {}\nVerdict: {}\nFindings: {}",
            state.goals_revision, state.candidate_sha256.as_deref().unwrap_or("None"), state.status, state.findings.as_deref().unwrap_or("None"));
        details.retain(|ch| ch == '\n' || !ch.is_control());
        self.details = details.into();
        self.scroll = 0;
        self.input = Input::new(state.candidate_sha256.as_deref().unwrap_or(""));
        self.record = Some(Arc::new(state));
        self.focus = 0;
        self.feedback = if writing { "Candidate submitted.".into() } else { String::new() };
    }
    fn activate(&mut self, control: Control, id: Uuid, session: Uuid, work: &Sender<Work>) {
        if self.busy() { return; }
        match control {
            Control::Open => { self.open = !self.summary.is_empty(); self.focus = 0; }
            Control::Back => self.open = false,
            Control::Input(_) => self.focus = 0,
            Control::Reload => {
                if work.send(Work::ReadCompletionCheck(id, session)).is_err() { self.error("The API worker stopped.".into()); }
                else { self.pending = Some(Pending::Read); self.feedback = "Loading completion check…".into(); }
            }
            Control::Submit => {
                if !self.can_submit() {
                    self.feedback = "Enter a different SHA-256: exactly 64 lowercase hexadecimal characters.".into(); return;
                }
                let Some(s) = &self.record else { return };
                let body = SubmitCompletionCandidate { expected_goals_revision: s.goals_revision,
                    expected_candidate_sha256: s.candidate_sha256.clone(), candidate_sha256: self.input.text.clone() };
                if work.send(Work::SubmitCompletionCandidate(id, session, body)).is_err() { self.error("The API worker stopped.".into()); }
                else { self.pending = Some(Pending::Write); self.feedback = "Submitting candidate…".into(); }
            }
        }
    }
    pub fn paste(&mut self, text: &str) -> bool {
        if !self.open { return false; }
        if !self.editable() || self.focus != 0 || text.is_empty() { return true; }
        let (start, end) = self.input.selection().unwrap_or((self.input.cursor, self.input.cursor));
        if !hexadecimal(text) || text.len() > 64usize.saturating_sub(self.input.text.len() - (end - start)) {
            self.feedback = "Nothing pasted. Use up to 64 lowercase hexadecimal characters.".into();
        } else {
            self.input.replace_exact(start, end, text);
            self.feedback.clear();
        }
        true
    }
    pub fn key(&mut self, key: KeyEvent, id: Uuid, session: Uuid, work: &Sender<Work>, clipboard: &mut Clipboard) -> bool {
        if !self.open {
            if key.code != KeyCode::F(6) || self.summary.is_empty() { return false; }
            self.activate(Control::Open, id, session, work); return true;
        }
        if self.busy() { return true; }
        match key.code {
            KeyCode::Esc | KeyCode::F(6) => self.activate(Control::Back, id, session, work),
            KeyCode::F(5) => self.activate(Control::Reload, id, session, work),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(5),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(5),
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                let forward = matches!(key.code, KeyCode::Tab | KeyCode::Down) && !key.modifiers.contains(KeyModifiers::SHIFT);
                for _ in 0..3 {
                    self.focus = (self.focus + if forward { 1 } else { 2 }) % 3;
                    if (self.focus == 0 && self.editable()) || (self.focus == 1 && self.can_submit()) || self.focus == 2 { break; }
                }
            }
            KeyCode::Enter if self.focus == 2 => self.activate(Control::Back, id, session, work),
            KeyCode::Enter if self.editable() => self.activate(Control::Submit, id, session, work),
            _ if self.focus != 0 || !self.editable() => {}
            KeyCode::Char('v' | 'V') if key.modifiers == KeyModifiers::CONTROL => match clipboard.paste() {
                Ok(text) => { self.paste(&text); } Err(error) => self.feedback = error,
            },
            KeyCode::Char(c @ ('c' | 'C' | 'x' | 'X')) if key.modifiers == KeyModifiers::CONTROL => {
                if let Some(text) = self.input.selected_text() {
                    match clipboard.copy(&text) {
                        Err(error) => self.feedback = error,
                        Ok(()) if matches!(c, 'x' | 'X') => { self.input.delete_selection(); }
                        Ok(()) => {}
                    }
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => { self.paste(c.encode_utf8(&mut [0; 4])); }
            _ => { self.input.key(key, 64, false); }
        }
        true
    }
    pub fn mouse(&mut self, mouse: MouseEvent, hits: &[Hit], id: Uuid, session: Uuid, work: &Sender<Work>) -> bool {
        let point = Position::new(mouse.column, mouse.row);
        let hit = hits.iter().rev().find(|hit| hit.rect.contains(point));
        if self.open && !self.busy() {
            match mouse.kind {
                MouseEventKind::ScrollUp => self.scroll = self.scroll.saturating_sub(3),
                MouseEventKind::ScrollDown => self.scroll = self.scroll.saturating_add(3),
                _ => {}
            }
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) && let Some(hit) = hit
            && let Target::Completion(control) = hit.target && (control == Control::Open || self.open) {
            self.activate(control, id, session, work);
            if let Control::Input(left) = control && self.editable() {
                self.input.place_text_position(left + usize::from(mouse.column.saturating_sub(hit.content.x)), None);
            }
            return true;
        }
        self.open
    }
}
