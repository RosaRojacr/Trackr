//! The two tabs project one Input. Display spans cannot write back to it.
use super::*;
use crate::tui::menu;
use super::super::markdown::{self, InlineKind};
use ratatui::{style::Modifier, text::{Line, Span}};
use std::{collections::VecDeque, ops::Range};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const HISTORY: usize = 128;
const CODE: Color = Color::Rgb(173, 201, 161);
type Caret = (usize, Option<usize>);
type LayoutKey = (usize, bool, Option<usize>, u64);

struct Edit {
    start: usize,
    removed: String,
    inserted: String,
    before: Caret,
    after: Caret,
}

pub(in super::super) struct Editor {
    pub entry: Uuid,
    pub input: Input,
    pub(in super::super) generation: u64,
    pub(in super::super) inline: bool,
    active_line: Option<(u64, usize, usize)>,
    pub(super) limit: usize,
    undo: VecDeque<Edit>,
    redo: Vec<Edit>,
    projection: Projection,
    layout_key: Option<LayoutKey>,
    measure: Option<(LayoutKey, usize, usize)>,
    first: usize,
    column: Option<usize>,
    viewport: Rect,
    follow: bool,
    drag: bool,
    horizontal: usize,
    widest: usize,
    rails: scrollbar::Rails,
    click: Option<(Instant,u16,u16)>,
}

impl Editor {
    pub(in super::super) fn new(entry: Uuid, saved: Option<&str>, limit: usize) -> Self {
        Self {
            entry, input: Input::new(saved.unwrap_or("")), limit,
            generation: 0, inline: false, active_line: None,
            undo: VecDeque::new(), redo: Vec::new(), projection: Projection::default(),
            layout_key: None, first: 0, column: None, viewport: Rect::default(), follow: true, drag: false,
            measure: None, horizontal: 0, widest: 0, rails: scrollbar::Rails::default(), click: None,
        }
    }
    /// Projection::hit returns the first scalar of the displayed grapheme,
    /// the same coordinate used by Input (not a UTF-8 byte or terminal cell).
    pub(in super::super) fn point_scalar(&mut self, at: usize) {
        self.input.place_text_position(at, None);
        // The press was handled by the reading projection. The following drag
        // and release still belong to that same press, now inside the editor.
        self.drag = true;
        self.column = None;
        self.follow();
    }

    pub(in super::super) fn open_inline(&mut self, first: usize, horizontal: usize) {
        self.inline = true;
        self.first = first;
        self.horizontal = horizontal;
    }

    fn projection_key(&mut self, formatted: bool, focused: bool, width: usize) -> LayoutKey {
        // Syntax on the caret line stays visible so it can be directly edited.
        let active = (formatted && focused).then(|| {
            let cursor = self.input.cursor;
            if let Some((generation, pos, start)) = self.active_line && generation == self.generation && pos == cursor { return start; }
            let at = byte(&self.input.text, cursor);
            let start = self.input.text[..at].rfind('\n').map_or(0, |i| i + 1);
            self.active_line = Some((self.generation, cursor, start));
            start
        });
        (width.max(1), formatted, active, self.generation)
    }

    fn layout(&mut self, key: LayoutKey) {
        if self.layout_key != Some(key) {
            self.projection.build(&self.input.text, key.0, key.1, key.2);
            self.widest=self.projection.widest();
            self.layout_key = Some(key);
        }
    }

    pub(super) fn follow(&mut self) {
        self.follow = true;
    }

    fn layout_viewport(&mut self, area: Rect, formatted: bool, focused: bool, wrap: bool) -> scrollbar::Viewport {
        let mut key = self.projection_key(formatted, focused, if wrap { area.width.into() } else { usize::MAX });
        let (_, columns, rows) = match self.measure {
            Some(m) if m.0 == key => m,
            _ => {
                self.layout(key);
                *self.measure.insert((key, self.widest, self.projection.height()))
            }
        };
        let viewport = scrollbar::Viewport::new(area, columns, rows, wrap);
        let area = viewport.text;
        if wrap { key.0 = usize::from(area.width.max(1)); }
        self.layout(key);
        viewport
    }

    pub(in super::super) fn draw(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect, formatted: bool, focused: bool, wrap: bool) {
        let split = |lines| if formatted { (Rect::default(), area) } else { viewer::gutter(area, Some(lines)) };
        let (mut gutter, content) = split(self.projection.logical_count());
        let mut viewport = self.layout_viewport(content, formatted, focused, wrap);
        let (updated, content) = split(self.projection.logical_count());
        if gutter.width != updated.width {
            gutter = updated;
            viewport = self.layout_viewport(content, formatted, focused, wrap);
        }
        let area = viewport.text;
        self.viewport = area;
        let caret = self.projection.position(self.input.cursor);
        let selection = self.input.selection();
        let width=usize::from(area.width);
        let max = if wrap { 0 } else { self.widest.saturating_sub(width) };
        if focused && self.follow {self.horizontal=self.horizontal.clamp(caret.1.saturating_sub(width.saturating_sub(1)),caret.1);}
        self.horizontal=self.horizontal.min(max);
        if focused { scene.native_text = area; }
        if let Some(cursor) = menu::editor_viewport(f.buffer_mut(), area, self.projection.rows.len(), (caret.0,caret.1.saturating_sub(self.horizontal)),
            focused, &mut self.first, self.follow, Style::default().fg(FG).bg(PAPER),
            |row| self.projection.slice(row, &self.input.text, selection,self.horizontal,width)) {
            if (self.horizontal..=self.horizontal+width).contains(&caret.1) { f.set_cursor_position(cursor); }
        }
        if !gutter.is_empty() {
            for (y, row) in (self.first..self.projection.height()).take(area.height.into()).enumerate() {
                if let Some(line) = self.projection.line_start(row) {
                    viewer::line_number(f, gutter, area.y + y as u16, line);
                }
            }
        }
        self.rails.draw(f, viewport, max, self.projection.height().saturating_sub(area.height.into()), self.horizontal, self.first);
    }

    pub(in super::super) fn replace_selection(&mut self, value: &str) -> Result<(), &'static str> {
        if value.is_empty() { return Ok(()); }
        let (a, b) = self.input.selection().unwrap_or((self.input.cursor, self.input.cursor));
        self.replace(a..b, value)
    }

    fn replace(&mut self, range: Range<usize>, value: &str) -> Result<(), &'static str> {
        self.record(range, value, |input, range| input.replace_exact(range.start, range.end, value))
    }

    pub(super) fn validate_text(value: &str) -> Result<(), &'static str> {
        if value.chars().any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t')) {
            return Err("Use UTF-8 text. The only control characters allowed are tabs and line breaks.");
        }
        Ok(())
    }

    fn record(&mut self, range: Range<usize>, value: &str, apply: impl FnOnce(&mut Input, Range<usize>)) -> Result<(), &'static str> {
        Self::validate_text(value)?;
        let bytes = byte(&self.input.text, range.start)..byte(&self.input.text, range.end);
        if self.input.text.len() - bytes.len() + value.len() > self.limit {
            return Err("This draft is full. Shorten this entry or another one.");
        }
        if self.input.text[bytes.clone()] == *value {
            self.input.place_text_position(range.end, None);
        } else {
            let before = self.input.text_position();
            let removed = self.input.text[bytes].to_owned();
            apply(&mut self.input, range.clone());
            self.generation += 1;
            if self.undo.len() == HISTORY { self.undo.pop_front(); }
            self.undo.push_back(Edit { start: range.start, removed, inserted: value.into(), before, after: self.input.text_position() });
            self.redo.clear();
        }
        self.column = None;
        self.follow();
        Ok(())
    }

    fn undo(&mut self, redo: bool) {
        let (edit, from, to, pose) = if redo {
            let Some(edit) = self.redo.pop() else { return; };
            let count = edit.removed.chars().count();
            let pose = edit.after;
            (edit, count, true, pose)
        } else {
            let Some(edit) = self.undo.pop_back() else { return; };
            let count = edit.inserted.chars().count();
            let pose = edit.before;
            (edit, count, false, pose)
        };
        self.input.replace_exact(edit.start, edit.start + from, if to { &edit.inserted } else { &edit.removed });
        self.generation += 1;
        self.input.place_text_position(pose.0, pose.1);
        if redo { self.undo.push_back(edit); } else { self.redo.push(edit); }
        self.column = None;
        self.follow();
    }

    pub(in super::super) fn key(&mut self, key: KeyEvent, formatted: bool, clipboard: &mut Clipboard) -> Result<(), String> {
        if let Some(control) = control(key) {
            match control {
                'a' => {
                    self.input.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), usize::MAX, true);
                    self.follow();
                    return Ok(());
                }
                'c' | 'x' => {
                    if let Some((start, end)) = self.input.selection() {
                        let src = &self.input.text;
                        clipboard.copy(&src[byte(src, start)..byte(src, end)])?;
                        if control == 'x' { self.replace(start..end, "")?; }
                    }
                    return Ok(());
                }
                'v' => return self.replace_selection(&clipboard.paste()?).map_err(Into::into),
                'z' | 'y' => {
                    self.undo(control == 'y' || key.modifiers.contains(KeyModifiers::SHIFT));
                    return Ok(());
                }
                _ => {}
            }
        }
        let (cursor, anchor) = self.input.text_position();
        let selection = self.input.selection();
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let src = &self.input.text;
        let current = byte(src, cursor);
        let move_to = match key.code {
            KeyCode::Left | KeyCode::Right => {
                let right = key.code == KeyCode::Right;
                if let Some((a, b)) = selection.filter(|_| !shift && !ctrl) {
                    if right { b } else { a }
                } else {
                    src[..adjacent(src, current, right, ctrl)].chars().count()
                }
            }
            KeyCode::Home => if ctrl { 0 } else { src[..src[..current].rfind('\n').map_or(0, |i| i + 1)].chars().count() },
            KeyCode::End => if ctrl { src.chars().count() } else {
                let end = current + src[current..].find('\n').unwrap_or(src.len() - current);
                src[..end].strip_suffix('\r').unwrap_or(&src[..end]).chars().count()
            },
            KeyCode::Backspace | KeyCode::Delete => {
                let other = src[..adjacent(src, current, key.code == KeyCode::Delete, ctrl)].chars().count();
                let (a, b) = selection.unwrap_or((cursor.min(other), cursor.max(other)));
                return self.replace(a..b, "").map_err(Into::into);
            }
            KeyCode::Char(_) | KeyCode::Enter if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) => {
                let mut buf = [0; 4];
                let value = match key.code { KeyCode::Char(c) => c.encode_utf8(&mut buf), _ => "\n" };
                let (a, b) = selection.unwrap_or((cursor, cursor));
                return self.record(a..b, value, |input, _| { input.key(key, usize::MAX, true); }).map_err(Into::into);
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                let layout = self.projection_key(formatted, true, self.layout_key.map_or(usize::MAX, |k| k.0));
                self.layout(layout);
                let (row, column) = self.projection.position(cursor);
                let distance = if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                    usize::from(self.viewport.height).saturating_sub(1).max(1)
                } else { 1 };
                let down = matches!(key.code, KeyCode::Down | KeyCode::PageDown);
                let last = self.projection.rows.len() - 1;
                let to = if down { row.saturating_add(distance).min(last) } else { row.saturating_sub(distance) };
                let column = *self.column.get_or_insert(column);
                let pos = if to == row && shift {
                    if down { self.input.text.chars().count() } else { 0 }
                } else if to == row { cursor } else { self.projection.hit(to, column) };
                self.input.place_text_position(pos, shift.then_some(anchor.unwrap_or(cursor)));
                self.follow();
                return Ok(());
            }
            _ => return Ok(()),
        };
        self.input.place_text_position(move_to, shift.then_some(anchor.unwrap_or(cursor)));
        self.column = None;
        self.follow();
        Ok(())
    }

    pub(in super::super) fn mouse(&mut self, mouse: MouseEvent, formatted: bool) -> bool {
        if self.rails.mouse(mouse, &mut self.horizontal, &mut self.first) { self.follow = false; return true; }
        let inside = view::contains(self.viewport, mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if inside => self.drag = true,
            MouseEventKind::Drag(MouseButton::Left) if self.drag => {},
            MouseEventKind::Up(MouseButton::Left) if self.drag => { self.drag = false; return true; }
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight if inside => {
                self.horizontal = if mouse.kind == MouseEventKind::ScrollLeft {
                    self.horizontal.saturating_sub(4)
                } else { self.horizontal.saturating_add(4).min(self.widest.saturating_sub(self.viewport.width.into())) };
                self.follow = false;
                return true;
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp if inside => {
                self.first = if mouse.kind == MouseEventKind::ScrollDown { self.first.saturating_add(3) } else { self.first.saturating_sub(3) };
                self.follow = false;
                return true;
            }
            _ => return false,
        }
        // Use the projection the user clicked, including any hidden Markdown.
        if self.projection.rows.is_empty() { return false; }
        let (caret, anchor) = self.input.text_position();
        let extending = matches!(mouse.kind, MouseEventKind::Drag(_)) || mouse.modifiers.contains(KeyModifiers::SHIFT);
        let row = self.first + usize::from(mouse.row.saturating_sub(self.viewport.y));
        if !formatted && mouse.kind==MouseEventKind::Down(MouseButton::Left) {
            let now=Instant::now();
            if self.click.is_some_and(|(t,x,y)| x==mouse.column && y==mouse.row && now.duration_since(t)<Duration::from_millis(500)) && row<self.projection.height() {
                let (a,b)=self.projection.bounds(row);self.input.place_text_position(b,Some(a));
                self.click=None;self.drag=false;self.follow=false;return true;
            }
            self.click=Some((now,mouse.column,mouse.row));
        }
        let pos = self.projection.hit(row, self.horizontal+usize::from(mouse.column.saturating_sub(self.viewport.x)));
        self.input.place_text_position(pos, Some(if extending { anchor.unwrap_or(caret) } else { pos }));
        self.column = None;
        self.follow();
        true
    }
}

pub(in super::super) fn control(key: KeyEvent) -> Option<char> {
    let KeyCode::Char(c) = key.code else { return None; };
    if ('\u{1}'..='\u{1a}').contains(&c) { return char::from_u32(c as u32 + 96); }
    key.modifiers.contains(KeyModifiers::CONTROL).then(|| c.to_ascii_lowercase())
}

fn byte(text: &str, offset: usize) -> usize {
    text.char_indices().nth(offset).map_or(text.len(), |(i, _)| i)
}

fn adjacent(text: &str, at: usize, right: bool, word: bool) -> usize {
    if word {
        return if right {
            text[at..].split_word_bound_indices().find(|(_, s)| s.chars().any(|c| !c.is_whitespace()))
                .map_or(text.len(), |(i, s)| at + i + s.len())
        } else {
            text[..at].split_word_bound_indices().rev().find(|(_, s)| s.chars().any(|c| !c.is_whitespace()))
                .map_or(0, |(i, _)| i)
        };
    }
    if right { at + text[at..].graphemes(true).next().map_or(0, str::len) }
    else { text[..at].grapheme_indices(true).next_back().map_or(0, |(i, _)| i) }
}

#[derive(Default)]
pub(in super::super) struct Projection {
    glyphs: Vec<Glyph>,
    rows: Vec<Row>,
}
struct Glyph { bytes: Range<usize>, start: usize, end: usize, col: usize, width: usize, paint: Style, alternate: Option<&'static str> }
struct Row { line: usize, start: usize, end: usize, glyphs: Range<usize> }

impl Projection {
    pub(in super::super) fn build(&mut self, text: &str, width: usize, formatted: bool, active: Option<usize>) {
        self.glyphs.clear();
        self.rows.clear();
        let mut absolute = 0;
        let mut source = 0;
        let mut fence = None;
        for (logical, physical) in text.split('\n').enumerate() {
            let reveal = active == Some(absolute);
            let ending = physical.strip_suffix('\r').filter(|_| absolute + physical.len() < text.len());
            let line = ending.unwrap_or(physical);
            let base = Style::default().fg(FG);
            let mut marks = Vec::new();
            let mut line_style = base;
            if formatted {
                if let Some((ticks, info)) = markdown::fence(line) {
                    if fence.is_none() { fence = Some(ticks); }
                    else if info.is_empty() && fence.is_some_and(|start| ticks >= start) { fence = None; }
                    line_style = base.fg(LINE_NUMBER);
                } else if fence.is_some() {
                    line_style = base.fg(CODE);
                } else {
                    let dim = base.fg(LINE_NUMBER);
                    if let Some(prefix) = markdown::heading(line) {
                        line_style = base.fg(LILAC).add_modifier(Modifier::BOLD);
                        marks.push((0..prefix, dim, (!reveal).then_some("")));
                    } else if line.starts_with("- ") || line.starts_with("* ") || line.starts_with("+ ") {
                        marks.push((0..1, base.fg(LILAC), (!reveal).then_some("•")));
                    } else {
                        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
                        if digits > 0 && matches!(line.as_bytes().get(digits..digits+2), Some(b". " | b") ")) {
                            marks.push((0..digits+1, base.fg(LILAC), None));
                        }
                    }
                    for token in markdown::inline(line) {
                        if marks.last().is_some_and(|(mark, _, _)| mark.end > token.start) { continue; }
                        let inner = match token.kind {
                            InlineKind::Emphasis => line_style.add_modifier(Modifier::ITALIC),
                            InlineKind::Strong => line_style.add_modifier(Modifier::BOLD),
                            InlineKind::Code => line_style.fg(CODE),
                        };
                        marks.extend([(token.start..token.start+token.mark, dim, (!reveal).then_some("")),
                            (token.start+token.mark..token.end-token.mark, inner, None),
                            (token.end-token.mark..token.end, dim, (!reveal).then_some(""))]);
                    }
                }
            }
            let mut offset = 0;
            let mut physical_column = 0;
            let mut word_break = None;
            let mut row = Row { line: logical, start: source, end: source, glyphs: self.glyphs.len()..self.glyphs.len() };
            let mut mark = 0;
            for (i, grapheme) in line.grapheme_indices(true) {
                let start = source;
                source += grapheme.chars().count();
                while marks.get(mark).is_some_and(|(r, _, _)| r.end <= i) { mark += 1; }
                let (_, paint, alternate) = marks.get(mark).filter(|(r, _, _)| r.contains(&i))
                    .map_or((None, line_style, None), |(r, style, alt)| (Some(r), *style, *alt));
                let alternate = alternate.or_else(|| match grapheme {
                    "\t" => Some(&"    "[..4 - physical_column % 4]), "\r" => Some("␍"),
                    g if g.chars().any(char::is_control) => Some("�"), _ => None,
                });
                let glyph_width = alternate.unwrap_or(grapheme).width();
                while offset + glyph_width > width && offset > 0 && glyph_width > 0 {
                    // Move the unfinished word onto the next visual row, but
                    // keep every whitespace glyph and its source position.
                    let cut = word_break.take().unwrap_or(self.glyphs.len());
                    let (next, consumed) = self.glyphs.get(cut).map_or((start, offset), |g| (g.start, g.col));
                    row.end = next;
                    row.glyphs.end = cut;
                    self.rows.push(row);
                    for g in &mut self.glyphs[cut..] { g.col -= consumed; }
                    row = Row { line: logical, start: next, end: start, glyphs: cut..self.glyphs.len() };
                    offset -= consumed;
                }
                self.glyphs.push(Glyph { bytes: absolute+i..absolute+i+grapheme.len(), start, end: source,
                    col: offset, width: glyph_width, paint, alternate });
                offset += glyph_width;
                physical_column += glyph_width;
                if width != usize::MAX && glyph_width > 0 && grapheme.chars().all(char::is_whitespace) {
                    word_break = Some(self.glyphs.len());
                }
                row.end = source;
                row.glyphs.end = self.glyphs.len();
            }
            self.rows.push(row);
            let newline = absolute + physical.len() < text.len();
            source += usize::from(newline) + usize::from(ending.is_some());
            absolute += physical.len() + usize::from(newline);
        }
    }

    pub(in super::super) fn height(&self) -> usize { self.rows.len() }
    pub(in super::super) fn widest(&self) -> usize {
        self.rows.iter().filter_map(|r| self.glyphs[r.glyphs.clone()].last()).map(|g| g.col + g.width).max().unwrap_or(0)
    }
    pub(in super::super) fn bounds(&self, row: usize) -> (usize, usize) {
        let line = self.rows[row].line;
        let first = self.rows.partition_point(|r| r.line < line);
        let end = self.rows.partition_point(|r| r.line <= line);
        (self.rows[first].start, self.rows[end - 1].end)
    }
    pub(in super::super) fn line_start(&self, row: usize) -> Option<usize> {
        let line = self.rows[row].line;
        (row == 0 || self.rows[row - 1].line != line).then_some(line)
    }
    pub(in super::super) fn logical_count(&self) -> usize {
        self.rows.last().map_or(0, |row| row.line + 1)
    }
    pub(in super::super) fn line_row(&self, line: usize) -> usize {
        self.rows.partition_point(|r| r.line < line)
    }

    pub(in super::super) fn position(&self, caret: usize) -> (usize, usize) {
        let row = self.rows.partition_point(|row| row.start <= caret).saturating_sub(1);
        let glyphs = &self.glyphs[self.rows[row].glyphs.clone()];
        let col = glyphs.get(glyphs.partition_point(|g| g.end <= caret)).map(|g| g.col)
            .or_else(|| glyphs.last().map(|g| g.col + g.width)).unwrap_or(0);
        (row, col)
    }

    pub(in super::super) fn hit(&self, row: usize, col: usize) -> usize {
        let row = &self.rows[row.min(self.rows.len() - 1)];
        let glyphs = &self.glyphs[row.glyphs.clone()];
        glyphs.get(glyphs.partition_point(|g| g.col + g.width <= col)).map_or(row.end, |g| g.start)
    }

    fn paint<'a>(&self, row: usize, src: &'a str, selection: Option<(usize, usize)>) -> Line<'a> {
        self.slice(row, src, selection, 0, usize::MAX)
    }

    pub(in super::super) fn slice<'a>(&self, row: usize, src: &'a str, selection: Option<(usize, usize)>, left: usize, width: usize) -> Line<'a> {
        let all = &self.glyphs[self.rows[row].glyphs.clone()];
        let from = all.partition_point(|g| g.col + g.width <= left);
        let end = all.partition_point(|g| g.col + g.width <= left.saturating_add(width));
        let glyphs = &all[from..end];
        let mut spans = Vec::new();
        let mut run: Option<(Range<usize>, Style)> = None;
        for g in glyphs {
            if g.col < left {
                spans.push(Span::raw(" ".repeat(g.col + g.width - left)));
                continue;
            }
            if g.alternate == Some("") { continue; }
            let paint = if selection.is_some_and(|(a,b)| a < g.end && g.start < b) {
                g.paint.add_modifier(Modifier::REVERSED)
            } else { g.paint };
            if g.alternate.is_none() && let Some((range, style)) = &mut run && range.end == g.bytes.start && *style == paint {
                range.end = g.bytes.end;
                continue;
            }
            if let Some((range, style)) = run.take() { spans.push(Span::styled(&src[range], style)); }
            if let Some(alt) = g.alternate { spans.push(Span::styled(alt, paint)); }
            else { run = Some((g.bytes.clone(), paint)); }
        }
        if let Some((range, style)) = run { spans.push(Span::styled(&src[range], style)); }
        Line::from(spans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_projection_spans_markup_and_keeps_physical_line_bounds() {
        let src = "12345\r\n**Bold** tail";
        let mut p = Projection::default();
        p.build(src, 5, true, None);
        assert_eq!(p.logical_count(), 2);
        assert_eq!(p.height(), 3, "an exactly full first line has no phantom row");
        assert_eq!(p.slice(1, src, None, 0, 5).to_string(), "Bold ");
        assert_eq!(p.slice(2, src, None, 0, 5).to_string(), "tail");
        assert_eq!(p.line_start(2), None);
        assert_eq!(p.bounds(2), (7, src.chars().count()));
        p.build(src, usize::MAX, false, None);
        assert_eq!(p.slice(1, src, None, 0, 20).to_string(), "**Bold** tail");
    }

    #[test]
    fn formatted_projection_and_raw_edits_share_a_unicode_selection() {
        let seed = "## Heading\r\n\r\n**Bold**  \n| literal |\\|\n\t界e\u{301}🧑‍💻\nlast";
        let mut editor = Editor::new(Uuid::new_v4(), Some(seed), MAX_ENTRY_BYTES);
        let mut clipboard = Clipboard::Memory(String::new());
        let key = |c, mods| KeyEvent::new(c, mods);
        let ctrl = KeyModifiers::CONTROL;
        editor.key(key(KeyCode::Home, KeyModifiers::SHIFT), true, &mut clipboard).unwrap();
        assert_eq!(editor.input.selected_text().as_deref(), Some("last"));
        let formatted = editor.projection_key(true, true, 32);
        editor.layout(formatted);
        assert_eq!(editor.projection.paint(0, seed, None).to_string(), "Heading");
        assert_eq!(editor.projection.paint(2, seed, None).to_string(), "Bold  ");
        let raw = editor.projection_key(false, true, 32);
        editor.layout(raw);
        assert_eq!(editor.projection.paint(0, seed, None).to_string(), "## Heading");
        editor.key(key(KeyCode::Char('x'), ctrl), false, &mut clipboard).unwrap();
        assert_eq!(clipboard.paste().unwrap(), "last");
        assert_eq!(editor.input.text, seed.strip_suffix("last").unwrap());
        editor.key(key(KeyCode::Char('v'), ctrl), true, &mut clipboard).unwrap();
        assert_eq!(editor.input.text.as_bytes(), seed.as_bytes());
        editor.key(key(KeyCode::Char('z'), ctrl), false, &mut clipboard).unwrap();
        editor.key(key(KeyCode::Char('z'), ctrl | KeyModifiers::SHIFT), true, &mut clipboard).unwrap();
        assert_eq!(editor.input.text.as_bytes(), seed.as_bytes());
        editor.key(key(KeyCode::Up, KeyModifiers::NONE), false, &mut clipboard).unwrap();
        let at = seed.find("🧑‍💻").unwrap();
        editor.input.place_text_position(seed[..at].chars().count(), None);
        editor.key(key(KeyCode::Delete, KeyModifiers::NONE), true, &mut clipboard).unwrap();
        assert_eq!(editor.input.text, seed.replace("🧑‍💻", ""));
    }

    #[test]
    fn oversized_paste_does_not_replace_selection_or_enter_undo_history() {
        let mut editor = Editor::new(Uuid::new_v4(), Some("é"), 3);
        editor.input.place_text_position(1, Some(0));
        assert!(editor.replace_selection("🦊").is_err());
        assert_eq!(editor.input.selected_text().as_deref(), Some("é"));
        editor.undo(false);
        assert_eq!(editor.input.text, "é");
    }
}
