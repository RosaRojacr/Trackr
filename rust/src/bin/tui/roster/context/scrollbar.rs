use super::*;

use super::super::super::scrollbar::Rail;

#[derive(Clone, Copy, Default)]
pub(super) struct Viewport {
    pub text: Rect,
    vertical: Rect,
    horizontal: Rect,
}

impl Viewport {
    /// Measure with the full width first. An unwrapped axis can make its peer
    /// overflow, but reserving either strip can never clear existing overflow.
    pub(super) fn new(area: Rect, columns: usize, rows: usize, wrap: bool) -> Self {
        let can_v = area.width > 1 && area.height >= 3;
        let can_h = !wrap && area.height > 1 && area.width >= 3;
        let mut v = can_v && rows > usize::from(area.height);
        let mut h = can_h && columns > usize::from(area.width - u16::from(v));
        v |= can_v && rows > usize::from(area.height - u16::from(h));
        // Each widget needs two arrow cells and at least one track cell.
        if v && h && (area.width < 4 || area.height < 4) {
            if rows > usize::from(area.height) { h = false; } else { v = false; }
        }
        let text = Rect::new(area.x, area.y, area.width - u16::from(v), area.height - u16::from(h));
        Self {
            text,
            vertical: Rect::new(text.right(), text.y, u16::from(v), text.height),
            horizontal: Rect::new(text.x, text.bottom(), text.width, u16::from(h)),
        }
    }
}

#[derive(Default)]
pub(super) struct Rails {
    pub(super) horizontal: Rail,
    vertical: Rail,
}

impl Rails {
    pub(super) fn draw(&mut self, f: &mut Frame, viewport: Viewport, max_x: usize, max_y: usize, x: usize, y: usize) {
        self.horizontal.draw(f, viewport.horizontal, false, max_x, x);
        self.vertical.draw(f, viewport.vertical, true, max_y, y);
    }

    pub(super) fn mouse(&mut self, event: MouseEvent, x: &mut usize, y: &mut usize) -> bool {
        self.horizontal.mouse(event, false, x) || self.vertical.mouse(event, true, y)
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn rails_only_reserve_overflow_and_never_share_the_corner() {
        let area = Rect::new(4, 2, 16, 8);
        for (width, height, wrap, expected) in [
            (16, 8, false, (16, 8)), (17, 7, false, (16, 7)), (15, 9, false, (15, 8)),
            (17, 8, false, (15, 7)), (16, 9, false, (15, 7)), (60, 9, true, (15, 8)),
        ] {
            let v = Viewport::new(area, width, height, wrap);
            assert_eq!((v.text.width, v.text.height), expected);
            assert!(v.text.intersection(v.vertical).is_empty());
            assert!(v.text.intersection(v.horizontal).is_empty());
            assert!(v.horizontal.intersection(v.vertical).is_empty());
        }
    }

    #[test]
    fn both_axes_use_the_form_thumb_and_respond_to_page_arrow_and_drag() {
        let mut terminal = Terminal::new(TestBackend::new(17, 11)).unwrap();
        let mut rails = Rails::default();
        let mut x = 0;
        let mut y = 0;
        terminal.draw(|f| {
            let viewport = Viewport::new(f.area(), 32, 20, false);
            rails.draw(f, viewport, 16, 10, x, y);
        }).unwrap();
        let b = terminal.backend().buffer();
        assert_eq!(b[(16, 10)].symbol(), " ");
        for (vert, page, end, arrow) in [(false, 16, 7, "▶"), (true, 10, 4, "▼")] {
            let at = |n| if vert { (16, n) } else { (n, 10) };
            assert_eq!(b[at(page - 1)].symbol(), arrow);
            for i in 1..page-1 {
                assert_eq!(b[at(i)].symbol() == "█", i <= end);
                if i <= end { assert_eq!(b[at(i)].fg, view::MAUVE); }
            }
            let mouse = |kind, n| {
                let (column, row) = at(n);
                MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }
            };
            let down = MouseEventKind::Down(MouseButton::Left);
            assert!(rails.mouse(mouse(down, page - 1), &mut x, &mut y));
            assert_eq!(if vert { y } else { x }, if vert { 1 } else { 4 });
            rails.mouse(mouse(down, page - 2), &mut x, &mut y);
            assert_eq!(if vert { y } else { x }, usize::from(page));
            rails.mouse(mouse(down, page - 2), &mut x, &mut y);
            rails.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 1), &mut x, &mut y);
            assert_eq!(if vert { y } else { x }, 0);
            assert!(rails.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 1), &mut x, &mut y));
        }
    }
}
