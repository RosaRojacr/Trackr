// Atomic chip editing adapted from Oh My Pi packages/tui/src/components/editor.ts.
// MIT License
// Copyright (c) 2025 Mario Zechner
// Copyright (c) 2025-2026 Can Bölük
// Copyright (c) 2026 Stencil Labs, Inc.
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use std::sync::atomic::{AtomicU16, Ordering};

use super::resize;
use unicode_width::UnicodeWidthChar;

/// Registered occurrences, not label matching: a literal token-looking paste stays text.
#[derive(Clone, Debug)]
pub struct Atom {
    pub start: usize,
    pub end: usize,
    pub id: usize,
    pub expansion: String,
}

#[derive(Debug, Default)]
pub struct Input {
    pub text: String,
    /// Character offset, never a byte offset.
    pub cursor: usize,
    /// Presentation only; toggling never replaces the draft or changes its selection.
    pub expanded: bool,
    retracted_scroll: Option<usize>,
    selection_anchor: Option<usize>,
    preferred_column: Option<usize>,
    preferred_height: Option<u16>,
    rendered_height: AtomicU16,
    resize_drag: resize::Drag,
    resize_focused: bool,
    resize_cancelled: bool,
    atoms: Vec<Atom>,
}

impl Clone for Input {
    fn clone(&self) -> Self {
        Self {
            text: self.text.clone(),
            cursor: self.cursor,
            expanded: self.expanded,
            retracted_scroll: self.retracted_scroll,
            selection_anchor: self.selection_anchor,
            preferred_column: self.preferred_column,
            preferred_height: self.preferred_height,
            // Renderers publish only a presentation measurement. Clones own
            // independent snapshots; no draft or capture state is shared.
            rendered_height: AtomicU16::new(self.rendered_height.load(Ordering::Relaxed)),
            resize_drag: self.resize_drag.clone(),
            resize_focused: self.resize_focused,
            resize_cancelled: self.resize_cancelled,
            atoms: self.atoms.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct VisualLine {
    pub text: String,
    pub start: usize,
    pub end: usize,
}

impl Input {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.chars().count();
        Self {
            text,
            cursor,
            ..Self::default()
        }
    }

    pub fn atoms(&self) -> &[Atom] {
        &self.atoms
    }

    pub fn expanded_len(&self) -> usize {
        self.atoms
            .iter()
            .fold(self.text.chars().count(), |length, atom| {
                length - (atom.end - atom.start) + atom.expansion.chars().count()
            })
    }

    /// Only for loading saved content, which must not undergo paste sanitation.
    pub fn append_loaded_text(&mut self, text: &str) {
        self.text.push_str(text);
        self.cursor = self.text.chars().count();
    }

    pub fn expanded_text(&self) -> String {
        let mut result = String::with_capacity(self.text.len());
        let mut previous = 0;
        for atom in &self.atoms {
            result.push_str(&self.text[self.byte(previous)..self.byte(atom.start)]);
            result.push_str(&atom.expansion);
            previous = atom.end;
        }
        result.push_str(&self.text[self.byte(previous)..]);
        result
    }

    fn atom_at(&self, position: usize) -> Option<&Atom> {
        self.atoms
            .iter()
            .find(|atom| atom.start <= position && position < atom.end)
    }

    fn snap(&self, position: usize, forward: bool) -> usize {
        self.atom_at(position).map_or(position, |atom| {
            if position == atom.start {
                position
            } else if forward {
                atom.end
            } else {
                atom.start
            }
        })
    }

    fn edit_range(&mut self, start: usize, end: usize, replacement: &str) {
        let added = replacement.chars().count();
        self.text
            .replace_range(self.byte(start)..self.byte(end), replacement);
        self.atoms.retain_mut(|atom| {
            if atom.start < end && atom.end > start {
                return false;
            }
            if atom.start >= end {
                atom.start = atom.start - (end - start) + added;
                atom.end = atom.end - (end - start) + added;
            }
            true
        });
    }

    pub fn insert_atom(&mut self, id: usize, label: &str, expansion: String) {
        self.delete_selection();
        self.cursor = self.snap(self.cursor, true);
        let start = self.cursor;
        self.edit_range(start, start, label);
        self.cursor += label.chars().count();
        self.atoms.push(Atom {
            start,
            end: self.cursor,
            id,
            expansion,
        });
        self.atoms.sort_unstable_by_key(|atom| atom.start);
        self.preferred_column = None;
    }

    /// Replace a registered occurrence without disturbing a caret/selection elsewhere.
    pub fn remap_atoms(&mut self, mut remap: impl FnMut(usize, &str) -> (usize, String, String)) {
        for index in (0..self.atoms.len()).rev() {
            let atom = self.atoms[index].clone();
            let (id, label, expansion) = remap(atom.id, &atom.expansion);
            let new_end = atom.start + label.chars().count();
            let adjust = |position: usize| {
                if position >= atom.end {
                    position - atom.end + new_end
                } else if position > atom.start {
                    new_end
                } else {
                    position
                }
            };
            self.text
                .replace_range(self.byte(atom.start)..self.byte(atom.end), &label);
            self.cursor = adjust(self.cursor);
            self.selection_anchor = self.selection_anchor.map(adjust);
            for next in &mut self.atoms[index + 1..] {
                next.start = adjust(next.start);
                next.end = adjust(next.end);
            }
            self.atoms[index] = Atom {
                start: atom.start,
                end: new_end,
                id,
                expansion,
            };
        }
    }

    /// Keep multiline editors inside their owner's bounded, footer-safe viewport.
    pub fn presentation_height(&self, collapsed: u16, available: u16) -> u16 {
        let height = resize::clamp_height(
            if self.expanded {
                available
            } else {
                self.preferred_height.unwrap_or(collapsed)
            },
            3,
            available,
        );
        self.rendered_height.store(height, Ordering::Relaxed);
        height
    }

    pub fn preferred_height(&self) -> Option<u16> {
        self.preferred_height
    }

    pub fn restore_height(&mut self, height: u16) {
        self.preferred_height = Some(height);
    }
    pub fn rendered_height(&self, height: u16) {
        self.rendered_height.store(height, Ordering::Relaxed);
    }

    pub fn focus_resize(&mut self) {
        self.resize_focused = true;
    }
    /// A grip owns presentation only: never move the text cursor or selection.
    pub fn begin_resize(&mut self, row: u16) {
        self.resize_cancelled = false;
        self.resize_focused = true;
        self.resize_drag.begin(
            row,
            self.rendered_height.load(Ordering::Relaxed),
            resize::Edge::Bottom,
        );
    }

    pub fn cancel_resize(&mut self) -> bool {
        self.resize_focused = false;
        let captured = self.resize_drag.cancel();
        self.resize_cancelled |= captured;
        captured
    }

    pub fn resizing(&self) -> bool {
        self.resize_drag.active()
    }

    pub fn resize_focused(&self) -> bool {
        self.resize_focused
    }

    fn resize_height(&mut self, requested: u16) {
        // Retain a user's preference when a later render has less room.
        self.preferred_height = Some(resize::clamp_height(requested, 3, u16::MAX));
        self.expanded = false;
    }

    pub fn resize_mouse(&mut self, event: MouseEvent) -> bool {
        if self.resize_cancelled {
            match event.kind {
                MouseEventKind::Down(_) => self.resize_cancelled = false,
                MouseEventKind::Up(MouseButton::Left) => {
                    self.resize_cancelled = false;
                    return true;
                }
                MouseEventKind::Drag(_) | MouseEventKind::Up(_) => return true,
                _ => return false,
            }
        }
        if !self.resize_drag.active() {
            return false;
        }
        if let Some(height) = self
            .resize_drag
            .update(event, self.rendered_height.load(Ordering::Relaxed))
        {
            self.resize_height(height);
        }
        if !self.resize_drag.active() && event.kind != MouseEventKind::Up(MouseButton::Left) {
            self.resize_cancelled = true;
        }
        true
    }

    pub fn resize_key(&mut self, key: KeyEvent) -> bool {
        let captured = self.resize_drag.cancel();
        self.resize_cancelled |= captured;
        if captured && key.code == KeyCode::Esc {
            self.resize_focused = false;
            return true;
        }
        if matches!(key.code, KeyCode::Up | KeyCode::Down)
            && (self.resize_focused || key.modifiers == KeyModifiers::ALT)
        {
            let height = self.rendered_height.load(Ordering::Relaxed);
            self.resize_height(if key.code == KeyCode::Down {
                height.saturating_add(1)
            } else {
                height.saturating_sub(1)
            });
            return true;
        }
        self.resize_focused = false;
        false
    }

    pub fn expansion_key(key: KeyEvent) -> bool {
        matches!(key.code, KeyCode::Char('e' | 'E' | '\u{5}'))
            && (key.modifiers.contains(KeyModifiers::CONTROL) || key.code == KeyCode::Char('\u{5}'))
    }

    pub fn toggle_expanded(&mut self) {
        self.expanded = !self.expanded;
    }

    /// Reveal an enlarged field, then restore its owner's previous viewport on retraction.
    pub fn toggle_expanded_at(&mut self, scroll: usize) -> Option<usize> {
        if self.expanded {
            self.expanded = false;
            self.retracted_scroll.take()
        } else {
            self.retracted_scroll = Some(scroll);
            self.expanded = true;
            None
        }
    }

    /// Owner scroll coordinates change on resize; keep the draft and selection.
    pub fn invalidate_expansion_viewport(&mut self) {
        self.retracted_scroll = None;
        self.cancel_resize();
    }

    /// Plain arrows leave an editor only at its visual boundary.
    pub fn keeps_arrow(&self, key: KeyEvent, width: usize, multiline: bool) -> bool {
        if !key.modifiers.is_empty() {
            return true;
        }
        match key.code {
            KeyCode::Left => self.cursor > 0 || self.selection().is_some(),
            KeyCode::Right => self.cursor < self.text.chars().count() || self.selection().is_some(),
            KeyCode::Up | KeyCode::Down if multiline => {
                let lines = self.lines(width);
                let row = self.cursor_position(&lines).0;
                if key.code == KeyCode::Down {
                    row + 1 < lines.len()
                } else {
                    row > 0
                }
            }
            _ => false,
        }
    }

    fn byte(&self, offset: usize) -> usize {
        self.text
            .char_indices()
            .nth(offset)
            .map(|(index, _)| index)
            .unwrap_or(self.text.len())
    }

    /// Store logical caret/anchor coordinates independently from a rendered projection.
    pub(super) fn text_position(&self) -> (usize, Option<usize>) {
        (self.cursor, self.selection_anchor)
    }

    pub(super) fn place_text_position(&mut self, cursor: usize, anchor: Option<usize>) {
        self.cursor = self.snap(cursor, true);
        self.selection_anchor = anchor.map(|pos| self.snap(pos, false));
        self.preferred_column = None;
    }

    /// Apply an already validated edit without the generic form paste normalization.
    pub(super) fn replace_exact(&mut self, start: usize, end: usize, replacement: &str) {
        self.edit_range(start, end, replacement);
        self.place_text_position(start + replacement.chars().count(), None);
    }

    pub fn selection(&self) -> Option<(usize, usize)> {
        self.selection_anchor
            .filter(|anchor| *anchor != self.cursor)
            .map(|anchor| {
                let start = anchor.min(self.cursor);
                let end = anchor.max(self.cursor);
                (self.snap(start, false), self.snap(end, true))
            })
    }

    pub fn selected_text(&self) -> Option<String> {
        self.selection()
            .map(|(start, end)| self.text[self.byte(start)..self.byte(end)].to_owned())
    }

    pub fn begin_selection(&mut self) {
        self.selection_anchor = Some(self.cursor);
        self.preferred_column = None;
    }

    pub fn delete_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection() else {
            self.selection_anchor = None;
            return false;
        };
        self.edit_range(start, end, "");
        self.cursor = start;
        self.selection_anchor = None;
        self.preferred_column = None;
        true
    }

    pub fn insert(&mut self, text: &str, maximum: usize, multiline: bool) {
        let selected = self.selection().map_or(0, |(start, end)| {
            self.atoms
                .iter()
                .filter(|atom| atom.start >= start && atom.end <= end)
                .fold(end - start, |length, atom| {
                    length - (atom.end - atom.start) + atom.expansion.chars().count()
                })
        });
        let remaining = maximum.saturating_sub(self.expanded_len().saturating_sub(selected));
        let mut characters = text.chars().peekable();
        let mut addition = String::with_capacity(text.len().min(remaining));
        let mut count = 0;
        while count < remaining {
            let Some(character) = characters.next() else {
                break;
            };
            let character = match character {
                '\r' => {
                    if characters.peek() == Some(&'\n') {
                        characters.next();
                    }
                    if multiline { '\n' } else { ' ' }
                }
                '\n' if !multiline => ' ',
                '\t' => ' ',
                character if character.is_control() && character != '\n' => continue,
                character => character,
            };
            addition.push(character);
            count += 1;
        }
        if addition.is_empty() {
            return;
        }
        self.delete_selection();
        self.cursor = self.snap(self.cursor, true);
        self.edit_range(self.cursor, self.cursor, &addition);
        self.cursor += count;
        self.preferred_column = None;
    }

    pub fn key(&mut self, key: KeyEvent, maximum: usize, multiline: bool) -> bool {
        if matches!(key.code, KeyCode::Char('a' | 'A'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            self.selection_anchor = Some(0);
            self.cursor = self.text.chars().count();
            self.preferred_column = None;
            return true;
        }
        if matches!(key.code, KeyCode::Backspace | KeyCode::Delete) && self.delete_selection() {
            return true;
        }
        let movement = matches!(
            key.code,
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End
        );
        let selecting = movement && key.modifiers.contains(KeyModifiers::SHIFT);
        if movement && !selecting {
            if let Some((start, end)) = self.selection() {
                if matches!(key.code, KeyCode::Left | KeyCode::Right) {
                    self.cursor = if key.code == KeyCode::Left {
                        start
                    } else {
                        end
                    };
                    self.selection_anchor = None;
                    self.preferred_column = None;
                    return true;
                }
            }
            self.selection_anchor = None;
        } else if selecting && self.selection_anchor.is_none() {
            self.selection_anchor = Some(self.cursor);
        }
        match key.code {
            KeyCode::Left => self.cursor = self.snap(self.cursor.saturating_sub(1), false),
            KeyCode::Right => {
                self.cursor = self.snap((self.cursor + 1).min(self.text.chars().count()), true)
            }
            KeyCode::Home => {
                self.cursor = if key.modifiers.contains(KeyModifiers::CONTROL) {
                    0
                } else {
                    self.text
                        .chars()
                        .take(self.cursor)
                        .enumerate()
                        .filter(|(_, c)| *c == '\n')
                        .map(|(index, _)| index + 1)
                        .last()
                        .unwrap_or(0)
                };
            }
            KeyCode::End => {
                self.cursor = if key.modifiers.contains(KeyModifiers::CONTROL) {
                    self.text.chars().count()
                } else {
                    self.cursor
                        + self
                            .text
                            .chars()
                            .skip(self.cursor)
                            .take_while(|c| *c != '\n')
                            .count()
                };
            }
            KeyCode::Backspace if self.cursor > 0 => {
                let (start, end) = self
                    .atom_at(self.cursor - 1)
                    .map_or((self.cursor - 1, self.cursor), |atom| {
                        (atom.start, atom.end)
                    });
                self.edit_range(start, end, "");
                self.cursor = start;
            }
            KeyCode::Delete if self.cursor < self.text.chars().count() => {
                let (start, end) = self
                    .atom_at(self.cursor)
                    .map_or((self.cursor, self.cursor + 1), |atom| {
                        (atom.start, atom.end)
                    });
                self.edit_range(start, end, "");
                self.cursor = start;
            }
            KeyCode::Enter if multiline => self.insert("\n", maximum, true),
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.insert(character.encode_utf8(&mut [0; 4]), maximum, multiline);
            }
            KeyCode::Backspace | KeyCode::Delete => {}
            _ => return false,
        }
        self.preferred_column = None;
        true
    }

    pub fn lines(&self, width: usize) -> Vec<VisualLine> {
        let width = width.max(1);
        let mut lines = Vec::new();
        let mut line = VisualLine {
            text: String::new(),
            start: 0,
            end: 0,
        };
        let mut columns = 0;
        for (index, character) in self.text.chars().enumerate() {
            if character == '\n' {
                line.end = index;
                lines.push(line);
                line = VisualLine {
                    text: String::new(),
                    start: index + 1,
                    end: index + 1,
                };
                columns = 0;
                continue;
            }
            let character_width = character.width().unwrap_or(0);
            // Wrap before a chip, never through it. Very narrow viewports clip the
            // intact label; navigation and its registered expansion stay atomic.
            if let Some(atom) = self.atoms.iter().find(|atom| atom.start == index) {
                let token_width = self.text[self.byte(atom.start)..self.byte(atom.end)]
                    .chars()
                    .map(|c| c.width().unwrap_or(0))
                    .sum::<usize>();
                if columns + token_width > width && !line.text.is_empty() {
                    line.end = index;
                    lines.push(line);
                    line = VisualLine {
                        text: String::new(),
                        start: index,
                        end: index,
                    };
                    columns = 0;
                }
            }
            if columns + character_width > width
                && !line.text.is_empty()
                && self.atom_at(index).is_none()
            {
                line.end = index;
                lines.push(line);
                line = VisualLine {
                    text: String::new(),
                    start: index,
                    end: index,
                };
                columns = 0;
            }
            line.text.push(character);
            line.end = index + 1;
            columns += character_width;
        }
        lines.push(line);
        // A full line needs a following cell for the insertion cursor.
        if columns >= width {
            let end = self.text.chars().count();
            lines.push(VisualLine {
                text: String::new(),
                start: end,
                end,
            });
        }
        lines
    }

    pub fn cursor_position(&self, lines: &[VisualLine]) -> (usize, usize) {
        let row = lines
            .iter()
            .rposition(|line| line.start <= self.cursor)
            .unwrap_or(0);
        let column = lines[row]
            .text
            .chars()
            .take(self.cursor.saturating_sub(lines[row].start))
            .map(|character| character.width().unwrap_or(0))
            .sum();
        (row, column)
    }

    #[cfg(test)]
    pub fn move_vertical(&mut self, down: bool, width: usize) -> bool {
        self.move_vertical_selecting(down, width, false)
    }

    pub fn move_vertical_selecting(&mut self, down: bool, width: usize, selecting: bool) -> bool {
        let lines = self.lines(width);
        let (row, column) = self.cursor_position(&lines);
        if selecting {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor);
            }
        } else {
            self.selection_anchor = None;
        }
        let target = if down {
            (row + 1 < lines.len()).then_some(row + 1)
        } else {
            row.checked_sub(1)
        };
        let Some(target) = target else {
            if selecting {
                self.cursor = if down { self.text.chars().count() } else { 0 };
                self.preferred_column = None;
                return true;
            }
            return false;
        };
        let column = self.preferred_column.unwrap_or(column);
        self.place_cursor_selecting(&lines, target, column, selecting);
        self.preferred_column = Some(column);
        true
    }

    pub fn place_cursor(&mut self, lines: &[VisualLine], row: usize, column: usize) {
        self.place_cursor_selecting(lines, row, column, false);
    }

    pub fn place_cursor_selecting(
        &mut self,
        lines: &[VisualLine],
        row: usize,
        column: usize,
        selecting: bool,
    ) {
        if !selecting {
            self.selection_anchor = None;
        }
        self.preferred_column = None;
        let Some(line) = lines.get(row) else {
            self.cursor = self.text.chars().count();
            return;
        };
        let mut used = 0;
        self.cursor = line.start;
        for character in line.text.chars() {
            let width = character.width().unwrap_or(0);
            if used + width > column {
                break;
            }
            used += width;
            self.cursor += 1;
        }
        self.cursor = self.cursor.min(line.end);
        // A soft-wrap boundary belongs to the following row. Keep clicks and
        // vertical motion on the requested row when a wide glyph left a gap.
        if self.cursor == line.end
            && line.end > line.start
            && lines
                .get(row + 1)
                .is_some_and(|next| next.start == line.end)
        {
            self.cursor -= 1;
        }
        if let Some(atom) = self.atom_at(self.cursor) {
            if self.cursor > atom.start {
                let before = self.cursor - atom.start;
                self.cursor = if before * 2 < atom.end - atom.start {
                    atom.start
                } else {
                    atom.end
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_limits_and_middle_deletion_preserve_valid_text() {
        let mut input = Input::new("a界é");
        input.cursor = 1;
        input.insert("🦀xy", 4, false);
        assert_eq!(input.text, "a🦀界é");
        input.key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE), 4, false);
        assert_eq!(input.text, "a🦀é");
        input.key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            4,
            false,
        );
        assert_eq!(input.text, "aé");
    }

    #[test]
    fn multiline_cursor_moves_by_display_columns_at_wrapped_boundaries() {
        let mut input = Input::new("界a\nbcd");
        input.cursor = 2;
        assert!(input.move_vertical(true, 6));
        assert_eq!(input.cursor, 6);
        assert!(!input.move_vertical(true, 6));
        input.insert("\nmore", 20, true);
        assert_eq!(input.text, "界a\nbcd\nmore");
    }

    #[test]
    fn select_all_collapses_to_the_requested_edge_before_editing() {
        let mut input = Input::new("a界é");
        input.key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            10,
            false,
        );
        input.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), 10, false);
        input.insert("x", 10, false);
        assert_eq!(input.text, "xa界é");
        input.key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            10,
            false,
        );
        input.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE), 10, false);
        input.insert("z", 10, false);
        assert_eq!(input.text, "xa界éz");
    }

    #[test]
    fn filtered_paste_preserves_selection_until_printable_replacement_arrives() {
        let mut input = Input::new("keep");
        input.key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            4,
            false,
        );
        input.insert("\u{1b}\0", 4, false);
        assert_eq!(input.text, "keep");
        assert!(input.selection().is_some());
        input.insert("🦀界éxy", 4, false);
        assert_eq!(input.text, "🦀界éx");
        assert_eq!(input.cursor, 4);
        assert!(input.selection().is_none());
        input.key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            4,
            false,
        );
        input.key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE), 4, false);
        assert_eq!(input.text, "");
        assert_eq!(input.cursor, 0);
    }

    #[test]
    fn shift_navigation_selects_unicode_ranges_for_replacement() {
        let mut input = Input::new("a界é");
        input.key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT), 10, false);
        input.key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT), 10, false);
        assert_eq!(input.selected_text().as_deref(), Some("界é"));
        input.insert("X", 10, false);
        assert_eq!(input.text, "aX");
        assert!(input.selection().is_none());

        input.key(KeyEvent::new(KeyCode::Home, KeyModifiers::SHIFT), 10, false);
        assert_eq!(input.selected_text().as_deref(), Some("aX"));
        assert!(input.delete_selection());
        assert_eq!(input.text, "");
    }

    #[test]
    fn paste_normalizes_line_endings_before_applying_character_limits() {
        let mut multiline = Input::default();
        multiline.insert("界\r\né\rx\ty\u{1b}", 8, true);
        assert_eq!(multiline.text, "界\né\nx y");
        let mut singleline = Input::default();
        singleline.insert("界\r\né\rx\ty\u{1b}", 5, false);
        assert_eq!(singleline.text, "界 é x");
        assert_eq!(singleline.cursor, 5);
    }

    #[test]
    fn home_end_and_deletion_use_unicode_character_boundaries() {
        let mut input = Input::new("界é\nabc\n🦀");
        input.cursor = 4;
        input.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE), 20, true);
        assert_eq!(input.cursor, 3);
        input.key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            20,
            true,
        );
        assert_eq!(input.text, "界éabc\n🦀");
        input.key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), 20, true);
        assert_eq!(input.cursor, 5);
        input.key(
            KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL),
            20,
            true,
        );
        assert_eq!(input.cursor, 0);
        input.key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE), 20, true);
        assert_eq!(input.text, "éabc\n🦀");
        input.key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL), 20, true);
        assert_eq!(input.cursor, 6);
    }

    #[test]
    fn vertical_motion_retains_preferred_column_across_short_lines() {
        let mut input = Input::new("abcd\nx\nwxyz");
        input.cursor = 3;
        assert!(input.move_vertical(true, 10));
        assert_eq!(input.cursor, 6);
        assert!(input.move_vertical(true, 10));
        assert_eq!(input.cursor, 10);
        input.place_cursor(&input.lines(10), 1, 0);
        assert!(input.move_vertical(true, 10));
        assert_eq!(input.cursor, 7);
    }

    #[test]
    fn wide_character_wrap_gap_does_not_trap_up_or_click_on_the_next_row() {
        let mut input = Input::new("ab界x");
        input.cursor = 3;
        assert!(input.move_vertical(false, 3));
        assert_eq!(input.cursor_position(&input.lines(3)), (0, 1));
        input.place_cursor(&input.lines(3), 0, 2);
        assert_eq!(input.cursor_position(&input.lines(3)), (0, 1));
        assert!(input.move_vertical(true, 3));
        assert_eq!(input.cursor_position(&input.lines(3)), (1, 0));
    }

    #[test]
    fn image_atom_navigation_and_replacement_preserve_unicode_neighbors() {
        let mut input = Input::new("αΩ");
        input.cursor = 1;
        input.insert_atom(0, "🖼 #1", "[Image #1, 320x180]".into());
        assert_eq!(input.expanded_text(), "α[Image #1, 320x180]Ω");

        input.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), 100, true);
        input.key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT),
            100,
            true,
        );
        assert_eq!(input.selected_text().as_deref(), Some("🖼 #1"));
        input.insert("🦀", 100, true);
        assert_eq!(input.expanded_text(), "α🦀Ω");

        input.cursor = 1;
        input.insert_atom(0, "🖼 #1", "[Image #1, 320x180]".into());
        input.key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            100,
            true,
        );
        assert_eq!(input.expanded_text(), "α🦀Ω");
    }
}
