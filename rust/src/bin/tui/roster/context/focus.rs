//! Keyboard focus is a cursor over the last rendered, enabled pointer targets.
//! Moving the cursor must never invoke a pointer action or change the document.
use super::*;
use working::Action;

#[derive(Clone, Copy, PartialEq)]
enum Target { Reader(Hit), Working(Action), Find(find::Cursor) }

pub(super) fn motion(k: KeyEvent) -> bool {
    matches!(k.code, KeyCode::Tab | KeyCode::BackTab) || k.modifiers.is_empty()
        && matches!(k.code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down)
}

pub(super) fn adjacent_row(row: usize, len: usize, offset: usize, slots: usize, down: bool) -> Option<usize> {
    let end = (offset + slots).min(len);
    if offset >= end { return None; }
    if row < offset { return Some(offset); }
    if row >= end { return Some(end - 1); }
    let next = if down { row.checked_add(1) } else { row.checked_sub(1) }?;
    (next < len).then_some(next)
}

pub(super) fn destination<T: Copy + PartialEq>(slots: impl Iterator<Item=(Rect,T)> + Clone,
    current: Option<T>, k: KeyEvent) -> Option<T> {
    let index = current.and_then(|a| slots.clone().position(|(_, b)| a == b));
    let next = match k.code {
        KeyCode::Tab | KeyCode::BackTab => {
            let n = slots.clone().count();
            if n == 0 { return None; }
            let back = k.code == KeyCode::BackTab || k.modifiers.contains(KeyModifiers::SHIFT);
            index.map_or(if back { n - 1 } else { 0 }, |i| (i + if back { n - 1 } else { 1 }) % n)
        }
        _ => view::directional_index(slots.clone().map(|(r,_)|r), index, k.code)?,
    };
    slots.into_iter().nth(next).map(|(_, a)| a)
}

impl Inspector {
    pub(super) fn reader_focus(&self, id: usize) -> bool {
        self.focus == id && self.find.as_ref().is_none_or(|f| f.cursor == find::Cursor::Outside) && self.category_menu.is_none()
            && (!self.working.active || !self.working.inside_focus())
    }
    pub(super) fn reader_cursor(&self) -> Option<Hit> {
        if self.working.active && self.working.inside_focus() { return None; }
        Some(match self.focus {
            0 => Hit::Row(self.focus_row.unwrap_or(self.row)),
            15 => Hit::Disclosure(self.focus_row.unwrap_or(self.row)),
            8 => Hit::Owner(None), 20 => Hit::Task(None), 7 => Hit::Summary,
            1 => Hit::Tab(self.focused_tab), 2 => Hit::Body, 14 => Hit::Wrap,
            viewer::TOOL_FOCUS => Hit::ToolFold(self.focus_fold?),
            viewer::FIELD_FOCUS => Hit::ToolField(self.focus_field?),
            viewer::REFERENCE_FOCUS => Hit::ReferenceDocs,
            4 => Hit::TreeView(self.focused_chronological),
            9 => Hit::Work(working::Command::New), 10 => Hit::Work(working::Command::Edit),
            11 => Hit::Work(working::Command::Delete),
            28 => Hit::Action(InspectorAction::SaveText),
            29 => Hit::Action(InspectorAction::DiscardText),
            30 => Hit::Action(InspectorAction::SaveAll),
            31 => Hit::Action(InspectorAction::DiscardAll),
            n => Hit::Action(*InspectorAction::FOOTER.iter().find(|a| a.focus() == n)?),
        })
    }
    fn point_reader(&mut self, hit: Hit) {
        if self.working.active { self.working.blur(); }
        self.focus_row = None;
        self.focus = match hit {
            Hit::Row(row) | Hit::Disclosure(row) => {
                self.focus_row = Some(row);
                self.reveal_tree_row(row);
                if matches!(hit, Hit::Row(_)) { 0 } else { 15 }
            }
            Hit::Owner(_) => 8, Hit::Task(_) => 20, Hit::Summary => 7,
            Hit::Tab(i) => { self.focused_tab = i; 1 }, Hit::Body => 2, Hit::Wrap => 14,
            Hit::ToolFold(fold) => { self.focus_fold = Some(fold); viewer::TOOL_FOCUS },
            Hit::ToolField(i) => { self.focus_field = Some(i); viewer::FIELD_FOCUS },
            Hit::ReferenceDocs => viewer::REFERENCE_FOCUS,
            Hit::TreeView(b) => { self.focused_chronological = b; 4 },
            Hit::Work(working::Command::New) => 9, Hit::Work(working::Command::Edit) => 10,
            Hit::Work(working::Command::Delete) => 11, Hit::Action(a) => a.focus(),
            _ => return,
        };
    }
    fn targets(&self) -> impl Iterator<Item=(Rect, Target)> + Clone + '_ {
        let inline = self.working.inline();
        self.hits.iter().copied().filter_map(move |(mut rect, hit)| {
            if rect.is_empty() { return None; }
            match hit {
                Hit::Owner(None) | Hit::Task(None) => {
                    for &(part, h) in &self.hits {
                        if !part.is_empty() && matches!((hit, h), (Hit::Owner(_), Hit::Owner(Some(_))) | (Hit::Task(_), Hit::Task(Some(_)))) {
                            rect = rect.union(part);
                        }
                    }
                }
                Hit::Owner(Some(_)) | Hit::Task(Some(_)) | Hit::Tree | Hit::FindStep(_) => return None,
                Hit::Body if inline => return Some((rect, Target::Working(Action::Editor))),
                _ => {}
            }
            Some((rect, Target::Reader(hit)))
        }).chain(self.working.targets().filter(|_| self.working.active).map(|(r,a)| (r,Target::Working(a))))
            .chain(self.find.iter().flat_map(|f| f.slots()).map(|(r,c)| (r,Target::Find(c))))
    }
    fn current_target(&self) -> Option<Target> {
        if let Some(find) = &self.find && find.cursor != find::Cursor::Outside { return Some(Target::Find(find.cursor)); }
        let reader = self.reader_cursor();
        self.targets().find_map(|(_, t)| match t {
            Target::Reader(h) if Some(h) == reader => Some(t),
            Target::Working(a) if self.working.is_focused(a) => Some(t), _ => None,
        })
    }
    pub(super) fn move_cursor(&mut self, k: KeyEvent) {
        if self.find.as_ref().is_none_or(|f| f.cursor == find::Cursor::Outside)
            && k.modifiers.is_empty() && matches!(k.code, KeyCode::Up | KeyCode::Down) {
            let down = k.code == KeyCode::Down;
            if let Some(Hit::Row(row)) = self.reader_cursor()
                && let Some(next) = adjacent_row(row, self.rows.len(), self.tree_offset, self.tree_slots, down) {
                self.point_reader(Hit::Row(next));
                return;
            }
            if self.working.active && self.working.step_row_focus(down) { return; }
        }
        let current = self.current_target();
        // Skip disabled actions horizontally without jumping to a different
        // control row across the gap left by the two bulk buttons.
        let same_row = if matches!(k.code, KeyCode::Left | KeyCode::Right)
            && let Some(Target::Reader(Hit::Action(action))) = current
            && let Some((rect, _)) = self.hits.iter().find(|(_, hit)| *hit == Hit::Action(action)) {
            destination(self.targets().filter(|(r, _)| r.y == rect.y), current, k)
        } else { None };
        let next = same_row.or_else(|| destination(self.targets(), current, k));
        if let Some(find) = &mut self.find && let Some(target) = next {
            find.cursor = if let Target::Find(c) = target { c } else { find::Cursor::Outside };
        }
        match next { Some(Target::Reader(h)) => self.point_reader(h),
            Some(Target::Working(a)) => self.working.point_focus(a), _ => {} }
    }
    pub(super) fn navigate(&mut self, k: KeyEvent, c: &mut Clipboard) -> Option<Exit> {
        if self.working.active && self.working.writing() { return Some(Exit::Stay); }
        if self.jump.is_some() || self.working.modal() || self.working.original_under_dialog()
            || self.working.active && self.working.edit_consumes(k) { return None; }
        if motion(k) {
            self.move_cursor(k);
            return Some(Exit::Stay);
        }
        if k.code != KeyCode::Enter && view::selector_adjustment(k).is_none() && k.code != KeyCode::Char(' ') { return None; }
        if k.code == KeyCode::Enter && !k.modifiers.is_empty() { return None; }
        let current = self.current_target();
        if let Some(forward) = view::selector_adjustment(k) {
            let hit = match current {
                Some(Target::Reader(Hit::Owner(_))) if self.multiple_owners => Hit::Owner(Some(forward)),
                Some(Target::Reader(Hit::Task(_))) => Hit::Task(Some(forward)),
                _ => return None,
            };
            return Some(self.activate_reader(hit, c));
        }
        if k.code == KeyCode::Char(' ') && !matches!(current, Some(Target::Reader(Hit::TreeView(_)) | Target::Working(Action::Timeline(_)))) { return None; }
        match current {
            Some(Target::Reader(hit)) => Some(self.activate_reader(hit, c)),
            Some(Target::Working(a)) => {
                self.working.activate_focus(a);
                Some(if self.working.take_close() { Exit::Close } else { Exit::Stay })
            }
            None | Some(Target::Find(_)) => Some(Exit::Stay),
        }
    }

    pub(super) fn activate_reader(&mut self, hit: Hit, c: &mut Clipboard) -> Exit {
        if self.working.active {
            if self.working.writing() { return Exit::Stay; }
            match hit {
                Hit::Tab(i) if self.working.inline() => self.working.paper_tab(i),
                Hit::Action(InspectorAction::DiscardText | InspectorAction::SaveText | InspectorAction::SaveAll |
                    InspectorAction::DiscardAll | InspectorAction::Close) if self.working.inline() => return self.activate(hit, c),
                Hit::Summary | Hit::Wrap | Hit::Owner(None) | Hit::Task(None) => {}
                _ if !self.working.leave_inline() => return Exit::Stay, _ => {}
            }
            self.working.blur();
        }
        self.activate(hit, c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn owner_and_task_each_offer_one_stop_and_never_step_on_plain_arrows() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "Ada".into());
        v.set_owner_switching(true);
        v.task_steps = [Some(Uuid::from_u128(1)), Some(Uuid::from_u128(2))];
        v.agent_ink = Color::Rgb(116, 205, 163);
        v.focus_owner();
        let mut clipboard = Clipboard::Memory(String::new());
        for width in [54, 180] {
            let mut term = Terminal::new(TestBackend::new(width, 45)).unwrap();
            term.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
            assert_eq!(v.targets().filter(|(_, t)| matches!(t, Target::Reader(Hit::Owner(_)))).count(), 1);
            assert_eq!(v.targets().filter(|(_, t)| matches!(t, Target::Reader(Hit::Task(_)))).count(), 1);
            let name = v.hits.iter().find(|(_, h)| *h == Hit::Owner(None)).unwrap().0;
            let buffer = term.backend().buffer();
            assert!((name.y..name.bottom()).any(|y| (name.x..name.right()).any(|x| {
                let cell = &buffer[(x,y)]; cell.symbol() == "A" && cell.fg == v.agent_ink
            })));
            assert!(matches!(v.key(KeyEvent::from(KeyCode::Right), &mut clipboard), Exit::Stay));
            assert!(v.reader_focus(20) && v.chosen_task.is_none());
            if width == 180 {
                let arrow = v.hits.iter().find(|(_, h)| *h == Hit::Task(Some(true))).unwrap().0;
                v.mouse(MouseEvent { kind: MouseEventKind::Moved, column: arrow.x, row: arrow.y,
                    modifiers: KeyModifiers::NONE }, &mut clipboard);
                assert!(v.animation_active() && v.reader_focus(20) && v.chosen_task.is_none());
            }
            v.key(KeyEvent::from(KeyCode::Left), &mut clipboard);
            assert!(v.reader_focus(8));
            assert!(matches!(v.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT), &mut clipboard), Exit::Step(true)));
        }
        v.task_steps = [None; 2];
        Terminal::new(TestBackend::new(100, 32)).unwrap().draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        assert!(!v.targets().any(|(_, t)| matches!(t, Target::Reader(Hit::Task(_) | Hit::Work(_)))));
        v.set_owner_switching(false);
        Terminal::new(TestBackend::new(180, 45)).unwrap().draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        assert!(!v.hits.iter().any(|(_, h)| matches!(h, Hit::Owner(Some(_)) | Hit::Task(Some(_)))));
    }

    #[test]
    fn working_tree_document_and_header_share_focus_without_mutating_on_motion() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "Ada".into());
        v.task_id = Some(Uuid::nil());
        v.entries.push(Entry { group: 5, tool: None, label: "Request".into(), text: "original".into(),
            formatted: None, estimate: Some(2), available: true, truncated: false, timestamp_ms: None });
        v.open_work(working::Command::Browse);
        let mut term = Terminal::new(TestBackend::new(180, 60)).unwrap();
        let mut c = Clipboard::Memory(String::new());
        term.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        let entry = v.working.targets().find_map(|(r,a)| {
            (matches!(a, Action::Select(_)) && v.working.category_at(r.x,r.y).is_none()).then_some(a)
        }).unwrap();
        v.working.point_focus(entry);
        v.key(KeyEvent::from(KeyCode::Enter), &mut c);
        term.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        assert!(!v.targets().any(|(_, t)| matches!(t, Target::Working(Action::SaveText | Action::DiscardText))));
        v.working.point_focus(Action::View(1));
        assert!(v.working.is_focused(Action::View(1)));
        v.key(KeyEvent::from(KeyCode::Right), &mut c);
        assert!(v.working.is_focused(Action::View(2)) && v.working.paper_mode() == 1);
        v.key(KeyEvent::from(KeyCode::Enter), &mut c);
        assert_eq!(v.working.paper_mode(), 2);
        term.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        assert!(!v.targets().any(|(_, t)| matches!(t, Target::Working(Action::Wrap))));
        for _ in 0..v.targets().count() {
            v.key(KeyEvent::from(KeyCode::Tab), &mut c);
            if v.reader_focus(8) { break; }
        }
        assert!(v.reader_focus(8) && v.working.active && !v.working.modal());
        assert_eq!(v.entries[0].text, "original");
    }

    #[test]
    fn expanded_reader_only_navigates_its_rendered_controls() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "Ada".into());
        let mut c = Clipboard::Memory(String::new());
        v.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), &mut c);
        Terminal::new(TestBackend::new(100, 30)).unwrap().draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        assert!(!v.targets().any(|(_, t)| matches!(t, Target::Reader(Hit::Owner(_) | Hit::Row(_) | Hit::Work(_)))));
        v.key(KeyEvent::from(KeyCode::Down), &mut c);
        assert!(v.reader_focus(InspectorAction::Close.focus()) && v.return_view.is_some());
        assert!(matches!(v.key(KeyEvent::from(KeyCode::Enter), &mut c), Exit::Stay));
        assert!(v.return_view.is_none());
    }
}
