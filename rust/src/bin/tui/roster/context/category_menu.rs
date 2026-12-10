use super::*;
use herdr_trackr::inspection::draft::UNCATEGORIZED;
use std::time::Instant;

pub(super) struct Menu {
    id: String,
    draft: bool,
    child: bool,
    anchor: Rect,
    panel: Rect,
    rows: [Rect; 3],
    selected: usize,
    pub(super) hovered: Option<usize>,
    opened: Instant,
}

impl Menu {
    fn new(id: &str, draft: bool, child: bool, x: u16, y: u16) -> Self {
        Self { id: id.into(), draft, child, anchor: Rect::new(x, y, 0, 0), panel: Rect::default(),
            rows: [Rect::default(); 3], selected: 0, hovered: None, opened: Instant::now() }
    }
    fn can_delete(&self) -> bool { self.id != UNCATEGORIZED }

    pub(super) fn draw(&mut self, f: &mut Frame, scene: &mut Scene) -> Rect {
        let actions = [
            ("New Subcategory", true, view::FOCUS),
            (if self.child { "Edit Subcategory" } else { "Edit Category" }, true, view::FOCUS),
            (if self.child { "Delete Subcategory" } else { "Delete Category" }, self.can_delete(), view::RED),
        ];
        (self.panel, self.rows) = view::context_action_rows(f, scene, self.anchor, self.selected, self.hovered,
            self.opened.elapsed().as_millis(), actions);
        self.panel
    }
}

impl Inspector {
    fn root_menu(&self, row: usize, x: u16, y: u16) -> Option<Menu> {
        let Node::Category(group) = *self.rows.get(row)? else { return None };
        if self.page == Page::Live {
            if !matches!(self.owner_tree.target(Node::Category(group)), Some(owner::Target::Category(_))) { return None; }
        } else if self.task_id.is_none() { return None; }
        Some(Menu::new(self.grouping.id(group), false, self.grouping.parent(group).is_some(), x, y))
    }

    fn choose_category_action(&mut self, index: usize) {
        let Some(menu) = self.category_menu.take() else { return };
        let command = match index {
            0 => working::Command::NewSubcategory,
            1 => working::Command::Edit,
            2 if menu.can_delete() => working::Command::Delete,
            _ => return,
        };
        if menu.draft {
            self.working.category_command(command, &menu.id);
        } else {
            if self.working.active && (!self.working.inline() || !self.working.leave_inline()) { return; }
            // Resolve the captured identity again rather than acting on a shifted row.
            let Some(row) = self.rows.iter().position(|node| matches!(node, Node::Category(group)
                if self.grouping.id(*group) == menu.id)) else { return };
            self.select_tree_row(row);
            self.focus_row = None;
            self.focus = 0;
            self.open_work(command);
        }
    }

    pub(super) fn category_menu_key(&mut self, k: KeyEvent) -> bool {
        if let Some(menu) = &mut self.category_menu {
            let count = if menu.can_delete() { 3 } else { 2 };
            match k.code {
                KeyCode::Esc => self.category_menu = None,
                KeyCode::Home => menu.selected = 0,
                KeyCode::End => menu.selected = count - 1,
                _ if focus::motion(k) => {
                    let slots = menu.rows[..count].iter().copied().enumerate().filter(|(_, r)| !r.is_empty()).map(|(i,r)| (r,i));
                    if let Some(i) = focus::destination(slots, Some(menu.selected), k) { menu.selected = i; }
                }
                KeyCode::Enter if !menu.rows[menu.selected].is_empty() => { let index = menu.selected; self.choose_category_action(index); }
                KeyCode::Char('n' | 'N') => self.choose_category_action(0),
                KeyCode::Char('e' | 'E') => self.choose_category_action(1),
                KeyCode::Delete | KeyCode::Char('d' | 'D') if menu.can_delete() => self.choose_category_action(2),
                _ => {}
            }
            return true;
        }
        if !(k.code == KeyCode::Menu || (k.code == KeyCode::F(10) && k.modifiers == KeyModifiers::SHIFT)) { return false; }
        if self.jump.is_none() && self.find.is_none() && self.return_view.is_none()
            && !self.working.modal() && !self.working.original_under_dialog() && !self.working.writing() {
            self.category_menu = if self.working.active && self.working.inside_focus() {
                self.working.focused_category().map(|(id, child, r)| Menu::new(id, true, child, r.x, r.bottom()))
            } else if self.reader_focus(0) || self.reader_focus(15) {
                let row = self.focus_row.unwrap_or(self.row);
                self.hits.iter().find(|(_, hit)| *hit == Hit::Row(row))
                    .and_then(|(r, _)| self.root_menu(row, r.x, r.bottom()))
            } else { None };
        }
        true
    }

    pub(super) fn category_menu_mouse(&mut self, m: MouseEvent) -> bool {
        let (x, y) = (m.column, m.row);
        if let Some(menu) = &mut self.category_menu {
            let hit = menu.rows.iter().position(|r| view::contains(*r, x, y)).filter(|&i| i != 2 || menu.can_delete());
            match m.kind {
                MouseEventKind::Moved => menu.hovered = hit,
                MouseEventKind::Down(MouseButton::Left) if hit.is_some() => self.choose_category_action(hit.unwrap()),
                MouseEventKind::Down(_) if !view::contains(menu.panel, x, y) => self.category_menu = None,
                _ => {}
            }
            return true;
        }
        if m.kind != MouseEventKind::Down(MouseButton::Right) { return false; }
        if self.jump.is_some() || self.find.is_some() || self.return_view.is_some()
            || self.working.modal() || self.working.original_under_dialog() || self.working.writing() { return true; }
        self.category_menu = if self.working.active && !self.working.inline() {
            self.working.category_at(x, y).map(|(id, child)| Menu::new(id, true, child, x, y))
        } else {
            match self.hit_at(x, y) {
                Some(Hit::Row(row) | Hit::Disclosure(row)) => self.root_menu(row, x, y),
                _ => None,
            }
        };
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn click(button: MouseButton, column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind: MouseEventKind::Down(button), column, row, modifiers: KeyModifiers::NONE }
    }

    #[test]
    fn menu_displays_three_hit_rows_named_for_the_clicked_level() {
        let mut tty = Terminal::new(TestBackend::new(40, 12)).unwrap();
        for (child, labels) in [
            (false, ["New Subcategory", "Edit Category", "Delete Category"]),
            (true, ["New Subcategory", "Edit Subcategory", "Delete Subcategory"]),
        ] {
            let mut menu = Menu::new("target", false, child, 39, 11);
            tty.draw(|f| { menu.draw(f, &mut Scene::default()); }).unwrap();
            let buffer = tty.backend().buffer();
            for (rect, label) in menu.rows.into_iter().zip(labels) {
                let line: String = (rect.x..rect.right()).map(|x| buffer[(x, rect.y)].symbol()).collect();
                assert!(line.contains(label), "{line:?}");
            }
        }
    }

    #[test]
    fn working_tree_context_menu_targets_click_and_skips_protected_delete() {
        let mut inspector = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        inspector.task_id = Some(Uuid::nil());
        let mut tty = Terminal::new(TestBackend::new(160, 60)).unwrap();
        let mut clipboard = Clipboard::Memory(String::new());
        for group in [0, 2] {
            inspector.entries.push(Entry { group, tool: None, label: "Entry".into(), text: "value".into(),
                formatted: None, estimate: None, available: true, truncated: false, timestamp_ms: None });
        }
        inspector.rebuild();
        inspector.open_work(working::Command::Delete);
        tty.draw(|f| inspector.draw_dialog(f, &mut Scene::default())).unwrap();
        inspector.key(KeyEvent::from(KeyCode::Char('y')), &mut clipboard);
        inspector.sync_grouping();
        inspector.row = inspector.rows.iter().position(|n| matches!(n, Node::Category(g) if inspector.grouping.id(*g) == "skills")).unwrap();
        inspector.open_work(working::Command::Browse);
        for id in [UNCATEGORIZED, "skills"] {
            tty.draw(|f| inspector.draw(f, &mut Scene::default())).unwrap();
            let (selected, _, rect) = inspector.working.focused_category().unwrap();
            assert_ne!(selected, id);
            let y = (0..60).find(|&y| inspector.working.category_at(rect.x, y) == Some((id, false))).unwrap();
            inspector.mouse(click(MouseButton::Right, rect.x, y), &mut clipboard);
            tty.draw(|f| inspector.draw_dialog(f, &mut Scene::default())).unwrap();
            let delete = inspector.category_menu.as_ref().unwrap().rows[2];
            inspector.mouse(click(MouseButton::Left, delete.x, delete.y), &mut clipboard);
            if id == UNCATEGORIZED {
                inspector.key(KeyEvent::from(KeyCode::Delete), &mut clipboard);
                inspector.key(KeyEvent::from(KeyCode::End), &mut clipboard);
                assert_eq!(inspector.category_menu.as_ref().unwrap().selected, 1);
                inspector.key(KeyEvent::from(KeyCode::Enter), &mut clipboard);
            }
            assert!(inspector.category_menu.is_none() && inspector.working.modal());
            tty.draw(|f| inspector.draw_dialog(f, &mut Scene::default())).unwrap();
            let form: String = tty.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
            if id == UNCATEGORIZED {
                assert!(form.contains("Edit Category") && form.contains("Uncategorized"));
            } else {
                assert!(form.contains("Delete Category?") && form.contains("Delete “Skills”?"));
            }
            let mut scene = Scene::default();
            scene.enabled = true;
            tty.draw(|f| inspector.draw_dialog(f, &mut scene)).unwrap();
            let expected = if id == UNCATEGORIZED { "Edit Category" } else { "Delete Category?" };
            let heading = scene.menu_labels.iter().find(|label| &*label.text == expected).unwrap();
            assert_eq!((heading.scale_percent, heading.compact_heading), (168, false));
            assert_eq!(heading.rect.intersection(scene.clip), heading.rect);
            inspector.key(KeyEvent::from(KeyCode::Esc), &mut clipboard);
        }
    }
}
