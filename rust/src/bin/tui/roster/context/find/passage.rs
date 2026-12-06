//! A read-only excerpt around one occurrence. Offsets always refer to the
//! original source, not to the escaped, wrapped terminal representation.
use super::super::{ACTIVE, BG, FG, LILAC, PAPER};
use ratatui::{Frame, layout::Rect, style::Style};
use std::ops::Range;
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;

fn line_break(s: &str) -> bool { matches!(s, "\n" | "\r\n" | "\r") }

// Search may start inside a displayed grapheme (e.g. a combining mark). Walk
// back from that grapheme, not from byte zero of a potentially huge document.
fn excerpt_start(source: &str, matched: usize, width: u16) -> usize {
    let mut cursor = GraphemeCursor::new(matched, source.len(), true);
    let mut start = if cursor.is_boundary(source, 0).expect("whole source") { matched }
        else { cursor.prev_boundary(source, 0).expect("whole source").unwrap_or(0) };
    let mut remaining = usize::from(width / 3);
    for (i, g) in source[..start].grapheme_indices(true).rev() {
        if line_break(g) { break; }
        let Some(rest) = remaining.checked_sub(g.width().max(1)) else { break };
        remaining = rest;
        start = i;
    }
    start
}

pub(super) fn draw(f: &mut Frame, area: Rect, source: &str, ranges: &[Range<usize>], active: usize) {
    let Some(hit) = ranges.get(active) else { return };
    let area = area.intersection(f.area());
    if area.is_empty() { return; }
    let start = excerpt_start(source, hit.start, area.width);
    let mut next = ranges.partition_point(|r| r.end <= start);
    let normal = Style::default().fg(FG).bg(PAPER);
    let other = Style::default().fg(LILAC).bg(ACTIVE);
    let current = Style::default().fg(BG).bg(LILAC);
    let buf = f.buffer_mut();
    let (mut x, mut y) = (area.x, area.y);
    for (offset, g) in source[start..].grapheme_indices(true) {
        let from = start + offset;
        let to = from + g.len();
        while ranges.get(next).is_some_and(|r| r.end <= from) { next += 1; }
        let style = if hit.start < to && from < hit.end { current }
            else if ranges.get(next).is_some_and(|r| r.start < to) { other } else { normal };
        // Represent control bytes visibly; do not emit an ESC, tab or CR into
        // the terminal stream. Newlines also start a new visual line.
        let mut scratch = [0; 4];
        let newline = line_break(g);
        let (mut symbol, mut width) = if newline { ("↵", 1) }
            else if let Some(c) = g.chars().next().filter(|c| c.is_control()) {
                let picture = match c { '\0'..='\u{1f}' => char::from_u32(0x2400 + c as u32).unwrap(), '\u{7f}' => '␡', _ => '�' };
                (&*picture.encode_utf8(&mut scratch), 1)
            } else { match g.width() { 0 => ("·", 1), w => (g, w) } };
        if width > usize::from(area.width) { symbol = "…"; width = 1; }
        let width = width as u16;
        if area.right() - x < width { x = area.x; y += 1; }
        if y >= area.bottom() { break; }
        buf[(x,y)].set_symbol(symbol).set_style(style);
        for col in x + 1..x + width { buf[(col,y)].reset(); }
        x += width;
        if newline { x = area.x; y += 1; if y >= area.bottom() { break; } }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn repeated_literal_highlights_are_distinct_from_surrounding_text() {
        let mut term = Terminal::new(TestBackend::new(24, 2)).unwrap();
        let text = "pre sky sky\x1b\nsky";
        let hits: Vec<_> = text.match_indices("sky").map(|(i,s)| i..i+s.len()).collect();
        term.draw(|f| draw(f, f.area(), text, &hits, 1)).unwrap();
        let b = term.backend().buffer();
        assert_eq!((b[(3,0)].bg,b[(4,0)].bg,b[(8,0)].bg,b[(10,0)].bg), (PAPER,ACTIVE,LILAC,LILAC));
        assert_eq!(b[(11,0)].symbol(), "␛");
        assert_eq!((b[(0,1)].symbol(), b[(0,1)].bg), ("s",ACTIVE));
    }

    #[test]
    fn distant_combining_mark_reveals_and_highlights_the_whole_grapheme() {
        let mut text = "界".repeat(2048);
        text.push_str("e\u{301}!");
        let mark = text.find('\u{301}').unwrap();
        let mut term = Terminal::new(TestBackend::new(9, 1)).unwrap();
        term.draw(|f| draw(f, f.area(), &text, &[mark..mark+2], 0)).unwrap();
        let b = term.backend().buffer();
        assert_eq!((b[(2,0)].symbol(), b[(2,0)].bg), ("e\u{301}",LILAC));
        assert_eq!((b[(3,0)].symbol(), b[(3,0)].bg), ("!",PAPER));
    }
}
