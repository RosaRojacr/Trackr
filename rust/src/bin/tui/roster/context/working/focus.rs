use super::*;

// The modal and the document are distinct focus scopes. Numeric field IDs are
// shared with the renderers; pointer actions remain the authority for effects.
impl Working {
    fn focus_id(&self, a: Action) -> Option<usize> {
        if let Some(form) = &self.form {
            let fields = match form { Form::Category { .. } => 4, Form::Move { .. } | Form::Rename { .. } => 1, _ => 0 };
            return match a {
                Action::Name => Some(0), Action::Hex => Some(3),
                Action::Choose => Some(usize::from(fields == 4)), Action::ColorFocus => Some(2),
                Action::Save => Some(fields), Action::Cancel | Action::SaveText => Some(fields + 1),
                _ => None,
            };
        }
        match a {
            Action::Select(i) => (i < self.rows.len()).then_some(0), Action::Editor => Some(self.editor_focus()),
            Action::View(i) => Some(self.editor_focus() + 1 + i), Action::Wrap => Some(self.editor_focus() + 4),
            _ => self.actions().iter().position(|&action| action == a).map(|i| i + 1),
        }
    }

    pub(super) fn row_cursor(&self) -> usize { self.focused_row.unwrap_or(self.row) }
    pub(in super::super) fn step_row_focus(&mut self, down: bool) -> bool {
        if self.focus != 0 { return false; }
        let Some(next) = super::super::focus::adjacent_row(self.row_cursor(), self.rows.len(), self.offset, self.slots, down) else { return false; };
        self.point_focus(Action::Select(next));
        true
    }
    pub(in super::super) fn inside_focus(&self) -> bool { self.focus != usize::MAX }
    pub(in super::super) fn blur(&mut self) { self.focus = usize::MAX; self.editing_field = false; }
    pub(in super::super) fn is_focused(&self, a: Action) -> bool {
        self.focus_id(a) == Some(self.focus) && !matches!(a, Action::Select(i) if i != self.row_cursor())
    }
    pub(in super::super) fn point_focus(&mut self, a: Action) {
        if matches!(a, Action::Select(i) if i >= self.rows.len()) { return; }
        if let Some(id) = self.focus_id(a) { self.focus = id; }
        self.focused_row = if let Action::Select(i) = a {
            self.reveal_row(i);
            Some(i)
        } else { None };
        self.editing_field = a == Action::Name && matches!(self.form, Some(Form::Rename { .. }));
    }
    pub(in super::super) fn activate_focus(&mut self, a: Action) {
        let restore = self.form.is_none().then_some((self.focus, self.focused_row, self.editing_field));
        self.point_focus(a);
        self.act(a);
        if let Some(restore) = restore && let Some(Form::Discard { previous, .. }) = &mut self.form {
            *previous = restore;
        }
        // A document tab changes the presentation, not the editing target.
        if matches!(a, Action::View(_)) { self.point_focus(a); }
    }
    pub(in super::super) fn edit_consumes(&self, k: KeyEvent) -> bool {
        self.form.is_none() && self.editor.is_some() && self.mode < 2 && self.editing_field
            && self.is_focused(Action::Editor) && !matches!(k.code, KeyCode::Tab | KeyCode::BackTab)
    }
    pub(in super::super) fn targets(&self) -> impl Iterator<Item = (Rect, Action)> + Clone + '_ {
        let composite = |a| match a {
            Action::Choose | Action::Previous | Action::Next => Some(Action::Choose),
            Action::ColorFocus | Action::Palette(_) => Some(Action::ColorFocus), _ => None,
        };
        self.hits.iter().copied().enumerate().filter_map(move |(i, (rect, a))| {
            if rect.is_empty() || !self.enabled(a) { return None; }
            if let Some(group) = composite(a) {
                // Even a picker clipped down to a single visible arrow is one stop.
                if self.hits[..i].iter().any(|&(r, p)| !r.is_empty() && composite(p) == Some(group)) { return None; }
                let full = self.hits[i + 1..].iter().fold(rect, |r, &(p, b)| {
                    if !p.is_empty() && composite(b) == Some(group) { r.union(p) } else { r }
                });
                return Some((full, group));
            }
            self.focus_id(a).map(|_| (rect, a))
        })
    }
    pub(super) fn form_navigation(&mut self, k: KeyEvent) -> bool {
        let current = self.targets().find(|&(_, a)| self.is_focused(a)).map(|(_, a)| a);
        if let Some(forward) = view::selector_adjustment(k) {
            match current {
                Some(Action::Choose) => { self.act(if forward { Action::Next } else { Action::Previous }); return true; }
                Some(Action::ColorFocus) => { self.act(Action::Palette(forward)); return true; }
                _ => {}
            }
        }
        if self.editing_field && matches!(current, Some(Action::Name | Action::Hex))
            && matches!(k.code, KeyCode::Left | KeyCode::Right) { return false; }
        if super::super::focus::motion(k) {
            let next = super::super::focus::destination(self.targets(), current, k);
            if let Some(next) = next { self.point_focus(next); }
            return true;
        }
        if k.code == KeyCode::Enter {
            if matches!(current, Some(Action::Name | Action::Hex)) && self.editing_field {
                self.act(Action::Save);
            } else if let Some(a) = current { self.activate_focus(a); }
            return true;
        }
        false
    }
}
