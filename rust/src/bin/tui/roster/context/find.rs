//! Read-only Find across this inspector's disclosed sources. Hits store ranges in
//! original UTF-8, never document scroll positions or indices into visible rows.
use super::*;
use crate::tui::input::Input;
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

mod catalog;
mod passage;
#[cfg(test)]
mod tests;
pub(super) use catalog::Public;
use catalog::Source;

struct FieldMatches {
    source: Source,
    identity: (Option<Uuid>, Source),
    first: usize,
    ranges: Vec<Range<usize>>,
}

// Literal, case-insensitive substring search. KMP keeps repetitive requests
// linear; the small ring maps lowercase expansions back to complete source chars.
struct Needle { chars: Vec<char>, prefix: Vec<usize>, starts: Vec<usize> }
fn fold(c: char) -> impl Iterator<Item = char> {
    c.to_lowercase().map(|c| if c == 'ς' { 'σ' } else { c })
}
impl Needle {
    fn new(query: &str) -> Self {
        let chars: Vec<_> = query.chars().flat_map(fold).collect();
        let mut prefix = vec![0; chars.len()];
        let mut n = 0;
        for i in 1..chars.len() {
            while n > 0 && chars[n] != chars[i] { n = prefix[n - 1]; }
            n += usize::from(chars[n] == chars[i]); prefix[i] = n;
        }
        Self { starts: vec![0; chars.len()], chars, prefix }
    }
    fn ranges(&mut self, source: &str) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        let (mut n, mut slot) = (0,0);
        for (at, c) in source.char_indices() {
            for unit in fold(c) {
                self.starts[slot] = at; slot += 1;
                if slot == self.chars.len() { slot = 0; }
                while n > 0 && self.chars[n] != unit { n = self.prefix[n - 1]; }
                n += usize::from(self.chars[n] == unit);
                if n == self.chars.len() {
                    ranges.push(self.starts[slot]..at + c.len_utf8());
                    n = 0; break;
                }
            }
        }
        ranges
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) enum Cursor { #[default] Query, Steps, Outside }

#[derive(Default)]
pub(super) struct Find {
    input: Input,
    pub(super) cursor: Cursor,
    overlay: Rect,
    input_box: Rect,
    count_box: Rect,
    public: Vec<Public>,
    fields: Vec<FieldMatches>,
    current: usize,
    total: usize,
    dirty: bool,
    working: Option<(Uuid, i64, Option<(Uuid,u64)>, bool)>,
}
impl Find {
    pub(super) fn click_overlay(&mut self, m: MouseEvent) -> bool {
        if !view::contains(self.overlay, m.column, m.row) { return false; }
        if m.kind == MouseEventKind::Down(MouseButton::Left) {
            if view::contains(self.input_box, m.column, m.row) { self.cursor = Cursor::Query; }
            if self.total != 0 && view::contains(self.count_box, m.column, m.row) {
                self.cursor = Cursor::Steps;
            }
        }
        true // Never let a click through the Find passage reach the document below.
    }
    pub(super) fn click_step(&mut self, forward: bool) {
        self.cursor = Cursor::Steps;
        self.step(forward);
    }
    pub(super) fn slots(&self) -> impl Iterator<Item = (Rect, Cursor)> + Clone + '_ {
        [(self.input_box, Cursor::Query), (self.count_box, Cursor::Steps)].into_iter()
            .filter(|(r,c)| !r.is_empty() && (*c != Cursor::Steps || self.total != 0))
    }
    pub(super) fn edits_arrow(&self, key: KeyEvent) -> bool {
        self.cursor == Cursor::Query && match key.code {
            KeyCode::Left => self.input.selection().is_some() || self.input.cursor > 0,
            KeyCode::Right => self.input.selection().is_some() || self.input.text.chars().nth(self.input.cursor).is_some(),
            _ => false,
        }
    }
    pub(super) fn invalidate(&mut self) {
        self.dirty = true;
    }
    pub(super) fn step(&mut self, forward: bool) {
        if self.total == 0 { return; }
        self.current = if forward { (self.current + 1) % self.total }
            else if self.current == 0 { self.total - 1 } else { self.current - 1 };
    }
    fn active(&self) -> Option<(&FieldMatches, usize)> {
        let n = self.fields.partition_point(|field| field.first <= self.current).checked_sub(1)?;
        let field = &self.fields[n]; Some((field, self.current - field.first))
    }
    fn rebuild(&mut self, view: &Inspector, preserve: bool) {
        let previous = self.active().filter(|_| preserve)
            .map(|(field, n)| (field.identity, field.ranges[n].start));
        self.dirty = false; self.fields.clear(); self.current = 0; self.total = 0;
        if self.input.text.is_empty() && self.cursor == Cursor::Steps { self.cursor = Cursor::Query; }
        if self.input.text.is_empty() { return; }
        let mut needle = Needle::new(&self.input.text);
        catalog::visit(view, &self.public, |source| {
            let ranges = needle.ranges(source.text(view, &self.public));
            if ranges.is_empty() { return; }
            let first = self.total; self.total += ranges.len();
            let identity = source.identity(view, &self.public);
            if let Some((_, start)) = previous.filter(|(key,_)| *key == identity)
                && let Ok(n) = ranges.binary_search_by_key(&start, |r| r.start) {
                self.current = first + n;
            }
            self.fields.push(FieldMatches { source, identity, first, ranges });
        });
        if self.total == 0 && self.cursor == Cursor::Steps { self.cursor = Cursor::Query; }
    }
}

impl Inspector {
    pub(super) fn refresh_find(&mut self, tasks: &[Task]) {
        let Some(mut find) = self.find.take() else { return };
        let working = self.working.find_version();
        let mut changed = find.working != working;
        find.working = working;
        let mut count = 0;
        if self.runtime.basis.is_none() && self.task_id.is_some() {
            for t in tasks.iter().filter(|t| self.owner.matches_task(t)) {
                if let Some(old) = find.public.get_mut(count) {
                    if !old.unchanged(t) { *old = Public::new(t); changed = true; }
                } else { find.public.push(Public::new(t)); changed = true; }
                count += 1;
            }
        }
        if find.public.len() != count { find.public.truncate(count); changed = true; }
        if changed || find.dirty { find.rebuild(self, true); }
        self.find = Some(find);
    }
    pub(super) fn find_paste(&mut self, text: &str) {
        if let Some(mut find) = self.find.take() {
            find.input.insert(text, usize::MAX, false); find.cursor = Cursor::Query;
            find.rebuild(self, false); self.find = Some(find);
        }
    }
    pub(super) fn find_key(&mut self, key: KeyEvent) -> bool {
        let shortcut = matches!(key.code, KeyCode::Char('f' | 'F'))
            && key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT);
        if shortcut && !self.working.modal() && !self.working.original_under_dialog() && !self.working.writing() {
            self.jump = None; self.notice.clear();
            let find = self.find.get_or_insert_with(Find::default);
            find.cursor = Cursor::Query;
            find.input.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), usize::MAX, false);
            return true;
        }
        let Some(mut find) = self.find.take() else { return false };
        if find.cursor == Cursor::Outside && (key.code == KeyCode::Enter || view::selector_adjustment(key).is_some()) {
            return false; // Explicit activation leaves Find, just like clicking the control.
        }
        if find.cursor == Cursor::Steps && let Some(forward) = view::selector_adjustment(key) {
            find.step(forward);
            self.find = Some(find);
            return true;
        }
        match key.code {
            KeyCode::Esc => return true,
            KeyCode::Enter => find.step(!key.modifiers.contains(KeyModifiers::SHIFT)),
            _ => {
                let edit = matches!(key.code, KeyCode::Backspace | KeyCode::Delete) || matches!(key.code, KeyCode::Char(_))
                    && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                if find.input.key(key, usize::MAX, false) {
                    find.cursor = Cursor::Query;
                    if edit { find.rebuild(self, false); }
                }
            }
        }
        self.find = Some(find); true
    }
    pub(super) fn draw_find(&mut self, f: &mut Frame, scene: &mut Scene, outer: Rect) {
        let Some(find) = &self.find else { return };
        let inside = if outer.height > 4 && outer.width > 22 { panel(f, scene, outer, PAPER, EDGE) } else { outer };
        let [bar, crumb, body] = Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Min(0)]).areas(inside);
        let index = if find.total == 0 { 0 } else { find.current + 1 };
        let count = format!("{index}/{}", find.total);
        let n = count.len() as u16;
        let [input, prev, number, next] = Layout::horizontal([Constraint::Min(1), Constraint::Length(2), Constraint::Length(n), Constraint::Length(2)]).areas(bar);
        let icon_width = if scene.enabled { 2 } else { 1 };
        let [icon, space, label, query] = Layout::horizontal([Constraint::Length(icon_width), Constraint::Length(1), Constraint::Length(6), Constraint::Min(0)]).areas(input);
        let query_bg = if find.cursor == Cursor::Query { crate::tui::menu::FOCUSED_FILL } else { PAPER };
        heading_icon(f, scene, icon, Some(IconKind::Search), "⌕", LILAC, query_bg);
        text(f, space, " ", LILAC, query_bg); text(f, label, "Find: ", LILAC, query_bg);
        draw_input(f, query, &find.input, find.cursor == Cursor::Query);
        let nav_bg = if find.cursor == Cursor::Steps { crate::tui::menu::FOCUSED_FILL } else { PAPER };
        let ink = if find.total == 0 { LINE_NUMBER } else { LILAC };
        text(f, prev, "< ", ink, nav_bg); text(f, number, &count, FG, nav_bg); text(f, next, " >", ink, nav_bg);
        if find.total > 0 { self.hits.extend([(prev, Hit::FindStep(false)), (next, Hit::FindStep(true))]); }
        if !find.dirty && let Some((field, active)) = find.active() {
            let mut path = field.source.breadcrumb(self, &find.public);
            path.retain(|c| !c.is_control());
            text(f, crumb, &path, LINE_NUMBER, PAPER);
            passage::draw(f, body, field.source.text(self, &find.public), &field.ranges, active);
        } else {
            let scope = if self.page == Page::Live { "Disclosed text · selected OMP session" }
                else if self.runtime.basis.is_some() { "Disclosed text · selected authorized task" }
                else if matches!(self.owner, Owner::Task{..}) { "Disclosed text · pinned task" } else { "Disclosed text · this agent’s tasks" };
            text(f, crumb, scope, LINE_NUMBER, PAPER);
            if !find.input.text.is_empty() { text(f, body, "No matches", FG, PAPER); }
        }
        if let Some(find) = &mut self.find {
            find.overlay = outer;
            find.input_box = input;
            find.count_box = [prev, number, next].into_iter().filter(|r| !r.is_empty()).reduce(|a,b| a.union(b)).unwrap_or_default();
        }
    }
}

fn draw_input(f: &mut Frame, area: Rect, input: &Input, focused: bool) {
    if area.is_empty() { return; }
    let bg = if focused { crate::tui::menu::FOCUSED_FILL } else { PAPER };
    f.render_widget(Block::default().style(Style::default().bg(bg)), area);
    let cursor = input.text.char_indices().nth(input.cursor).map_or(input.text.len(), |(i,_)| i);
    let (left,right) = input.text.split_at(cursor);
    let mut start = left.len(); let mut room = usize::from(area.width.saturating_sub(1));
    use unicode_segmentation::UnicodeSegmentation;
    for (i,g) in left.grapheme_indices(true).rev() {
        let Some(rest) = room.checked_sub(g.width()) else { break }; room = rest; start = i;
    }
    let style = Style::default().fg(FG).bg(if input.selection().is_some() { ACTIVE } else { bg });
    let (x,_) = f.buffer_mut().set_stringn(area.x, area.y, &left[start..], area.width.into(), style);
    let x = if focused && x < area.right() { f.buffer_mut()[(x,area.y)].set_char('▏').set_fg(LILAC).set_bg(bg); x + 1 } else { x };
    if x < area.right() { f.buffer_mut().set_stringn(x, area.y, right, usize::from(area.right()-x), style); }
}
