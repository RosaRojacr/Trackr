use super::*;
use crate::tui::{menu::ButtonState, roster::roster_button};
use ratatui::widgets::Wrap;

impl Panel {
    pub(in super::super) fn draw(&mut self, f: &mut Frame, scene: &mut Scene, body: Rect, actions: Rect,
        feedback: Rect, hints: Rect, pointer: Option<(u16,u16)>) {
        self.hits.clear();
        let [left, right] = inspector_columns(body);
        let list = panel(f, scene, left, BG, EDGE);
        let [head, list] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(list);
        menu_text(f, scene, head, "Owner entries", LILAC, BG);
        self.slots = usize::from(list.height);
        let start = (self.row + 1).saturating_sub(self.slots);
        if let Some(doc) = &self.doc {
            for (slot, index) in (start..len(doc)).take(self.slots).enumerate() {
                let entry = item(doc,index).unwrap();
                let (kind, name) = match entry {
                    Item::Live(_, e) => ("Live", e.label.as_str()),
                    Item::Note(n) => ("Policy note", n.text.as_str()),
                    Item::Origin(o) => ("Policy origin", o.text.as_str()),
                    Item::Excluded(e) => ("Policy exclusion", e.origin_id.as_str()),
                };
                let a = Action::Select(index);
                let bg = if self.focus == Some(a) { crate::tui::menu::FOCUSED_FILL } else if self.row == index { ACTIVE } else { BG };
                let rect = Rect::new(list.x, list.y + slot as u16, list.width, 1);
                f.render_widget(Block::default().style(Style::default().bg(bg)), rect);
                let title = view::ellipsis(name.lines().next().unwrap_or(""), usize::from(list.width).saturating_sub(kind.len()+2));
                menu_text(f, scene, rect, &format!("{kind}: {title}"), FG, bg);
                if self.action_allowed(a) { self.hits.push((rect, a)); }
            }
        }
        let inside = panel(f, scene, right, PAPER, if self.editing() { view::MENU_SELECTED_BORDER } else { EDGE });
        let [head, tabs, paper] = Layout::vertical([Constraint::Length(1),
            Constraint::Length(if inside.height >= 9 { 3 } else { 1 }), Constraint::Min(0)]).areas(inside);
        let caption = match &self.mode {
            Mode::Edit(t) if t.id.is_none() => "Add text to current OMP context · unsaved",
            Mode::Edit(_) => "Edit current OMP entry · unsaved",
            Mode::RemoveLive(_) => "Remove this entry from the current OMP context?",
            Mode::ConfirmPolicy(Action::Restore) => "Restore disclosed original to future policy?",
            Mode::ConfirmPolicy(_) if matches!(self.selected(), Some(Item::Note(_))) => "Remove this future-policy note?",
            Mode::ConfirmPolicy(_) => "Exclude this original from future requests?",
            Mode::Read => match self.selected() {
                Some(Item::Live(..)) if self.stale => "Last verified OMP context · read-only",
                Some(Item::Live(..)) => "Current OMP context · editable entry",
                Some(Item::Note(_)) => "Future policy · saved note", Some(Item::Origin(_)) => "Future policy · disclosed original",
                Some(Item::Excluded(_)) => "Future policy · saved exclusion", None => "Current OMP context",
            },
        };
        menu_text(f, scene, head, caption, LILAC, PAPER);
        let opts = std::array::from_fn(|i| view::FooterTab { labels: viewer::DOCUMENT_TABS[i], available: true,
            state: ButtonState::new(self.focus == Some(Action::Tab(i)), self.tab == i) });
        let slots: [Rect; 3] = view::joined_footer_tabs(f, scene, scene.elapsed_ms, tabs, opts, |_, r| pointer.is_some_and(|(x,y)| view::contains(r,x,y)));
        self.hits.extend(slots.into_iter().enumerate().filter(|(_,r)| !r.is_empty()).map(|(i,r)| (r, Action::Tab(i))));
        let focused = self.editing() && !self.writing() && !self.conflict_open();
        if self.tab == 2 {
            let mut meta = match &self.target {
                Some((project, OwnerKey::Managed { agent_id })) => format!("Project: {project}\nManaged agent: {agent_id}"),
                Some((project, OwnerKey::Native { agent_id, occupancy_id })) => format!("Project: {project}\nNative agent: {agent_id}\nOccupancy: {occupancy_id}"),
                None => "No verified native occupancy".into(),
            };
            use std::fmt::Write;
            if self.live().is_some() { let _ = write!(meta, "\n{}", self.status()); }
            match (&self.mode, self.selected()) {
                (Mode::Edit(t) | Mode::RemoveLive(t), _) => {
                    let _ = write!(meta, "\nLive OMP session: {}\nEntry: {}", t.session_id, t.id.as_deref().unwrap_or("Add text"));
                }
                (_, Some(Item::Live(session, e))) => { let _ = write!(meta, "\nLive OMP session: {session}\nEntry: {}", e.id); }
                (_, Some(Item::Note(n))) => { let _ = write!(meta, "\nFuture-policy note ID: {}", n.id); }
                (_, Some(Item::Origin(o))) => { let _ = write!(meta, "\nSession: {}\nPolicy origin: {}", o.session_id, o.origin_id); }
                (_, Some(Item::Excluded(e))) => { let _ = write!(meta, "\nSession: {}\nExcluded origin: {}", e.session_id, e.origin_id); }
                _ => {}
            }
            f.render_widget(Paragraph::new(meta).wrap(Wrap { trim: false }).style(view::normal().bg(PAPER)), paper);
        } else if let Some(edit) = &mut self.editor {
            edit.draw(f,scene,paper,self.tab == 0,focused,true);
        } else {
            let info = match self.selected() {
                Some(Item::Excluded(e)) => format!("Session: {}\nExcluded origin: {}\nThe exclusion stores an identity, not a transcript copy.", e.session_id, e.origin_id),
                _ if self.live().is_some() => "No editable entries in the current OMP context. Press N to add text.".into(),
                _ if self.doc.is_some() => "Live editing requires one verified, idle OMP session. F2 refreshes without making a change.".into(),
                _ if self.pending.is_some() => "Reading selected owner's private context…".into(),
                _ => self.message.clone(),
            };
            f.render_widget(Paragraph::new(info).wrap(Wrap { trim: false }).style(view::normal().bg(PAPER)), paper);
        }
        let controls: &[(&str, Action)] = match self.mode {
            Mode::Read => &[("Add live", Action::Add), ("Edit live", Action::Edit),
                match self.selected() {
                    Some(Item::Excluded(_)) => ("Restore policy", Action::Restore),
                    Some(Item::Origin(_)) => ("Exclude (policy)", Action::Remove),
                    Some(Item::Note(_)) => ("Remove policy", Action::Remove),
                    _ => ("Remove live", Action::Remove),
                }, ("Refresh", Action::Refresh), ("Close", Action::Close)],
            Mode::Edit(_) => &[("Save live", Action::Save), ("Discard", Action::Cancel)],
            Mode::RemoveLive(_) | Mode::ConfirmPolicy(_) => &[("Confirm", Action::Confirm), ("Cancel", Action::Cancel)],
        };
        let slots = Layout::horizontal(std::iter::repeat_n(Constraint::Fill(1), controls.len())).split(actions);
        for (&(label, a), &r) in controls.iter().zip(slots.iter()) {
            let target = match a { Action::Add => view::Target::New, Action::Edit => view::Target::Edit,
                Action::Remove => view::Target::Delete, _ => view::Target::Cancel };
            if roster_button(f,scene,r,label,None,target,ButtonState::new(self.focus == Some(a),false),self.action_allowed(a),pointer) {
                self.hits.push((r,a));
            }
        }
        let status = if self.pending.as_ref().is_some_and(|p| p.write) {
            if matches!(self.mode, Mode::Edit(_) | Mode::RemoveLive(_)) { "Saving current OMP context…" } else { "Saving future policy…" }
        } else if self.stale { self.status() } else { &self.message };
        if !status.is_empty() { text(f, if feedback.is_empty() { hints } else { feedback }, status, LILAC, BG); }
        if status.is_empty() || !feedback.is_empty() { crate::tui::keycaps::draw_scene_hint(f, scene, hints, self.hint()); }
    }

    pub(in super::super) fn draw_conflict(&mut self, f: &mut Frame, scene: &mut Scene, pointer: Option<(u16, u16)>) {
        const QUESTION: &str = "The edits you've made conflict with recent edits the agent has made to its own context.";
        const BUTTONS: [(&str, Action); 2] = [
            ("Overwrite", Action::Overwrite),
            ("Discard", Action::DiscardConflict),
        ];
        self.hits.clear();
        let (panel, slots) = view::decision_dialog(f, scene, "Conflicting edits", IconKind::Edit,
            QUESTION, BUTTONS.map(|(label, _)| label), |i, rect| {
                let action = BUTTONS[i].1;
                (self.focus == Some(action), pointer.is_some_and(|(x, y)| view::contains(rect, x, y)),
                    self.action_allowed(action))
            });
        scene.native_overlay = true;
        scene.native_captions = panel.inner(Margin::new(1, 1));
        for ((_, action), rect) in BUTTONS.into_iter().zip(slots) {
            if !rect.is_empty() && self.action_allowed(action) { self.hits.push((rect, action)); }
        }
    }
}
