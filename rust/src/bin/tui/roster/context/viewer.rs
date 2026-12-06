//! Shared viewport for the inspector paper and its expanded, wrapped reading view.
use super::*;
use crate::tui::menu::ButtonState;
use std::borrow::Cow;
use unicode_width::UnicodeWidthStr;

mod document;
pub(super) use document::Document;
mod paper;
pub(super) use paper::Paper;

pub(super) const DOCUMENT_TABS: [[&str; 3]; 3] = [
    ["Formatted", "Fmt", "F"], ["Raw Text", "Raw", "R"], ["Metadata", "Meta", "M"],
];

pub(super) enum Mark {
    Entry(usize, usize),
    Line(usize, usize),
}

pub(super) fn gutter(area: Rect, lines: Option<usize>) -> (Rect, Rect) {
    let width = lines.map_or(1, |n| n.max(1).ilog10() as u16 + 3).min(area.width.saturating_sub(1));
    (Rect::new(area.x, area.y, width, area.height),
     Rect::new(area.x + width, area.y, area.width - width, area.height))
}

pub(super) fn line_number(f: &mut Frame, gutter: Rect, y: u16, logical: usize) {
    let mut n = logical + 1;
    for x in (gutter.x..gutter.right().saturating_sub(1)).rev() {
        f.buffer_mut()[(x, y)].set_char(char::from(b'0' + (n % 10) as u8)).set_fg(LINE_NUMBER).set_bg(PAPER);
        n /= 10;
        if n == 0 { break; }
    }
}

pub(super) fn wrap_button(
    f: &mut Frame, scene: &mut Scene, area: Rect, wrap: bool, focused: bool, pointer: Option<(u16, u16)>,
) -> bool {
    let space = area.width.saturating_sub(if area.height >= view::MENU_CONTROL_HEIGHT { 2 } else { 0 });
    let label = if space >= 13 { if wrap { "Wrap on" } else { "Wrap off" } }
        else if space >= 5 { if wrap { "Wrap+" } else { "Wrap-" } }
        else if space >= 4 { "Wrap" } else { "W" };
    let shortcut = (usize::from(space) >= label.len() + 5).then_some("F8");
    super::super::roster_button(f, scene, area, label, shortcut, view::Target::Cancel,
        ButtonState::new(focused, wrap), true, pointer)
}
impl Inspector {
    pub(super) fn toggle_wrap(&mut self) {
        self.paper.restore = self.reading_mark();
        self.working.toggle_wrap();
        self.paper.follow = self.working.paper_focused();
        if !self.working.nowrap { self.horizontal = 0; }
    }
    pub(super) fn set_tab(&mut self, tab: usize) {
        self.tab = tab;
        self.focused_tab = tab;
        self.scroll = 0;
        self.horizontal = 0;
        self.paper.restore = None;
    }

    pub(super) fn pan(&mut self, right: bool) {
        self.horizontal = if right { self.horizontal.saturating_add(4).min(self.max_horizontal) }
            else { self.horizontal.saturating_sub(4) };
    }

    pub(super) fn copy_text(&self, formatted: bool) -> Cow<'_, str> {
        let Some(&node) = self.rows.get(self.row) else { return Cow::Borrowed("") };
        if formatted {
            return if self.tab == 0 && self.document.key == Some(self.document_key())
                && self.working.paper_version() == (self.document.revision, None) {
                Cow::Borrowed(&self.document.text)
            } else { Cow::Owned(Document::build(self, 0).text) };
        }
        // The stored bytes, not displayed lines or the gutter, are the clipboard authority.
        let mut items=self.entries.iter().enumerate().filter(|(i,e)|e.available && node.contains(*i,e,&self.grouping)).map(|(i,e)|self.working.paper_text(i,&e.text));
        let Some(first)=items.next() else{return Cow::Borrowed("");};
        let Some(second)=items.next() else{return Cow::Borrowed(first);};
        let mut result=String::with_capacity(first.len()+second.len()+2);
        result.push_str(first);
        for text in std::iter::once(second).chain(items) {result.push_str("\n\n");result.push_str(text);}
        Cow::Owned(result)
    }

    fn document_key(&self) -> (Option<Node>, usize, bool) {
        (self.rows.get(self.row).copied(), self.tab, self.loaded)
    }

    fn prepare_document(&mut self) {
        let key = self.document_key();
        let revision=self.working.paper_version().0;
        if self.document.key != Some(key) || self.document.revision!=revision {
            if self.document.key.is_some_and(|(node,_,_)| node != key.0) { self.horizontal = 0; }
            self.document = Document::build(self, self.tab);
            self.document.key = Some(key);
            self.document.revision=revision;
        }
    }

    fn breadcrumb(&self, f: &mut Frame, scene: &mut Scene, area: Rect) {
        if area.is_empty() { return; }
        let Some(Row(group, _)) = self.selected() else {
            menu_text(f, scene, area, "No selection", LINE_NUMBER, BG);
            return;
        };
        let (tokens, percent) = self.selected_amounts();
        let amount = match (tokens.as_ref(), percent.as_ref()) {
            ("—", _) if area.width < 42 => "tok n/a".into(),
            ("—", _) => "Tokens unavailable".into(),
            (n, _) if area.width < 42 => format!("{n} tok"),
            (n, "—") => format!("{n} tokens"),
            (n, pct) => format!("{n} tokens ({pct})"),
        };
        let width = amount.width() as u16;
        let reserve = if area.width >= width + 12 { width + 1 } else { 0 };
        let [path, count] = Layout::horizontal([Constraint::Min(1),Constraint::Length(reserve)]).areas(area);
        let path_text = self.selection_path();
        // Preserve the selected leaf when space does not permit the entire breadcrumb.
        let available = usize::from(path.width.saturating_sub(HEADING_ICON_WIDTH + 1));
        let crumb = if path_text.width() <= available { Cow::Borrowed(&*path_text) } else {
            let leaf = path_text.rsplit(" / ").next().unwrap_or(&path_text);
            Cow::Owned(view::ellipsis(&format!("… / {leaf}"), available))
        };
        category_heading(f, scene, path, &self.grouping, group, &crumb);
        if reserve > 0 { menu_text(f, scene, count, &amount, LINE_NUMBER, BG); }
    }

    fn tabs(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect) {
        let tabs = std::array::from_fn(|i| view::FooterTab {
            labels: DOCUMENT_TABS[i], available: true,
            state: ButtonState::new(self.reader_focus(1) && self.focused_tab == i, self.tab == i),
        });
        let slots: [Rect; 3] = view::joined_footer_tabs(f, scene, scene.elapsed_ms, area, tabs, |_, r| {
            self.pointer.is_some_and(|(x, y)| view::contains(r, x, y))
        });
        self.hits.extend(slots.into_iter().enumerate().filter(|(_, r)| !r.is_empty())
            .map(|(i, r)| (r, Hit::Tab(i))));
    }

    fn viewer_toolbar(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect) {
        let wrap_width = if area.width >= 44 { 15 } else { (area.width / 4).min(10) };
        let [tabs, wrap] = Layout::horizontal([Constraint::Min(0), Constraint::Length(wrap_width)]).areas(area);
        self.tabs(f, scene, tabs);
        if wrap_button(f, scene, wrap, !self.working.nowrap, self.reader_focus(14), self.pointer) {
            self.hits.push((wrap, Hit::Wrap));
        }
    }

    // A one-line reader has no spare cells for a box. Keep the text intact
    // and show the same focused fill down its leading edge instead.
    pub(super) fn compact_paper_focus(f: &mut Frame, paper: Rect) {
        if !paper.is_empty() {
            let buffer = f.buffer_mut();
            for y in paper.y..paper.bottom() { buffer[(paper.x,y)].set_bg(crate::tui::menu::FOCUSED_FILL); }
        }
    }

    pub(super) fn draw_viewer(&mut self, f: &mut Frame, scene: &mut Scene, outer: Rect, edges: [i32;4]) {
        use Constraint::{Length as L, Min as M};
        let inside = edged_panel(f, scene, outer, BG, EDGE, edges);
        let compact = inside.height < 9;
        let [crumb, tabs, paper] = Layout::vertical([L(if compact { 1 } else { 2 }), L(if compact { 1 } else { 3 }), M(1)]).areas(inside);
        self.breadcrumb(f, scene, crumb);
        if scene.enabled && !compact { view::menu_divider_at(f, scene, inside, u32::from(crumb.bottom()) * 2); }
        self.viewer_toolbar(f, scene, tabs);
        let focused = self.reader_focus(2) || self.working.inline() && self.working.is_focused(working::Action::Editor);
        let border = if focused { view::MENU_SELECTED_BORDER } else { EDGE };
        let frame = paper.height >= 4;
        let inner = if frame { edged_panel(f, scene, paper, PAPER, border, [0;4]) }
            else { f.render_widget(Block::default().style(Style::default().bg(PAPER)), paper); paper };
        self.hits.push((paper, Hit::Body));
        self.draw_reader(f, scene, inner);
        if !frame && focused { Self::compact_paper_focus(f, paper); }
    }

    fn draw_reader(&mut self, f: &mut Frame, scene: &mut Scene, inner: Rect) {
        // A projected page already indexes the actual editor buffer, so do not
        // also materialize an independently wrapped copy just to size its gutter.
        let projected = self.tab < 2 && (self.task_id.is_some() && self.runtime.basis.is_none() || self.tab == 1 && self.runtime.basis.is_some())
            && self.items().next().is_some() && self.items().all(|e| e.available && !e.truncated);
        if !projected { self.prepare_document(); }
        let numbered = if projected { self.tab == 1 } else { self.document.numbered };
        let split = |lines| gutter(inner, numbered.then_some(lines));
        let (mut gutter, mut available) = split(if projected { self.paper.lines() } else { self.document.line_count() });
        let viewport = if projected {
            let mut v = self.paper_viewport(available);
            let actual = split(self.paper.lines());
            if actual.0.width != gutter.width {
                (gutter, available) = actual;
                v = self.paper_viewport(available);
            }
            v
        } else {
            self.paper.clear_content();
            self.document.viewport(available, !self.working.nowrap, &mut self.scroll)
        };
        self.restore_mark();
        self.paper.area = viewport.text;
        if projected {
            self.draw_paper(f, scene, viewport.text, numbered.then_some(gutter));
        } else {
            self.max_horizontal = if self.working.nowrap { self.document.widest.saturating_sub(viewport.text.width.into()) } else { 0 };
            self.horizontal = self.horizontal.min(self.max_horizontal);
            self.paint_rows(f, viewport.text, numbered.then_some(gutter), usize::from(viewport.text.height));
        }
        self.paper.rails.draw(f, viewport, self.max_horizontal, self.max_scroll, self.horizontal, self.scroll);
    }

    pub(super) fn draw_expanded(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect) {
        use Constraint::{Length as L, Min as M};
        let inside = panel(f, scene, area, PAPER, if self.reader_focus(2) { view::MENU_SELECTED_BORDER } else { EDGE });
        let keys_width = inside.width.saturating_sub(8);
        let hint = if self.find.is_some() { "Enter: next · Shift+Enter: previous · Esc: close Find" }
            else if keys_width >= 76 { "PgUp/PgDn: scroll · F8: wrap · Ctrl+F: find · G: line · Esc: return" }
            else if keys_width >= 24 { "F8: wrap · Esc: return" } else { "Esc: return" };
        let hint_rows = crate::tui::keycaps::hint_rows(hint, keys_width).max(1);
        let [heading, tabs, body, footer] = Layout::vertical([L(1), L(if inside.height >= 16 { 3 } else { 1 }), M(0), L(hint_rows)]).areas(inside);
        self.breadcrumb(f, scene, heading);
        self.viewer_toolbar(f, scene, tabs);
        if self.find.is_some() { self.draw_find(f, scene, body); }
        else {
            self.draw_reader(f, scene, body);
            self.hits.push((self.paper.area, Hit::Body));
        }
        let [close, keys] = Layout::horizontal([L(8), M(1)]).areas(footer);
        self.draw_action(f, scene, close, InspectorAction::Close, "Close");
        if let Some(q) = &self.jump {
            text(f, keys, &format!("Line: {q}▏"), LILAC, BG);
        } else if !self.notice.is_empty() { text(f, keys, &self.notice, LILAC, BG); }
        else if self.page == Page::Live && self.runtime.basis != Some("Live OMP context") && let Some(panel) = &self.owner_panel {
            text(f, keys, panel.status(), LINE_NUMBER, BG);
        }
        else { crate::tui::keycaps::draw_scene_hint(f, scene, keys, hint); }
    }

    fn paint_rows(&mut self, f: &mut Frame, area: Rect, gutter: Option<Rect>, slots: usize) {
        let height = self.document.height();
        self.max_scroll = height.saturating_sub(slots);
        self.scroll = self.scroll.min(self.max_scroll);
        for y in 0..slots.min(height.saturating_sub(self.scroll)) {
            let (logical, gap, bytes) = self.document.clip(self.scroll + y, self.horizontal, area.width.into());
            if let Some(g) = gutter.filter(|_| self.document.first_segment(self.scroll + y)) {
                line_number(f, g, area.y + y as u16, logical);
            }
            // SIXEL and native selectable characters share the same clipped and styled row.
            let mut run = |rect: Rect, value: &str, color| {
                if rect.width == 0 || value.is_empty() { return; }
                f.buffer_mut().set_stringn(rect.x, area.y + y as u16, value, usize::from(rect.width), Style::default().fg(color).bg(PAPER));
            };
            let mut x = area.x + gap as u16;
            self.document.paint(logical, bytes, |value, ink| {
                run(Rect::new(x, area.y, area.right().saturating_sub(x), area.height), value, ink);
                x += value.width() as u16;
            });
        }
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn wrap_and_raw_share_active_fill_and_label_palette_even_when_focused_or_hovered() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "Owner".into());
        v.set_tab(1);
        let mut terminal = Terminal::new(TestBackend::new(64, 3)).unwrap();
        for graphics in [false, true] {
            for height in [1, 3] {
                for (focus, hovered) in [(0, false), (14, false), (14, true)] {
                    v.focus = focus;
                    v.pointer = hovered.then_some((63, 0));
                    v.hits.clear();
                    let mut scene = Scene::default();
                    scene.enabled = graphics;
                    terminal.draw(|f| v.viewer_toolbar(f, &mut scene, Rect::new(0, 0, 64, height))).unwrap();
                    let raw = v.hits.iter().find(|(_, h)| *h == Hit::Tab(1)).unwrap().0;
                    let wrap = v.hits.iter().find(|(_, h)| *h == Hit::Wrap).unwrap().0;
                    assert_eq!(v.hits.len(), 4, "three document tabs and Wrap");
                    assert_eq!(wrap.right(), 64);
                    let b = terminal.backend().buffer();
                    let y = height / 2;
                    let locate = |rect: Rect, initial: &str| (rect.x..rect.right()).find(|&x| b[(x, y)].symbol() == initial).unwrap();
                    let raw_ink = &b[(locate(raw, "R"), y)];
                    let start = locate(wrap, "W");
                    let gradient = view::standard_hover_line("Wrap on", scene.elapsed_ms);
                    for (i, span) in gradient.spans.iter().enumerate() {
                        let ink = &b[(start + i as u16, y)];
                        assert_eq!(ink.bg, raw_ink.bg);
                        assert_eq!(ink.fg, if hovered { span.style.fg.unwrap() } else { raw_ink.fg });
                    }
                    if graphics && height == 3 {
                        let button = |x| scene.buttons.iter().find(|button| button.rect.x == x).unwrap();
                        assert_eq!(button(wrap.x).background, button(raw.x).background);
                        assert_eq!(button(wrap.x).border, button(raw.x).border);
                    }
                }
            }
        }
        let mut c = Clipboard::Memory(String::new());
        v.focus = 1;
        v.focused_tab = 2; // Every document tab is its own stop. Wrap follows Metadata.
        v.key(KeyEvent::from(KeyCode::Tab), &mut c);
        assert_eq!(v.focus, 14);
        v.key(KeyEvent::from(KeyCode::BackTab), &mut c);
        assert_eq!(v.focus, 1);
    }

    #[test]
    fn presentation_and_action_hover_do_not_activate_or_move_focus() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "Owner".into());
        let mut clipboard = Clipboard::Memory(String::new());
        let mut terminal = Terminal::new(TestBackend::new(64, 8)).unwrap();
        let mut scene = Scene::default();
        let mut render = |v: &mut Inspector, expected: Option<(&str, Rect)>| {
            v.hits.clear();
            terminal.draw(|f| {
                v.tabs(f, &mut scene, Rect::new(0, 0, 64, 3));
                v.draw_action(f, &mut scene, Rect::new(0, 4, 16, 3), InspectorAction::CopyRaw, "Copy Raw");
            }).unwrap();
            if let Some((label, rect)) = expected {
                let y = rect.y + rect.height / 2;
                let buffer = terminal.backend().buffer();
                let start = (rect.x..rect.right()).find(|&x| label.starts_with(buffer[(x, y)].symbol())).unwrap();
                let colors = view::standard_hover_line(label, scene.elapsed_ms);
                for (i, span) in colors.spans.iter().enumerate() {
                    assert_eq!(buffer[(start + i as u16, y)].fg, span.style.fg.unwrap());
                }
            }
        };
        let mouse = |kind, x, y| MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE };
        render(&mut v, None);
        let formatted = v.hits.iter().find(|(_, h)| *h == Hit::Tab(0)).unwrap().0;
        let copy = v.hits.iter().find(|(_, h)| *h == Hit::Action(InspectorAction::CopyRaw)).unwrap().0;
        for (label, rect) in [("Formatted", formatted), ("Copy Raw", copy)] {
            v.mouse(mouse(MouseEventKind::Moved, rect.x, rect.y), &mut clipboard);
            assert!(v.animation_active());
            render(&mut v, Some((label, rect)));
            assert_eq!((v.focus, v.tab), (0, 1));
        }
        v.mouse(mouse(MouseEventKind::Moved, formatted.right(), formatted.y), &mut clipboard);
        assert!(v.animation_active());
        v.mouse(mouse(MouseEventKind::Down(MouseButton::Left), formatted.right(), formatted.y), &mut clipboard);
        assert_eq!((v.focus, v.focused_tab, v.tab), (1, 1, 1), "the shared seam belongs to Raw Text");
        v.mouse(mouse(MouseEventKind::Down(MouseButton::Left), formatted.x, formatted.y), &mut clipboard);
        assert_eq!((v.focus, v.focused_tab, v.tab), (1, 0, 0));
        v.key(KeyEvent::from(KeyCode::Right), &mut clipboard);
        assert_eq!((v.focused_tab, v.tab), (1, 0));
        v.key(KeyEvent::from(KeyCode::Enter), &mut clipboard);
        assert_eq!(v.tab, 1);
        v.mouse(mouse(MouseEventKind::Down(MouseButton::Left), copy.x, copy.y), &mut clipboard);
        assert_eq!((v.focus, v.pressed_action), (5, Some(InspectorAction::CopyRaw)));
        v.clear_button_press();
        assert_eq!(v.pressed_action, None);
    }
}
