use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Alignment, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Paragraph, Widget, Wrap},
};
use unicode_width::UnicodeWidthStr;

use super::{
    graphics::{self, Scene},
    keycaps, menu_layout,
    view::{
        self, MENU_BORDER, MENU_CONTROL_HEIGHT, MENU_SELECTED_BORDER, MUTED,
        PROJECT_TAB_ACTIVE_BACKGROUND, normal, rounded,
    },
};

pub(super) const DIVIDER_LABEL_BLANK_ROWS: u16 = 1;
pub(super) const LABEL_CONTROL_BLANK_ROWS: u16 = 0;
pub(super) const CONTROL_DIVIDER_BLANK_ROWS: u16 = 1;
pub(super) const FOOTER_ACTION_BLANK_ROWS: u16 = 0;
pub(super) const ACTION_SHORTCUT_BLANK_ROWS: u16 = 0;

/// Shared bottom-border resize grip. Ctrl+E remains the maximize/retract shortcut.
/// Owners retain the returned capture target; drafts and selections are untouched.
pub(super) fn input_affordance(
    buffer: &mut Buffer,
    input: &super::input::Input,
    control: Rect,
    enabled: bool,
    focused: bool,
) -> Rect {
    input.rendered_height(control.height);
    let hit = super::resize::grip(
        buffer,
        control,
        super::resize::Edge::Bottom,
        view::button_border((focused || input.resize_focused()) && enabled),
    );
    if enabled { hit } else { Rect::default() }
}

/// One wrapped/selected multiline viewport shared by every native editor owner.
/// Manual scroll is retained unless its owner explicitly requests cursor following.
pub(super) fn input_lines(
    buffer: &mut Buffer,
    input: &super::input::Input,
    lines: &[super::input::VisualLine],
    inner: Rect,
    focused: bool,
    first: &mut usize,
    follow_cursor: bool,
    elapsed: u128,
    text_style: Style,
) -> Option<(u16, u16)> {
    let selection = focused.then(|| input.selection()).flatten();
    editor_viewport(buffer, inner, lines.len(), input.cursor_position(lines),
        focused && !input.resize_focused(), first, follow_cursor, text_style,
        |row| view::registered_input_line(input, &lines[row], selection, elapsed))
}

/// Shared caret following, clipping, and painting for an editor projection.
pub(super) fn editor_viewport<'a>(
    buffer: &mut Buffer,
    inner: Rect,
    rows: usize,
    (row, column): (usize, usize),
    focused: bool,
    first: &mut usize,
    follow_cursor: bool,
    text_style: Style,
    paint: impl FnMut(usize) -> Line<'a>,
) -> Option<(u16, u16)> {
    let visible = usize::from(inner.height);
    if focused && follow_cursor {
        if row < *first {
            *first = row;
        } else if row >= first.saturating_add(visible) {
            *first = row.saturating_sub(visible.saturating_sub(1));
        }
    }
    *first = (*first).min(rows.saturating_sub(visible));
    let content = (*first..rows.min(first.saturating_add(visible))).map(paint).collect::<Vec<_>>();
    Paragraph::new(content).style(text_style).render(inner, buffer);
    (focused
        && !inner.is_empty()
        && row >= *first
        && row < first.saturating_add(visible))
    .then(|| {
        (
            inner.x + column.min(usize::from(inner.width.saturating_sub(1))) as u16,
            inner.y + row.saturating_sub(*first) as u16,
        )
    })
}

pub(super) const FOCUSED_FILL: Color = Color::Rgb(57, 44, 70);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ButtonState {
    Idle,
    Focused,
    Pressed,
    FocusedPressed,
}

impl ButtonState {
    pub(super) fn new(focused: bool, pressed: bool) -> Self {
        match (pressed, focused) {
            (true, true) => Self::FocusedPressed,
            (true, false) => Self::Pressed,
            (_, true) => Self::Focused,
            _ => Self::Idle,
        }
    }

    pub(super) fn style(self, enabled: bool) -> Style {
        let state = if enabled { self } else { Self::Idle };
        Style::default()
            .bg(match state {
                Self::Idle => Color::Reset,
                Self::Focused => FOCUSED_FILL,
                Self::Pressed | Self::FocusedPressed => PROJECT_TAB_ACTIVE_BACKGROUND,
            })
            .fg(view::button_border(state != Self::Idle))
    }
}

// Ordinary action buttons only have navigation focus; toggles supply both states.
impl From<bool> for ButtonState {
    fn from(focused: bool) -> Self {
        Self::new(focused, false)
    }
}

// Selected data rows and editors retain their existing fill.
pub(super) fn selection_style(selected: bool, enabled: bool) -> Style {
    ButtonState::new(false, selected).style(enabled)
}

fn button_paragraph<'a>(
    mut content: Line<'a>,
    background: Color,
    show_active_focus: bool,
) -> Paragraph<'a> {
    // Keep the active fill and any semantic label color when focus arrives.
    if show_active_focus {
        content.style = content.style.add_modifier(Modifier::UNDERLINED);
    }
    if background != Color::Reset {
        for span in &mut content.spans {
            span.style = span.style.bg(background);
        }
    }
    let paragraph = Paragraph::new(content).alignment(Alignment::Center);
    if background != Color::Reset {
        paragraph.style(Style::default().bg(background))
    } else {
        paragraph
    }
}

fn button_block(background: Color, border: Style) -> Block<'static> {
    rounded()
        .style(Style::default().bg(background))
        .border_style(border)
}

pub(super) fn scene_button(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    content: Line<'_>,
    rect: Rect,
    state: impl Into<ButtonState>,
    enabled: bool,
    compact: bool,
) {
    buffer_scene_button(
        frame.buffer_mut(),
        scene,
        content,
        rect,
        state,
        enabled,
        compact,
        normal().fg(MENU_BORDER),
        false,
    );
}

/// Ordinary action geometry with a literal footer-style shortcut at its right.
pub(super) fn scene_shortcut_button(
    frame: &mut Frame,
    scene: &mut Scene,
    content: Line<'_>,
    shortcut: &str,
    rect: Rect,
    state: impl Into<ButtonState>,
    enabled: bool,
    compact: bool,
) {
    let state = state.into();
    let label_width = content.width();
    let key_width = super::keycaps::hint_width(shortcut);
    let inner = if !compact && rect.width >= 3 && rect.height >= 3 {
        rounded().inner(rect)
    } else {
        rect
    };
    let group = view::centered_content_area(inner, label_width + 1 + key_width);
    let background = state.style(enabled).bg.unwrap_or(Color::Reset);
    scene_button(frame, scene, Line::default(), rect, state, enabled, compact);
    let label_width = (label_width.min(usize::from(group.width))) as u16;
    frame.render_widget(button_paragraph(content, background, enabled && state == ButtonState::FocusedPressed),
        Rect::new(group.x, group.y, label_width, group.height));
    let key_x = group.x.saturating_add(label_width).saturating_add(1);
    super::keycaps::draw_scene_key(frame, scene,
        Rect::new(key_x, group.y, group.right().saturating_sub(key_x), group.height),
        shortcut, normal().bg(background).fg(if enabled { view::MUTED } else { view::PLACEHOLDER }));
}

/// The same AGENTS control renderer for offscreen, scroll-mounted menu bodies.
/// Keep the complete source rectangle; the Scene transform clips pixels after
/// projection rather than moving rounded corners to a viewport cut.
pub(super) fn buffer_scene_button(
    buffer: &mut Buffer,
    scene: &mut Scene,
    content: Line<'_>,
    rect: Rect,
    state: impl Into<ButtonState>,
    enabled: bool,
    compact: bool,
    unselected_border: Style,
    wrap: bool,
) {
    let state = state.into();
    let boxed = !compact && rect.width >= 3 && rect.height >= 3;
    if scene.enabled && boxed {
        let selection = state.style(enabled);
        let background = selection.bg.unwrap_or(Color::Reset);
        let paragraph = button_paragraph(content, background, enabled && state == ButtonState::FocusedPressed);
        let paragraph = if wrap {
            paragraph.wrap(Wrap { trim: false })
        } else {
            paragraph
        };
        let inner = button_block(background, selection).inner(rect);
        scene.extend_clip(rect);
        scene.buttons.push(graphics::HeaderButton {
            rect,
            label: inner,
            pixel_edges: [0; 4],
            center_contents: false,
            background,
            border: selection.fg.unwrap_or(MENU_BORDER),
            rounded_left: true,
            rounded_right: true,
        });
        // ANSI never paints an outer rectangular backing underneath the rounded
        // SIXEL shape. Only the label slot receives its matching interior fill.
        Block::default().style(normal()).render(rect, buffer);
        paragraph.render(inner, buffer);
    } else {
        render_buffer_button(
            buffer,
            content,
            rect,
            state,
            enabled,
            compact,
            unselected_border,
            wrap,
        );
    }
}

pub(super) fn buffer_button(
    buffer: &mut Buffer,
    content: Line<'_>,
    rect: Rect,
    state: impl Into<ButtonState>,
    enabled: bool,
    compact: bool,
    unselected_border: Style,
) {
    render_buffer_button(
        buffer,
        content,
        rect,
        state.into(),
        enabled,
        compact,
        unselected_border,
        false,
    );
}

fn render_buffer_button(
    buffer: &mut Buffer,
    content: Line<'_>,
    rect: Rect,
    state: ButtonState,
    enabled: bool,
    compact: bool,
    unselected_border: Style,
    wrap: bool,
) {
    if rect.is_empty() {
        return;
    }
    let background = state.style(enabled).bg.unwrap_or(Color::Reset);
    let paragraph = button_paragraph(content, background, enabled && state == ButtonState::FocusedPressed);
    let paragraph = if wrap {
        paragraph.wrap(Wrap { trim: false })
    } else {
        paragraph
    };
    let highlighted = state != ButtonState::Idle && enabled;
    let boxed = !compact && rect.width >= 3 && rect.height >= 3;
    if boxed {
        let border = if highlighted {
            normal().fg(MENU_SELECTED_BORDER)
        } else {
            unselected_border
        };
        let inner = rounded().inner(rect);
        button_block(Color::Reset, border).render(rect, buffer);
        paragraph.render(inner, buffer);
    } else {
        paragraph.render(rect, buffer);
    }
}

pub(super) fn editor_header(
    frame: &mut Frame,
    scene: &mut Scene,
    title: Line<'_>,
    icon: Option<super::graphics::IconKind>,
    close: Option<bool>,
) -> Rect {
    menu_layout::after_divider(view::editor_header(frame, scene, title, icon, close))
}

pub(super) fn header_at(
    frame: &mut Frame,
    scene: &mut Scene,
    area: Rect,
    title: Line<'_>,
    icon: Option<super::graphics::IconKind>,
    close: Option<bool>,
) -> Rect {
    scene.extend_clip(area);
    menu_layout::after_divider(view::menu_header_at(
        frame, scene, area, title, icon, close, 6,
    ))
}

pub(super) fn table_heading(
    frame: &mut Frame,
    scene: &mut Scene,
    raw_body: Rect,
    heading_rows: u16,
    columns: &[(&str, Rect)],
    divider_position_half_rows: u32,
) -> Rect {
    let layout = menu_layout::table_layout(raw_body, heading_rows);
    for (label, rect) in columns {
        let rect = rect.intersection(layout.headings);
        if !rect.is_empty() {
            frame.render_widget(Paragraph::new(*label).style(normal().fg(MUTED)), rect);
        }
    }
    view::menu_divider_at(frame, scene, layout.divider, divider_position_half_rows);
    layout.rows
}

pub(super) fn table_row(
    frame: &mut Frame,
    scene: &mut Scene,
    rect: Rect,
    selected: bool,
    compact: bool,
) -> Rect {
    if rect.is_empty() {
        return rect;
    }
    let background = if selected {
        Color::Rgb(30, 25, 41)
    } else {
        Color::Reset
    };
    let style = normal().bg(background);
    frame.render_widget(Block::default().style(normal()), rect);
    if compact {
        frame.render_widget(Block::default().style(style), rect);
        return rect;
    }
    let block = rounded()
        .style(style)
        .border_style(style.fg(view::button_border(selected)));
    let content = block.inner(rect);
    if scene.enabled {
        scene.buttons.push(graphics::HeaderButton {
            rect,
            label: content,
            pixel_edges: [0; 4],
            center_contents: false,
            background,
            border: view::button_border(selected),
            rounded_left: true,
            rounded_right: true,
        });
        scene.extend_clip(rect);
        frame.render_widget(Block::default().style(style), content);
    } else {
        frame.render_widget(block, rect);
    }
    content
}

pub(super) struct EditorFooter {
    pub body: Rect,
    pub divider: Rect,
    pub text: Rect,
    pub hint: Rect,
    pub save: Rect,
    pub cancel: Rect,
    pub compact: bool,
}

pub(super) fn editor_footer(
    inner: Rect,
    save_label: &str,
    feedback: &str,
    keyboard_hint: &str,
) -> EditorFooter {
    let padding = (if inner.width >= 96 { 2 } else { 1 }).min(inner.width / 2);
    let text_width = inner.width.saturating_sub(padding * 2).max(1);
    let padded = |rect: Rect| {
        Rect::new(
            rect.x.saturating_add(padding),
            rect.y,
            rect.width.saturating_sub(padding * 2),
            rect.height,
        )
    };
    let feedback_rows = if feedback.is_empty() {
        0
    } else {
        Paragraph::new(feedback)
            .wrap(Wrap { trim: false })
            .line_count(text_width)
            .min(3)
            .min(u16::MAX as usize) as u16
    };
    let hint_rows = if keyboard_hint.is_empty() {
        0
    } else {
        keycaps::hint_rows(keyboard_hint, text_width)
    };
    let minimum_body_rows = 1 + LABEL_CONTROL_BLANK_ROWS + MENU_CONTROL_HEIGHT;
    let layout = menu_layout::action_bar(inner, feedback_rows, hint_rows, minimum_body_rows);
    let body = Rect::new(
        layout.body.x.saturating_add(padding),
        layout.body.y,
        layout.body.width.saturating_sub(padding.saturating_add(2)),
        layout.body.height,
    );
    let button_height = if layout.compact {
        1
    } else {
        MENU_CONTROL_HEIGHT
    };
    let roomy = inner.width >= 96 && !layout.compact;
    let preferred_save = (save_label.width() as u16 + 4).max(if roomy { 21 } else { 12 });
    let preferred_cancel = if roomy { 16 } else { 12 };
    let actions_width = layout.actions.width;
    let group_width = actions_width.min(preferred_save + preferred_cancel + 1);
    let save_width = preferred_save.min(group_width.saturating_sub(9));
    let cancel_width = group_width.saturating_sub(save_width + 1);
    let buttons_x = layout.actions.right().saturating_sub(group_width);
    let save = Rect::new(
        buttons_x,
        layout.actions.y,
        save_width,
        button_height.min(layout.actions.height),
    );
    let cancel = Rect::new(
        save.right().saturating_add(1),
        layout.actions.y,
        cancel_width,
        button_height.min(layout.actions.height),
    );
    EditorFooter {
        body,
        divider: layout.divider,
        text: padded(layout.feedback),
        hint: padded(layout.hints),
        save,
        cancel,
        compact: layout.compact,
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;

    #[test]
    fn active_control_keeps_semantic_ink_and_discloses_keyboard_focus() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 3, 1));
        for (x, focused, enabled) in [(0, false, true), (1, true, true), (2, true, false)] {
            buffer_button(&mut buf,
                Line::styled("A", Style::default().fg(Color::Green)), Rect::new(x, 0, 1, 1),
                ButtonState::new(focused, true), enabled, true, Style::default());
        }
        assert_eq!(buf[(0,0)].bg, buf[(1,0)].bg);
        assert_eq!(buf[(1,0)].fg, Color::Green);
        for x in 0..3 {
            assert_eq!(buf[(x,0)].modifier.contains(Modifier::UNDERLINED), x == 1);
        }
    }

    #[test]
    fn editor_footer_keeps_feedback_and_actions_visible_in_tight_viewport() {
        let inner = Rect::new(3, 4, 16, 7);
        let feedback = "CRITICAL: validation failed";
        let hint = "Ctrl+S Save · Esc Cancel · Alt+Enter Continue";
        let mut terminal = Terminal::new(TestBackend::new(28, 16)).unwrap();
        let mut layout = None;

        terminal
            .draw(|frame| {
                let footer = editor_footer(inner, "Save", feedback, hint);
                frame.render_widget(Paragraph::new("Title field"), footer.body);
                frame.render_widget(
                    Paragraph::new(feedback).wrap(Wrap { trim: false }),
                    footer.text,
                );
                keycaps::draw_hint(frame, footer.hint, hint);
                if !footer.divider.is_empty() {
                    frame.render_widget(
                        Block::default().borders(ratatui::widgets::Borders::TOP),
                        footer.divider,
                    );
                }
                frame.render_widget(Paragraph::new("Save"), footer.save);
                frame.render_widget(Paragraph::new("Cancel"), footer.cancel);
                layout = Some(footer);
            })
            .unwrap();

        let footer = layout.unwrap();
        let buffer = terminal.backend().buffer();
        let rendered = (inner.y..inner.bottom())
            .flat_map(|y| (inner.x..inner.right()).map(move |x| buffer[(x, y)].symbol()))
            .collect::<String>();

        assert!(footer.body.height > 0);
        assert!(footer.text.height > 0);
        assert!(footer.save.width > 0);
        assert!(footer.cancel.width > 0);
        assert!(rendered.contains("Title field"));
        assert!(rendered.contains("CRITICAL"));
        assert!(rendered.contains("Save"));
        assert!(rendered.contains("Cancel"));
        assert_eq!(footer.divider.height, 0);
        assert!(!overlaps(footer.body, footer.text));
        assert!(!overlaps(footer.body, footer.divider));
        assert!(!overlaps(footer.body, footer.save));
        assert!(!overlaps(footer.body, footer.cancel));
        assert!(!overlaps(footer.text, footer.divider));
        assert!(!overlaps(footer.hint, footer.divider));
        assert!(!overlaps(footer.divider, footer.save));
        assert!(!overlaps(footer.divider, footer.cancel));
        assert!(within(inner, footer.body));
        assert!(within(inner, footer.text));
        assert!(within(inner, footer.hint));
        assert!(within(inner, footer.save));
        assert!(within(inner, footer.cancel));
    }

    fn overlaps(left: Rect, right: Rect) -> bool {
        !left.intersection(right).is_empty()
    }

    fn within(outer: Rect, inner: Rect) -> bool {
        inner.x >= outer.x
            && inner.y >= outer.y
            && inner.right() <= outer.right()
            && inner.bottom() <= outer.bottom()
    }
}
