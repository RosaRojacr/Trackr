use super::view;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{Frame, layout::Rect, widgets::ScrollbarOrientation::{HorizontalBottom, VerticalRight}};

#[derive(Default)]
pub(super) struct Rail {
    area: Rect,
    max: usize,
    grab: Option<(u16, usize, u16, u16)>, // initial pointer, offset, grab within thumb, travel
}

impl Rail {
    pub(super) fn draw(&mut self, f: &mut Frame, area: Rect, vertical: bool, max: usize, pos: usize) {
        if self.area != area || self.max != max { self.grab = None; }
        self.area = area;
        self.max = max;
        if !area.is_empty() {
            let (orientation, page) = if vertical { (VerticalRight, area.height) } else { (HorizontalBottom, area.width) };
            view::editor_axis_scrollbar(f, area, orientation, page, max, pos);
        }
    }

    pub(super) fn mouse(&mut self, m: MouseEvent, vertical: bool, pos: &mut usize) -> bool {
        let left = MouseButton::Left;
        if m.kind == MouseEventKind::Up(left) { return self.grab.take().is_some(); }
        if self.area.is_empty() || self.max == 0 { return false; }
        let (at, page) = if vertical {
            (m.row.saturating_sub(self.area.y), self.area.height)
        } else { (m.column.saturating_sub(self.area.x), self.area.width) };
        if m.kind == MouseEventKind::Drag(left) && let Some((start, initial, grab, travel)) = self.grab {
            if at == start || travel == 0 { *pos = initial; }
            else if at <= 1 + grab { *pos = 0; }
            else if at >= 1 + grab + travel { *pos = self.max; }
            else {
                let delta = (usize::from(start.abs_diff(at)) * self.max).div_ceil(usize::from(travel));
                *pos = if at < start { initial.saturating_sub(delta) } else { initial.saturating_add(delta).min(self.max) };
            }
            return true;
        }
        if m.kind != MouseEventKind::Down(left) || !view::contains(self.area, m.column, m.row) { return false; }
        let step = if vertical { 1 } else { 4 };
        if at == 0 { *pos = pos.saturating_sub(step); }
        else if at == page - 1 { *pos = pos.saturating_add(step).min(self.max); }
        else {
            // Match ratatui Scrollbar::part_lengths: round both ends, then
            // require at least one thumb cell even for very large documents.
            let track = page - 2;
            let edge = |offset: f64| (offset * f64::from(track) / (self.max as f64 + f64::from(page))).round() as u16;
            let start = edge(*pos as f64).min(track - 1);
            let end = edge(*pos as f64 + f64::from(page)).max(start + 1);
            if at <= start { *pos = pos.saturating_sub(page.into()); }
            else if at > end { *pos = pos.saturating_add(page.into()).min(self.max); }
            else { self.grab = Some((at, *pos, at - 1 - start, track - (end - start))); }
        }
        true
    }

    #[cfg(test)]
    pub(super) fn area(&self) -> Rect { self.area }
}
