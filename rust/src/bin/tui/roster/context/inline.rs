//! Text focus and draft lifetime are separate. The reader projects parked
//! edits by their bound owner target, never by label or visible row number.
use super::*;

impl owner_tree::OwnerTree {
    pub(super) fn draft<'a>(&self, panel: Option<&'a owner::Panel>, index: usize) -> Option<&'a str> {
        panel?.parked_text(self.target(Node::Entry(index))?)
    }
}

impl Inspector {
    pub(super) fn clear_draft_projection(&mut self) {
        self.paper.clear_content();
        self.document = viewer::Document::default();
        if let Some(find) = &mut self.find { find.invalidate(); }
    }
    pub(super) fn draft_text(&self, index: usize) -> Option<&str> {
        self.owner_tree.draft(self.owner_panel.as_ref(), index)
    }
    pub(super) fn reader_text(&self, index: usize) -> &str {
        self.draft_text(index).unwrap_or_else(|| self.working.paper_text(index, &self.entries[index].text))
    }
    fn selected_edit(&self) -> Option<&owner::Target> {
        let entry = self.sole_entry(*self.rows.get(self.row)?)?;
        self.owner_tree.target(Node::Entry(entry))
    }
    pub(super) fn can_save_text(&self) -> bool {
        self.working.can_save_text() || self.owner_panel.as_ref().is_some_and(|p|
            p.can_save_text() || self.selected_edit().is_some_and(|t| p.can_save_parked(t)))
    }
    pub(super) fn can_discard_text(&self) -> bool {
        self.working.can_discard_text() || self.owner_panel.as_ref().is_some_and(|p|
            p.can_discard_text() || p.can_leave() && self.selected_edit().is_some_and(|t| p.parked_text(t).is_some()))
    }
    pub(super) fn can_save_all(&self) -> bool {
        self.working.can_save_all() || self.owner_panel.as_ref().is_some_and(owner::Panel::can_save_all)
    }
    pub(super) fn can_discard_all(&self) -> bool {
        self.working.can_discard_all() || self.owner_panel.as_ref().is_some_and(owner::Panel::can_discard_all)
    }
    pub(super) fn guard_edits(&mut self) -> bool {
        if self.working.has_unsaved() || self.owner_panel.as_ref().is_some_and(|p| p.edit_count() > 0) {
            self.notice = "Save or discard your context edits first.".into();
            return true;
        }
        false
    }
    pub(super) fn edit_action(&mut self, action: InspectorAction) {
        use InspectorAction::*;
        self.focus = 2;
        if self.page != Page::Live {
            match action {
                SaveText => self.working.save_text(),
                DiscardText => self.working.discard_text(),
                SaveAll => self.working.save_all(),
                DiscardAll => self.working.discard_all(),
                _ => unreachable!(),
            }
            return;
        }
        let target = if matches!(action, SaveText | DiscardText) && self.owner_panel.as_ref().is_some_and(owner::Panel::can_leave) {
            self.selected_edit().cloned()
        } else { None };
        let Some(panel) = &mut self.owner_panel else { return };
        match action {
            SaveAll => panel.save_all(self.tab == 0),
            DiscardAll => panel.discard_all(),
            SaveText if panel.inline() => panel.save_text(),
            DiscardText if panel.inline() => {
                if panel.can_discard_text() { panel.leave_inline(); }
            }
            SaveText => if let Some(t) = target { panel.save_parked(&t, self.tab == 0); },
            DiscardText => if let Some(t) = target { panel.discard_parked(&t); },
            _ => unreachable!(),
        }
        self.clear_draft_projection();
    }
    fn blur_editor(&mut self) -> bool {
        if !self.owner_panel.as_mut().is_some_and(owner::Panel::park_inline) { return false; }
        self.clear_draft_projection();
        self.focus = 0;
        true
    }
}

impl Inspector {
    fn inline_control(&mut self, hit: Hit, c: &mut Clipboard) {
        match hit {
            Hit::Tab(tab) => {
                self.activate(hit, c);
                if tab < 2 { self.owner_panel.as_mut().unwrap().paper_view(tab == 0); }
            }
            Hit::Wrap => self.toggle_wrap(),
            Hit::Action(action @ (InspectorAction::DiscardText | InspectorAction::SaveText | InspectorAction::SaveAll | InspectorAction::DiscardAll)) => {
                self.pressed_action = Some(action);
                self.activate(hit, c);
            }
            _ => return,
        }
        self.focus = 2;
    }

    pub(super) fn inline_key(&mut self, k: KeyEvent, c: &mut Clipboard) -> bool {
        if !self.owner_panel.as_ref().is_some_and(|p| p.inline() && !p.conflict_open()) { return false; }
        if self.owner_panel.as_ref().is_some_and(owner::Panel::saving_all) { return true; }
        match k.code {
            KeyCode::Char('f' | 'F') if k.modifiers.contains(KeyModifiers::CONTROL) => return !self.blur_editor(),
            KeyCode::Esc => return false,
            _ if matches!(working::editor::control(k),Some('s'|'d')) => return false,
            KeyCode::F(n @ 5..=7) => self.inline_control(Hit::Tab(usize::from(n - 5)), c),
            KeyCode::F(8) => self.inline_control(Hit::Wrap, c),
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right
                if self.focus != 2 || matches!(k.code, KeyCode::Tab | KeyCode::BackTab) => {
                let stops = [Hit::Body, Hit::Tab(0), Hit::Tab(1), Hit::Tab(2), Hit::Wrap,
                    Hit::Action(InspectorAction::DiscardText), Hit::Action(InspectorAction::SaveText),
                    Hit::Action(InspectorAction::SaveAll), Hit::Action(InspectorAction::DiscardAll)];
                let end = stops.len();
                let current = self.reader_cursor();
                let index = stops.iter().position(|&h| Some(h) == current).unwrap_or(0);
                let back = matches!(k.code,KeyCode::BackTab | KeyCode::Left) || k.modifiers.contains(KeyModifiers::SHIFT);
                let step = if back { end - 1 } else { 1 };
                // BackTab from the editor still goes straight to the per-entry Save.
                let index = if index == 0 && back { end - 2 } else { index };
                for n in 1..=end {
                    let next = stops[(index + n * step) % end];
                    if self.hits.iter().any(|(_,h)| *h == next) {
                        self.focus = match next {
                            Hit::Tab(i) => { self.focused_tab = i; 1 }
                            Hit::Wrap => 14,
                            Hit::Action(a) => a.focus(),
                            _ => 2,
                        };
                        break;
                    }
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') if self.focus != 2 => {
                if let Some(hit) = self.reader_cursor() { self.inline_control(hit,c); }
            }
            // Metadata owns the viewport, never the draft's input or caret.
            _ if self.tab == 2 => { self.scroll_document_key(k); }
            _ if self.focus != 2 => (),
            _ => return false,
        }
        true
    }

    pub(super) fn inline_mouse(&mut self, m: MouseEvent, c: &mut Clipboard) -> bool {
        if !self.owner_panel.as_ref().is_some_and(|p| p.inline() && !p.conflict_open()) { return false; }
        if self.owner_panel.as_ref().is_some_and(owner::Panel::saving_all) { return true; }
        self.pointer = Some((m.column,m.row));
        let hit = self.hit_at(m.column,m.row);
        if m.kind == MouseEventKind::Down(MouseButton::Left) {
            match hit {
                Some(h @ (Hit::Tab(_) | Hit::Wrap | Hit::Action(InspectorAction::DiscardText | InspectorAction::SaveText |
                    InspectorAction::SaveAll | InspectorAction::DiscardAll))) => {
                    self.inline_control(h,c);
                    return true;
                }
                Some(Hit::Body) => {
                    self.focus = 2;
                    if self.tab == 2 && m.modifiers.is_empty() && view::contains(self.paper.area, m.column, m.row) {
                        self.show_read_only(m);
                    }
                }
                _ => return !self.blur_editor(),
            }
        }
        if m.kind == MouseEventKind::Down(MouseButton::Right) && hit != Some(Hit::Body) { return !self.blur_editor(); }
        if let Some(hit) = hit && (hit != Hit::Body || self.tab == 2) && self.scroll_reader(hit,m.kind) { return true; }
        self.tab == 2
    }
}
