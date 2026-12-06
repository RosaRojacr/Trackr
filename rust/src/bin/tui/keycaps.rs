
use ratatui::{Frame, layout::Rect, style::Style};
use unicode_width::UnicodeWidthStr;

use super::{graphics, view};

#[derive(Clone, Copy, Debug)]
enum Piece<'a> {
    Text(&'a str),
    Key(&'a str),
}

impl Piece<'_> {
    fn width(self) -> usize {
        match self {
            Self::Text(text) => UnicodeWidthStr::width(text),
            Self::Key(name) => keycap_width(name),
        }
    }
}

fn keycap_width(name: &str) -> usize {
    UnicodeWidthStr::width(name).saturating_add(2)
}

fn token_at(text: &str, offset: usize) -> Option<(usize, Piece<'_>)> {
    let remaining = text.get(offset..)?;
    let before_ok = text[..offset]
        .chars()
        .next_back()
        .is_none_or(|ch| !ch.is_alphanumeric());

    if before_ok {
        for token in [
            "Alt+Shift+Z",
            "Alt+Shift+X",
            "Alt+Shift+C",
            "Alt⇧Z",
            "Alt⇧X",
            "Alt⇧C",
            "Shift←/→",
            "Shift+Tab",
            "Shift+Enter",
            "Shift+←",
            "Shift+→",
            "</>",
            "Ctrl+E",
            "?",
            "Ctrl/Cmd+PageDown",
            "Ctrl/Cmd+PageUp",
            "Ctrl/Cmd+Delete",
            "Ctrl/Cmd+Insert",
            "Ctrl/Cmd+Enter",
            "Ctrl/Cmd+S",
            "Ctrl+PageDown",
            "Ctrl+PageUp",
            "Ctrl+Delete",
            "Ctrl+Insert",
            "Ctrl-PageDown",
            "Ctrl-PageUp",
            "Ctrl-Delete",
            "Ctrl-Insert",
            "Ctrl+Enter",
            "Ctrl+Tab",
            "Ctrl+D",
            "Ctrl+R",
            "Ctrl-S",
            "Ctrl+S",
        ] {
            if let Some(suffix) = remaining.strip_prefix(token)
                && suffix.chars().next().is_none_or(|ch| !ch.is_alphanumeric())
            {
                return Some((token.len(), Piece::Key(token)));
            }
        }
        for token in [
            "PageDown", "PageUp", "BackTab", "Insert", "Delete", "Home", "End", "Enter", "Space",
            "Shift", "Tab", "Esc", "Alt",
        ] {
            if let Some(suffix) = remaining.strip_prefix(token)
                && suffix.chars().next().is_none_or(|ch| !ch.is_alphanumeric())
            {
                return Some((token.len(), Piece::Key(token)));
            }
        }
        if let Some(rest) = remaining.strip_prefix('F') {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if (1..=2).contains(&digits)
                && let Ok(number) = rest[..digits].parse::<u8>()
                && (1..=12).contains(&number)
                && rest[digits..]
                    .chars()
                    .next()
                    .is_none_or(|ch| !ch.is_alphanumeric())
            {
                let token = &remaining[..1 + digits];
                return Some((token.len(), Piece::Key(token)));
            }
        }
    }

    let letter = remaining.chars().next()?;
    if letter.is_ascii_uppercase() {
        let after_ok = remaining[letter.len_utf8()..]
            .chars()
            .next()
            .is_none_or(|ch| !ch.is_alphanumeric());
        if before_ok && after_ok {
            return Some((
                letter.len_utf8(),
                Piece::Key(&remaining[..letter.len_utf8()]),
            ));
        }
    }
    for arrow in ["↑", "↓", "←", "→"] {
        if remaining.starts_with(arrow) {
            return Some((arrow.len(), Piece::Key(arrow)));
        }
    }
    None
}

fn for_each_piece(text: &str, mut visit: impl FnMut(Piece<'_>)) {
    let mut offset = 0;
    while offset < text.len() {
        if let Some((length, piece)) = token_at(text, offset) {
            visit(piece);
            offset += length;
            continue;
        }

        let start = offset;
        let whitespace = text[offset..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace);
        loop {
            if offset > start && token_at(text, offset).is_some() {
                break;
            }
            let Some(ch) = text[offset..].chars().next() else {
                break;
            };
            if offset > start && ch.is_whitespace() != whitespace {
                break;
            }
            offset += ch.len_utf8();
            if offset == text.len() {
                break;
            }
        }
        visit(Piece::Text(&text[start..offset]));
    }
}

fn visit_layout(text: &str, width: u16, mut visit: impl FnMut(u16, u16, Piece<'_>)) -> u16 {
    if width == 0 || text.is_empty() {
        return 0;
    }
    let width = usize::from(width);
    let mut row = 0u16;
    let mut used = 0usize;
    let mut rows = 1u16;
    for_each_piece(text, |piece| {
        let piece_width = piece.width();
        if used > 0 && used.saturating_add(piece_width) > width {
            row = row.saturating_add(1);
            rows = rows.saturating_add(1);
            used = 0;
        }
        if used == 0
            && matches!(piece, Piece::Text(value) if value.chars().all(char::is_whitespace))
        {
            return;
        }
        visit(row, u16::try_from(used).unwrap_or(u16::MAX), piece);
        used = used.saturating_add(piece_width);
    });
    rows
}

/// Unwrapped cell width, using the same literal-keycap layout as drawing.
pub(super) fn hint_width(text: &str) -> usize {
    let mut width = 0;
    for_each_piece(text, |piece| width += piece.width());
    width
}

/// Number of terminal rows needed to draw this hint at the supplied cell width.
pub(super) fn hint_rows(text: &str, width: u16) -> u16 {
    visit_layout(text, width, |_, _, _| {}).min(u16::MAX)
}

fn draw_buffer_piece(
    frame: &mut Frame,
    rect: Rect,
    x: u16,
    y: u16,
    piece: Piece<'_>,
    style: Style,
) {
    let available = rect.right().saturating_sub(x);
    match piece {
        Piece::Text(text) => {
            frame
                .buffer_mut()
                .set_stringn(x, y, text, usize::from(available), style);
        }
        Piece::Key(name) => {
            if available == 0 {
                return;
            }
            frame.buffer_mut().set_stringn(x, y, "│", 1, style);
            if available > 1 {
                frame.buffer_mut().set_stringn(
                    x.saturating_add(1),
                    y,
                    name,
                    usize::from(
                        available
                            .saturating_sub(2)
                            .min(u16::try_from(UnicodeWidthStr::width(name)).unwrap_or(u16::MAX)),
                    ),
                    style,
                );
            }
            let cap_width = keycap_width(name);
            if usize::from(available) >= cap_width {
                frame.buffer_mut().set_stringn(
                    x.saturating_add(u16::try_from(cap_width - 1).unwrap_or(u16::MAX)),
                    y,
                    "│",
                    1,
                    style,
                );
            }
        }
    }
}

/// Draws actual bindings as compact, width-aware keycaps within `rect`.
pub(super) fn draw_hint(frame: &mut Frame, rect: Rect, text: &str) {
    if rect.is_empty() {
        return;
    }
    let style = view::normal().fg(view::MUTED);
    visit_layout(text, rect.width, |row, column, piece| {
        if row >= rect.height {
            return;
        }
        draw_buffer_piece(
            frame,
            rect,
            rect.x.saturating_add(column),
            rect.y.saturating_add(row),
            piece,
            style,
        );
    });
}

/// Draw one literal shortcut using the same keycap as the footer.
pub(super) fn draw_scene_key(
    frame: &mut Frame,
    scene: &mut graphics::Scene,
    rect: Rect,
    name: &str,
    style: Style,
) {
    let width = u16::try_from(keycap_width(name)).unwrap_or(u16::MAX);
    if rect.height == 0 || rect.width < width {
        return;
    }
    if !scene.enabled {
        draw_buffer_piece(frame, rect, rect.x, rect.y, Piece::Key(name), style);
        return;
    }
    let rect = Rect::new(rect.x, rect.y, width, 1);
    let label = rect.inner(ratatui::layout::Margin::new(1, 0));
    let color = style.fg.unwrap_or(view::MUTED);
    let background = style.bg.unwrap_or(ratatui::style::Color::Reset);
    scene.extend_clip(rect);
    scene.buttons.push(graphics::HeaderButton {
        rect,
        label,
        pixel_edges: [0; 4],
        center_contents: true,
        background,
        border: color,
        rounded_left: true,
        rounded_right: true,
    });
    scene.menu_labels.push(graphics::MenuLabel::regular(label, name, color, background));
}

/// Draws cell-aligned keycaps in a graphical scene, or the ANSI buffer when disabled.
pub(super) fn draw_scene_hint(
    frame: &mut Frame,
    scene: &mut graphics::Scene,
    rect: Rect,
    text: &str,
) {
    if rect.is_empty() {
        return;
    }
    if !scene.enabled {
        draw_hint(frame, rect, text);
        return;
    }
    let color = view::MUTED;
    visit_layout(text, rect.width, |row, column, piece| {
        if row >= rect.height {
            return;
        }
        let x = rect.x.saturating_add(column);
        let y = rect.y.saturating_add(row);
        let row_rect = Rect::new(rect.x, y, rect.width, 1);
        scene.clip = scene.clip.union(row_rect);
        match piece {
            Piece::Text(value) => {
                if value.chars().all(char::is_whitespace) {
                    return;
                }
                let visible_width = u16::try_from(piece.width())
                    .unwrap_or(u16::MAX)
                    .min(rect.right().saturating_sub(x));
                if visible_width > 0 {
                    scene.menu_labels.push(graphics::MenuLabel::regular(
                        Rect::new(x, y, visible_width, 1), value, color, ratatui::style::Color::Reset,
                    ));
                }
            }
            Piece::Key(name) => {
                draw_scene_key(frame, scene,
                    Rect::new(x, y, rect.right().saturating_sub(x), 1),
                    name, view::normal().fg(color));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;

    #[test]
    fn letter_shortcuts_have_the_same_visible_keycap_as_named_keys() {
        let mut terminal = Terminal::new(TestBackend::new(32, 1)).unwrap();
        terminal
            .draw(|frame| {
                draw_hint(frame, Rect::new(0, 0, 32, 1), "I: Details · Esc: Close");
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let visible = (0..32).map(|x| buffer[(x, 0)].symbol()).collect::<String>();
        assert!(visible.contains("│I│"), "{visible}");
        assert!(visible.contains("│Esc│"), "{visible}");
    }

    #[test]
    fn context_modifier_chords_wrap_as_one_keycap() {
        for chord in ["Ctrl+D", "Shift+Tab", "Shift+Enter", "Shift+←", "Shift+→"] {
            let width = keycap_width(chord) as u16;
            let hint = format!("x {chord}");
            let mut terminal = Terminal::new(TestBackend::new(width, 2)).unwrap();
            terminal.draw(|frame| draw_hint(frame, frame.area(), &hint)).unwrap();
            let buffer = terminal.backend().buffer();
            let row: String = (0..width).map(|x| buffer[(x, 1)].symbol()).collect();
            assert_eq!(row, format!("│{chord}│"));
        }
    }

    #[test]
    fn disabled_scene_keeps_shortcuts_visible_in_ansi_buffer() {
        let mut terminal = Terminal::new(TestBackend::new(32, 6)).unwrap();
        let mut scene = graphics::Scene::default();
        scene.reset(false);
        terminal
            .draw(|frame| {
                draw_scene_hint(frame, &mut scene, Rect::new(3, 2, 26, 2), "Ctrl+S submit");
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let visible = (3..29).map(|x| buffer[(x, 2)].symbol()).collect::<String>();
        assert!(visible.contains("Ctrl+S"));
        assert!(visible.contains("submit"));
    }
}
