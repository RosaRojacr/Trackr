use super::view;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Color,
    widgets::{Paragraph, Widget},
};

#[derive(Clone, Copy, Debug)]
pub(super) enum Edge {
    Top,
    Bottom,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Drag {
    anchor: Option<(u16, u16, Edge)>,
}

impl Drag {
    pub(super) fn begin(&mut self, row: u16, height: u16, edge: Edge) {
        self.anchor = Some((row, height, edge));
    }

    pub(super) fn active(&self) -> bool {
        self.anchor.is_some()
    }

    pub(super) fn cancel(&mut self) -> bool {
        self.anchor.take().is_some()
    }

    pub(super) fn update(&mut self, event: MouseEvent, current_height: u16) -> Option<u16> {
        let (start_y, height, edge) = self.anchor?;
        match event.kind {
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if event.modifiers.is_empty() =>
            {
                let requested = if event.row != start_y || current_height != height {
                    let delta = match edge {
                        Edge::Top => i32::from(start_y) - i32::from(event.row),
                        Edge::Bottom => i32::from(event.row) - i32::from(start_y),
                    };
                    Some((i32::from(height) + delta).clamp(0, i32::from(u16::MAX)) as u16)
                } else {
                    None
                };
                if event.kind == MouseEventKind::Up(MouseButton::Left) {
                    self.cancel();
                }
                requested
            }
            MouseEventKind::Down(_) | MouseEventKind::Up(_) | MouseEventKind::Drag(_) => {
                self.cancel();
                None
            }
            _ => None,
        }
    }
}

pub(super) fn clamp_height(request: u16, min: u16, max: u16) -> u16 {
    request.clamp(min.min(max), max)
}

pub(super) fn grip(buffer: &mut Buffer, area: Rect, edge: Edge, color: Color) -> Rect {
    let y = match edge {
        Edge::Top => area.y,
        Edge::Bottom => area.bottom().saturating_sub(1),
    };
    let hit = Rect::new(area.x, y, area.width, area.height.min(1));
    let grip_width = 5.min(area.width.saturating_sub(2));
    if !hit.is_empty() && grip_width > 0 {
        Paragraph::new(view::clipped_text("╴━━━╶", usize::from(grip_width)))
            .style(view::normal().fg(color))
            .render(
                Rect::new(area.x + (area.width - grip_width) / 2, y, grip_width, 1),
                buffer,
            );
    }
    hit
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn event(kind: MouseEventKind, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: 0,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn bottom_drag_uses_original_anchor_and_applies_release_position() {
        let mut drag = Drag::default();
        drag.begin(10, 8, Edge::Bottom);
        assert_eq!(
            drag.update(event(MouseEventKind::Drag(MouseButton::Left), 13), 8),
            Some(11)
        );
        assert_eq!(
            drag.update(event(MouseEventKind::Up(MouseButton::Left), 7), 11),
            Some(5)
        );
        assert!(!drag.active());
        assert_eq!(
            drag.update(event(MouseEventKind::Drag(MouseButton::Left), 20), 5),
            None
        );
    }

    #[test]
    fn bottom_drag_saturates_and_can_return_to_original_height() {
        let mut drag = Drag::default();
        drag.begin(1, u16::MAX - 1, Edge::Bottom);
        assert_eq!(
            drag.update(
                event(MouseEventKind::Drag(MouseButton::Left), u16::MAX),
                u16::MAX - 1
            ),
            Some(u16::MAX)
        );
        drag.begin(u16::MAX, 1, Edge::Bottom);
        assert_eq!(
            drag.update(event(MouseEventKind::Drag(MouseButton::Left), 0), 1),
            Some(0)
        );
        drag.begin(10, 8, Edge::Bottom);
        assert_eq!(
            drag.update(event(MouseEventKind::Drag(MouseButton::Left), 10), 8),
            None
        );
        assert_eq!(
            drag.update(event(MouseEventKind::Up(MouseButton::Left), 10), 9),
            Some(8)
        );
        assert!(!drag.active());
    }
}
