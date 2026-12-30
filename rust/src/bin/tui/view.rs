use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use herdr_trackr::types::{Status, Task, TaskConfig, TaskKind, UserMode};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState, Widget, Wrap,
    },
};
use unicode_general_category::{GeneralCategory, get_general_category};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{
    App, DagCameraRequest, DashboardView, MenuHover, ProjectAction, ProjectActivity, ToolbarHover,
    form::{FORM_TASK_KINDS, Field, Form, FormStop},
    input::VisualLine,
    menu::ButtonState,
};

pub const MAUVE: Color = Color::Magenta;
pub const MUTED: Color = Color::Reset;
pub const RED: Color = Color::Red;
pub const CYAN: Color = Color::Cyan;
pub const YELLOW: Color = Color::Yellow;
pub const GREEN: Color = Color::Green;
pub const PLACEHOLDER: Color = Color::DarkGray;
pub const FOCUS: Color = Color::LightBlue;
pub(super) const MUTED_AMBER: Color = Color::Rgb(180, 151, 70);

pub fn normal() -> Style {
    Style::default().fg(Color::Reset).bg(Color::Reset)
}
pub(super) fn rounded() -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(normal().fg(MAUVE))
        .style(normal())
}

fn kanban_task_area(column: Rect, cleanup: Rect) -> Rect {
    let inner = rounded().inner(column);
    let left_clearance = inner.width.saturating_sub(1).min(2);
    let top = inner.y + 1.min(inner.height);
    let bottom = if cleanup.is_empty() { inner.bottom() } else { cleanup.y };
    Rect::new(
        inner.x.saturating_add(left_clearance),
        top,
        inner.width.saturating_sub(left_clearance),
        bottom.saturating_sub(top).saturating_sub(1),
    )
}

pub(super) fn centered_content_area(inner: Rect, content_width: usize) -> Rect {
    let width = u16::try_from(content_width)
        .unwrap_or(u16::MAX)
        .min(inner.width);
    let horizontal_slack = inner.width.saturating_sub(width);
    Rect::new(
        inner.x + horizontal_slack.div_ceil(2),
        inner.y + inner.height.saturating_sub(1) / 2,
        width,
        1.min(inner.height),
    )
}

pub(super) fn toolbar_button(
    frame: &mut Frame,
    mut content: Line<'_>,
    rect: Rect,
    style: Style,
    paint: Style,
    label_padding: usize,
    graphics: Option<(
        &mut super::graphics::Scene,
        Option<(super::graphics::IconKind, Color)>,
    )>,
) {
    let background = paint.bg.unwrap_or(Color::Reset);
    let style = style.bg(background);
    if background != Color::Reset {
        for span in &mut content.spans {
            span.style = span.style.bg(background);
        }
    }
    let block = rounded().style(style).border_style(paint);
    let boxed = rect.height >= 3;
    let inner = if boxed { block.inner(rect) } else { rect };
    let mut graphics = graphics.filter(|(scene, _)| scene.enabled);
    let icon = graphics
        .as_ref()
        .and_then(|(_, icon)| *icon)
        .filter(|_| inner.width >= 2);
    let label_width =
        if icon.is_some() && usize::from(inner.width) < content.width() + 3 + label_padding {
            0
        } else {
            content.width()
        };
    if boxed {
        if let Some((scene, _)) = graphics.as_mut() {
            // The rounded raster owns its fill. Native border-cell backgrounds
            // would leak a rectangular focus/pressed highlight beyond it.
            frame.render_widget(Block::default().style(normal()), rect);
            frame.render_widget(Block::default().style(style), inner);
            scene.extend_clip(rect);
            scene.buttons.push(super::graphics::HeaderButton {
                rect,
                label: inner,
                pixel_edges: [0; 4],
                center_contents: false,
                background,
                border: paint.fg.unwrap_or(MENU_BORDER),
                rounded_left: true,
                rounded_right: true,
            });
        } else {
            frame.render_widget(block.style(style.bg(Color::Reset))
                .border_style(paint.bg(Color::Reset)), rect);
            frame.render_widget(Block::default().style(style), inner);
        }
    } else {
        frame.render_widget(Block::default().style(style), rect);
    }
    let icon_width = if icon.is_some() { 2 } else { 0 };
    let gap = usize::from(icon.is_some() && label_width > 0);
    let group = centered_content_area(inner, icon_width + gap + label_width);
    if let (Some((scene, _)), Some((kind, color))) = (graphics, icon) {
        scene.icons.push(super::graphics::Icon {
            heading: false,
            rect: Rect::new(group.x, group.y, icon_width as u16, group.height),
            kind,
            color,
            background: style.bg.unwrap_or(Color::Reset),
            gradient: None,
        });
    }
    let label_offset = (icon_width + gap) as u16;
    let content_area = Rect::new(
        group.x + label_offset,
        group.y,
        group.width.saturating_sub(label_offset),
        group.height,
    );
    if label_width > 0 {
        frame.render_widget(Paragraph::new(content).style(style), content_area);
    }
}

const ANIMATION_STEPS: usize = 12;
const DOING_STEP_MS: u128 = 100;
const TRANSITION_STEP_MS: u128 = DOING_STEP_MS / 3;
const MAGIC_STOPS: usize = 14;
const GRADIENT_PERIOD_MS: u128 = 1_800;
const DOING_STOPS: usize = 14;
const PAUSE_STOPS: usize = 14;
const STANDARD_HOVER_PALETTE: [Color; 14] = [
    Color::DarkGray,
    Color::Rgb(138, 138, 138),
    Color::Rgb(148, 148, 148),
    Color::Rgb(158, 158, 158),
    Color::Rgb(168, 168, 168),
    Color::Rgb(178, 178, 178),
    Color::Rgb(188, 188, 188),
    Color::Rgb(198, 198, 198),
    Color::Rgb(208, 208, 208),
    Color::Rgb(218, 218, 218),
    Color::Rgb(228, 228, 228),
    Color::Rgb(238, 238, 238),
    Color::Rgb(248, 248, 248),
    Color::White,
];

fn task_kind_hues(kind: TaskKind) -> (f64, f64) {
    match kind {
        TaskKind::Standard => (210.0, 230.0),
        TaskKind::AgenticLoop => (42.0, 60.0),
        TaskKind::PromptUserToCompleteTask => (105.0, 145.0),
        TaskKind::AskUser => (285.0, 325.0),
    }
}

pub(super) fn hsl_to_rgb(hue: f64, saturation: f64, lightness: f64) -> Color {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let sector = hue / 60.0;
    let intermediate = chroma * (1.0 - (sector % 2.0 - 1.0).abs());
    let (red, green, blue) = match sector.floor() as u8 {
        0 => (chroma, intermediate, 0.0),
        1 => (intermediate, chroma, 0.0),
        2 => (0.0, chroma, intermediate),
        3 => (0.0, intermediate, chroma),
        4 => (intermediate, 0.0, chroma),
        _ => (chroma, 0.0, intermediate),
    };
    let match_lightness = lightness - chroma / 2.0;
    let channel = |value: f64| ((value + match_lightness) * 255.0).round() as u8;
    Color::Rgb(channel(red), channel(green), channel(blue))
}
fn high_contrast_lightness(index: usize, stop_count: usize) -> f64 {
    0.28 + 0.54 * index as f64 / (stop_count - 1) as f64
}

fn task_kind_lightness(kind: TaskKind) -> (f64, f64) {
    if kind == TaskKind::Standard {
        (0.40, 0.86)
    } else {
        (0.28, 0.82)
    }
}

fn task_kind_stop(kind: TaskKind, index: usize) -> Color {
    palette_stop(task_kind_hues(kind), task_kind_lightness(kind), index)
}

fn palette_stop((start, end): (f64, f64), (low, high): (f64, f64), index: usize) -> Color {
    debug_assert!(index < STANDARD_HOVER_PALETTE.len());
    let hue = start + (end - start) * index as f64 / (STANDARD_HOVER_PALETTE.len() - 1) as f64;
    hsl_to_rgb(
        hue,
        0.86,
        low + (high - low) * index as f64 / (STANDARD_HOVER_PALETTE.len() - 1) as f64,
    )
}

pub(super) fn task_kind_base(kind: TaskKind) -> Color {
    match kind {
        TaskKind::Standard => Color::Rgb(137, 180, 250),
        TaskKind::AgenticLoop => Color::Yellow,
        TaskKind::PromptUserToCompleteTask => Color::Green,
        TaskKind::AskUser => Color::Magenta,
    }
}

pub(super) fn task_title_style(task: &Task, accent: Color, style: Style) -> Style {
    if super::failed_terminal_task(task) {
        style.fg(RED)
    } else if task.task_kind == TaskKind::Standard {
        style.fg(accent)
    } else {
        style
    }
}

pub(super) fn task_accent(app: &App, task: &Task) -> Color {
    if task.task_kind == TaskKind::Standard {
        task_owner_accent(app, task)
    } else {
        task_kind_base(task.task_kind)
    }
}

fn task_kind_symbol(kind: TaskKind) -> Option<&'static str> {
    match kind {
        TaskKind::Standard => None,
        TaskKind::AgenticLoop => Some("↻"),
        TaskKind::PromptUserToCompleteTask => Some("♙"),
        TaskKind::AskUser => Some("🗨"),
    }
}

fn task_kind_explanation(kind: TaskKind) -> String {
    let explanation = match kind {
        TaskKind::Standard => "Run once, optionally with a checklist or subagents.",
        TaskKind::AgenticLoop => "Repeat until the end condition is met.",
        TaskKind::PromptUserToCompleteTask => "Wait for a person to complete the work.",
        TaskKind::AskUser => "Ask through the selected workspace agent.",
    };
    task_kind_symbol(kind).map_or_else(
        || explanation.to_owned(),
        |symbol| format!("{explanation} {symbol}"),
    )
}

fn task_kind_focus(kind: TaskKind) -> Color {
    task_kind_base(kind)
}

fn form_focus_color(form: &Form) -> Color {
    if form.is_list_maker() {
        orchestrate_accent()
    } else {
        task_kind_focus(form.task_kind)
    }
}

fn magic_stop(index: usize) -> Color {
    debug_assert!(index < MAGIC_STOPS);
    let hue = 150.0 + 130.0 * index as f64 / (MAGIC_STOPS - 1) as f64;
    hsl_to_rgb(hue, 0.9, 0.62)
}

fn orchestrate_accent() -> Color {
    magic_stop(0)
}

fn magic_color(position: f64) -> Color {
    let stop = (position.rem_euclid(1.0) * MAGIC_STOPS as f64).floor() as usize;
    magic_stop(stop.min(MAGIC_STOPS - 1))
}

fn doing_stop(index: usize) -> Color {
    debug_assert!(index < DOING_STOPS);
    let hue = 42.0 + 18.0 * index as f64 / (DOING_STOPS - 1) as f64;
    hsl_to_rgb(hue, 0.9, high_contrast_lightness(index, DOING_STOPS))
}

fn doing_color(position: f64) -> Color {
    let stop = (position.rem_euclid(1.0) * DOING_STOPS as f64).floor() as usize;
    doing_stop(stop.min(DOING_STOPS - 1))
}

fn pause_stop(index: usize) -> Color {
    debug_assert!(index < PAUSE_STOPS);
    let phase = index as f64 / (PAUSE_STOPS - 1) as f64;
    let pulse = 1.0 - (2.0 * phase - 1.0).abs();
    hsl_to_rgb(0.0, 0.9, 0.27 + 0.52 * pulse)
}

fn cyclic_phase_position(index: usize, character_count: usize, elapsed_ms: u128) -> f64 {
    let character_count = character_count.max(1) as f64;
    let phase = (elapsed_ms % GRADIENT_PERIOD_MS) as f64 / GRADIENT_PERIOD_MS as f64;
    (index as f64 / character_count + phase) % 1.0
}

pub(super) fn orchestrate_line(text: &str, elapsed_ms: u128) -> Line<'_> {
    let character_count = text.chars().count();
    Line::from(
        text.char_indices()
            .enumerate()
            .map(|(index, (start, character))| {
                let position = cyclic_phase_position(index, character_count, elapsed_ms);
                Span::styled(
                    &text[start..start + character.len_utf8()],
                    normal().fg(magic_color(position)),
                )
            })
            .collect::<Vec<_>>(),
    )
}

fn is_combining_mark(character: char) -> bool {
    matches!(
        get_general_category(character),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

fn blocks_orchestrate_boundary(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || is_combining_mark(character)
}

fn standalone_orchestrate_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    const TOKEN: &str = "orchestrate";
    text.char_indices()
        .enumerate()
        .filter_map(|(start_character, (start_byte, _))| {
            let end_byte = start_byte.checked_add(TOKEN.len())?;
            let candidate = text.get(start_byte..end_byte)?;
            let end_character = start_character + TOKEN.len();
            (candidate.eq_ignore_ascii_case(TOKEN)
                && text[..start_byte]
                    .chars()
                    .next_back()
                    .is_none_or(|character| !blocks_orchestrate_boundary(character))
                && text[end_byte..]
                    .chars()
                    .next()
                    .is_none_or(|character| !blocks_orchestrate_boundary(character)))
            .then_some(start_character..end_character)
        })
        .collect()
}

#[cfg(test)]
fn has_standalone_orchestrate(text: &str) -> bool {
    !standalone_orchestrate_ranges(text).is_empty()
}

fn user_text_line_with_context(
    full_text: &str,
    text: &str,
    character_offset: usize,
    base: Style,
    selection: Option<(usize, usize)>,
    elapsed_ms: u128,
) -> Line<'static> {
    let matches = standalone_orchestrate_ranges(full_text);
    let selection = selection.map(|(start, end)| (start.min(end), start.max(end)));
    if matches.is_empty() && selection.is_none() {
        return Line::from(Span::styled(text.to_owned(), base));
    }
    let mut spans = Vec::new();
    let mut segment = String::new();
    let mut segment_style = None;
    for (local_index, character) in text.chars().enumerate() {
        let index = character_offset + local_index;
        let selected = selection.is_some_and(|(start, end)| start <= index && index < end);
        let style = if selected {
            base.add_modifier(Modifier::REVERSED)
        } else if let Some(range) = matches
            .iter()
            .find(|range| range.start <= index && index < range.end)
        {
            base.fg(magic_color(cyclic_phase_position(
                index - range.start,
                range.len(),
                elapsed_ms,
            )))
        } else {
            base
        };
        if segment_style.is_some_and(|current| current != style) {
            spans.push(Span::styled(
                std::mem::take(&mut segment),
                segment_style.unwrap(),
            ));
        }
        if segment.is_empty() {
            segment_style = Some(style);
        }
        segment.push(character);
    }
    if let Some(style) = segment_style {
        spans.push(Span::styled(segment, style));
    }
    Line::from(spans)
}

pub(super) fn user_text_line(text: &str, base: Style, elapsed_ms: u128) -> Line<'static> {
    user_text_line_with_context(text, text, 0, base, None, elapsed_ms)
}

fn is_magic_palette_color(color: Color) -> bool {
    (0..MAGIC_STOPS).any(|index| color == magic_stop(index))
}

fn buffer_rect_contains_magic(buffer: &Buffer, rect: Rect) -> bool {
    (rect.y..rect.bottom())
        .any(|y| (rect.x..rect.right()).any(|x| is_magic_palette_color(buffer[(x, y)].fg)))
}

fn visible_input_lines_have_orchestrate(
    full_text: &str,
    lines: &[VisualLine],
    first_row: usize,
    row_count: usize,
    left: usize,
    width: usize,
    selection: Option<(usize, usize)>,
) -> bool {
    if row_count == 0 || width == 0 {
        return false;
    }
    let matches = standalone_orchestrate_ranges(full_text);
    let visible_right = left.saturating_add(width);
    let selection = selection.map(|(start, end)| (start.min(end), start.max(end)));
    lines.iter().skip(first_row).take(row_count).any(|line| {
        matches.iter().any(|range| {
            let start = range.start.max(line.start);
            let end = range.end.min(line.end);
            if start >= end {
                return false;
            }
            let local_start = start - line.start;
            let local_end = end - line.start;
            let mut column = line
                .text
                .chars()
                .take(local_start)
                .map(|character| character.width().unwrap_or(0))
                .sum::<usize>();
            line.text
                .chars()
                .skip(local_start)
                .take(local_end - local_start)
                .enumerate()
                .any(|(offset, character)| {
                    let character_width = character.width().unwrap_or(0);
                    let visible =
                        column < visible_right && column.saturating_add(character_width) > left;
                    let index = start + offset;
                    let selected = selection.is_some_and(|(selection_start, selection_end)| {
                        selection_start <= index && index < selection_end
                    });
                    column = column.saturating_add(character_width);
                    visible && !selected
                })
        })
    })
}

fn doing_line(text: &str, elapsed_ms: u128) -> Line<'_> {
    let character_count = text.chars().count().max(1) as f64;
    let phase = (elapsed_ms % GRADIENT_PERIOD_MS) as f64 / GRADIENT_PERIOD_MS as f64;
    Line::from(
        text.char_indices()
            .enumerate()
            .map(|(index, (start, character))| {
                let position = (index as f64 / character_count - phase).rem_euclid(1.0);
                Span::styled(
                    &text[start..start + character.len_utf8()],
                    normal().fg(doing_color(position)),
                )
            })
            .collect::<Vec<_>>(),
    )
}

fn pause_line(text: &str, elapsed_ms: u128) -> Line<'_> {
    let stop =
        ((elapsed_ms % GRADIENT_PERIOD_MS) * PAUSE_STOPS as u128 / GRADIENT_PERIOD_MS) as usize;
    Line::from(Span::styled(text, normal().fg(pause_stop(stop))))
}

pub(super) fn standard_hover_line(text: &str, elapsed_ms: u128) -> Line<'_> {
    standard_hover_line_at(text, elapsed_ms, 0)
}

fn standard_hover_color(index: usize, columns: usize, elapsed_ms: u128) -> Color {
    let position = cyclic_phase_position(index, columns, elapsed_ms);
    let stop = (position * STANDARD_HOVER_PALETTE.len() as f64).floor() as usize;
    STANDARD_HOVER_PALETTE[stop.min(STANDARD_HOVER_PALETTE.len() - 1)]
}

fn standard_hover_line_at(text: &str, elapsed_ms: u128, offset: usize) -> Line<'_> {
    let columns = text.chars().count() + offset;
    Line::from(
        text.char_indices()
            .enumerate()
            .map(|(index, (start, character))| {
                Span::styled(
                    &text[start..start + character.len_utf8()],
                    normal().fg(standard_hover_color(index + offset, columns, elapsed_ms)),
                )
            })
            .collect::<Vec<_>>(),
    )
}

pub(super) fn task_kind_hover_line(text: &str, kind: TaskKind, elapsed_ms: u128) -> Line<'_> {
    palette_hover_line(
        text,
        task_kind_hues(kind),
        task_kind_lightness(kind),
        elapsed_ms,
    )
}

fn palette_hover_line(
    text: &str,
    hues: (f64, f64),
    lightness: (f64, f64),
    elapsed_ms: u128,
) -> Line<'_> {
    let character_count = text.chars().count();
    Line::from(
        text.char_indices()
            .enumerate()
            .map(|(index, (start, character))| {
                let position = cyclic_phase_position(index, character_count, elapsed_ms);
                let stop = (position * STANDARD_HOVER_PALETTE.len() as f64).floor() as usize;
                Span::styled(
                    &text[start..start + character.len_utf8()],
                    normal().fg(palette_stop(
                        hues,
                        lightness,
                        stop.min(STANDARD_HOVER_PALETTE.len() - 1),
                    )),
                )
            })
            .collect::<Vec<_>>(),
    )
}

fn task_kind_gradient_spans<'a>(
    text: &'a str,
    kind: TaskKind,
    accent: Color,
    elapsed_ms: u128,
    cell_offset: usize,
    cell_count: usize,
) -> Vec<Span<'a>> {
    let mut position = cell_offset;
    let palette: [Color; STANDARD_HOVER_PALETTE.len()] = std::array::from_fn(|index| {
        if kind == TaskKind::Standard {
            owner_accent_stop(accent, index)
        } else {
            task_kind_stop(kind, index)
        }
    });
    UnicodeSegmentation::graphemes(text, true)
        .map(|grapheme| {
            let phase = cyclic_phase_position(position, cell_count, elapsed_ms);
            let stop = (phase * STANDARD_HOVER_PALETTE.len() as f64).floor() as usize;
            position = position.saturating_add(grapheme.width());
            Span::styled(grapheme, normal().fg(palette[stop.min(palette.len() - 1)]))
        })
        .collect()
}

fn owner_accent_stop(color: Color, index: usize) -> Color {
    let Color::Rgb(r, g, b) = color else {
        return color;
    };
    let phase = index as f64 / (STANDARD_HOVER_PALETTE.len() - 1) as f64;
    let channel = |value: u8| {
        if phase < 0.5 {
            (f64::from(value) * (0.65 + phase * 0.7)).round() as u8
        } else {
            (f64::from(value) + f64::from(255 - value) * (phase - 0.5) * 0.7).round() as u8
        }
    };
    Color::Rgb(channel(r), channel(g), channel(b))
}

pub(super) fn task_kind_tab<'a>(
    text: &'a str,
    kind: TaskKind,
    selected: bool,
    hovered: bool,
    elapsed_ms: u128,
) -> (Line<'a>, Color) {
    palette_tab(
        text,
        task_kind_base(kind),
        MenuTextAnimation::TaskKind(kind),
        selected,
        hovered,
        elapsed_ms,
    )
}

pub(super) fn palette_tab(
    text: &str,
    base: Color,
    animation: MenuTextAnimation,
    selected: bool,
    hovered: bool,
    elapsed_ms: u128,
) -> (Line<'_>, Color) {
    let line = if hovered {
        menu_control_line(text, base, Some(animation), elapsed_ms)
    } else {
        Line::from(Span::styled(text, normal().fg(base)))
    };
    let border = button_border(selected);
    (line, border)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MenuTextAnimation {
    Neutral,
    Cyan,
    Green,
    Red,
    Orchestrate,
    TaskKind(TaskKind),
}

pub(super) fn menu_control_line<'a>(
    text: &'a str,
    color: Color,
    animation: Option<MenuTextAnimation>,
    elapsed_ms: u128,
) -> Line<'a> {
    match animation {
        Some(MenuTextAnimation::Neutral) => standard_hover_line(text, elapsed_ms),
        Some(MenuTextAnimation::Cyan) => {
            palette_hover_line(text, (175.0, 210.0), (0.28, 0.82), elapsed_ms)
        }
        Some(MenuTextAnimation::Green) => play_hover_line(text, elapsed_ms),
        Some(MenuTextAnimation::Red) => pause_line(text, elapsed_ms),
        Some(MenuTextAnimation::Orchestrate) => orchestrate_line(text, elapsed_ms),
        Some(MenuTextAnimation::TaskKind(kind)) => task_kind_hover_line(text, kind, elapsed_ms),
        None => Line::from(Span::styled(text, normal().fg(color))),
    }
}
fn cancel_colors(focused: bool) -> (Color, Color) {
    (Color::Gray, button_border(focused))
}

fn gradient_phase(elapsed_ms: u128) -> usize {
    ((elapsed_ms % GRADIENT_PERIOD_MS) * ANIMATION_STEPS as u128 / GRADIENT_PERIOD_MS) as usize
}

fn transition_phase(app: &mut App, column: usize) -> Option<usize> {
    let started = app.transition_started[column]?;
    let phase = (started.elapsed().as_millis() / TRANSITION_STEP_MS) as usize;
    if phase < ANIMATION_STEPS {
        Some(phase)
    } else {
        app.transition_started[column] = None;
        None
    }
}

fn kanban_transition_animation_active(app: &App) -> bool {
    matches!(app.dashboard_view, DashboardView::Kanban)
        && [0, 2]
            .into_iter()
            .any(|column| app.transition_started[column].is_some())
}

fn wave_spans(text: &str, color: Color, highlight: Color, phase: usize) -> Vec<Span<'static>> {
    text.chars()
        .enumerate()
        .map(|(index, character)| {
            let distance = (index + ANIMATION_STEPS - phase) % ANIMATION_STEPS;
            let style = match distance {
                0..=2 => normal().fg(highlight),
                3..=5 => normal().fg(color),
                _ => normal().fg(color).add_modifier(Modifier::DIM),
            };
            Span::styled(character.to_string(), style)
        })
        .collect()
}

fn play_hover_line(text: &str, elapsed_ms: u128) -> Line<'static> {
    Line::from(wave_spans(
        text,
        GREEN,
        Color::LightGreen,
        gradient_phase(elapsed_ms),
    ))
}

/// Shared Play/Pause text treatment for toolbar actions and playback status.
pub(super) fn playback_line(
    text: &str,
    paused: bool,
    animated: bool,
    elapsed_ms: u128,
) -> Line<'_> {
    menu_control_line(
        text,
        if paused { RED } else { GREEN },
        animated.then_some(if paused {
            MenuTextAnimation::Red
        } else {
            MenuTextAnimation::Green
        }),
        elapsed_ms,
    )
}

pub(super) fn toolbar_control(target: &Target) -> Option<ToolbarHover> {
    match target {
        Target::New => Some(ToolbarHover::New),
        Target::Agents => Some(ToolbarHover::Agents),
        Target::Connect => Some(ToolbarHover::Connect),
        Target::Edit => Some(ToolbarHover::Edit),
        Target::Duplicate => Some(ToolbarHover::Duplicate),
        Target::Delete => Some(ToolbarHover::Delete),
        Target::ListMaker => Some(ToolbarHover::ListMaker),
        Target::Decisions => Some(ToolbarHover::Decisions),
        Target::Refresh => Some(ToolbarHover::Refresh),
        Target::Play => Some(ToolbarHover::Play),
        Target::KanbanAgent => Some(ToolbarHover::Owner(1)),
        Target::KanbanAgentPrev => Some(ToolbarHover::Owner(-1)),
        Target::KanbanAgentFocus => Some(ToolbarHover::Owner(0)),
        _ => None,
    }
}

fn toolbar_target_is_hovered(hovered: Option<&MenuHover>, target: &Target) -> bool {
    matches!(hovered, Some(MenuHover::Toolbar(control)) if Some(*control) == toolbar_control(target))
}

fn toolbar_target_is_selected(selected: Option<ToolbarHover>, target: &Target) -> bool {
    selected.is_some() && selected == toolbar_control(target)
}

fn toolbar_animation_enabled(
    hovered: Option<&MenuHover>,
    selected: Option<ToolbarHover>,
    target: &Target,
    actionable: bool,
) -> bool {
    actionable
        && (toolbar_target_is_hovered(hovered, target)
            || toolbar_target_is_selected(selected, target))
}

pub(super) fn toolbar_control_colors(_target: &Target, available: bool) -> (Color, Color) {
    if !available {
        (Color::DarkGray, button_border(false))
    } else {
        (Color::Reset, button_border(false))
    }
}

fn menu_target_is_hovered(hovered: Option<&MenuHover>, target: &Target) -> bool {
    matches!(
        (hovered, target),
        (Some(MenuHover::TaskKind(hovered)), Target::TaskKind(target)) if hovered == target
    ) || matches!(
        (hovered, target),
        (Some(MenuHover::Selector(hovered)), Target::Field(target)) if hovered == target
    ) || matches!(
        (hovered, target),
        (Some(MenuHover::Arrow(hovered_field, hovered_next)), Target::Arrow(target_field, target_next))
            if hovered_field == target_field && hovered_next == target_next
    ) || matches!(
        (hovered, target),
        (Some(MenuHover::Save), Target::Save)
            | (Some(MenuHover::Cancel), Target::Cancel)
            | (Some(MenuHover::ConfirmDelete), Target::ConfirmDelete)
            | (Some(MenuHover::CancelDelete), Target::CancelDelete)
    )
}

fn menu_animation(
    hovered: Option<&MenuHover>,
    target: &Target,
    enabled: bool,
) -> Option<MenuTextAnimation> {
    if !enabled || !menu_target_is_hovered(hovered, target) {
        return None;
    }
    Some(match target {
        Target::Save => MenuTextAnimation::Green,
        Target::ConfirmDelete => MenuTextAnimation::Red,
        _ => MenuTextAnimation::Neutral,
    })
}

fn form_menu_animation(
    hovered: Option<&MenuHover>,
    target: &Target,
    busy: bool,
    blocked: bool,
    compact: bool,
) -> Option<MenuTextAnimation> {
    let enabled = !busy && !compact && (!matches!(target, Target::Save) || !blocked);
    menu_animation(hovered, target, enabled)
}

fn form_save_animation(
    hovered: Option<&MenuHover>,
    busy: bool,
    blocked: bool,
    compact: bool,
    orchestrate: bool,
) -> Option<MenuTextAnimation> {
    form_menu_animation(hovered, &Target::Save, busy, blocked, compact).map(|animation| {
        if orchestrate {
            MenuTextAnimation::Orchestrate
        } else {
            animation
        }
    })
}

fn hovered_boxed_control_is_visible(app: &App) -> bool {
    app.geometry.hits.iter().any(|hit| {
        hit.content.width > 0
            && hit.content.height > 0
            && menu_target_is_hovered(app.menu_hovered.as_ref(), &hit.target)
    })
}

fn visible_unselected_hovered_task(app: &App) -> bool {
    let Some(hovered_id) = app.hovered_task_id else {
        return false;
    };
    if app.dashboard_view == DashboardView::Kanban
        && app
            .selected_task()
            .is_some_and(|task| task.id == hovered_id)
    {
        return false;
    }
    app.geometry.hits.iter().any(|hit| {
        if hit.content.width == 0 || hit.content.height == 0 {
            return false;
        }
        match &hit.target {
            Target::DagTask(index)
            | Target::DagCondition(index)
            | Target::ChecklistToggle(index) => app
                .tasks
                .get(*index)
                .is_some_and(|task| task.id == hovered_id),
            Target::Task(column, row) => {
                let Some(status) = [Status::Todo, Status::Doing, Status::Done].get(*column) else {
                    return false;
                };
                app.tasks
                    .iter()
                    .filter(|task| task.status == *status && app.kanban_matches(task))
                    .nth(*row)
                    .is_some_and(|task| task.id == hovered_id)
            }
            _ => false,
        }
    })
}

pub(super) fn continuous_animation_active(app: &App) -> bool {
    if app.roster.active {
        return app.roster.animation_active();
    }
    if app.afk_deletions.iter().any(|ghost| {
        Some(ghost.event.task.project_id) == app.project_id
            && ghost.started.elapsed().as_millis() < 1600
    }) {
        return true;
    }
    if app.interventions.animation_active()
        || app.inspector.hovered_tab.is_some()
        || app.inspector.hovered_control.is_some()
    {
        return true;
    }
    if app.project_files.history_open() {
        return false;
    }
    if app.connections.generating()
        || app.connections.modal()
        || app.connections.picking
        || app.connections.animated_route_visible()
        || (app.form.is_none()
            && app.deleting.is_none()
            && app.dashboard_view == DashboardView::Kanban
            && app.geometry.hits.iter().any(|hit| {
                hit.content.width > 0
                    && hit.content.height > 0
                    && app
                        .task_id_for_target(&hit.target)
                        .is_some_and(|id| app.selected_task().is_some_and(|task| task.id == id))
            }))
    {
        return true;
    }
    if visible_unselected_hovered_task(app) {
        return true;
    }
    if app.geometry.dynamic_text_visible {
        return true;
    }
    if app.deleting.is_some() {
        return hovered_boxed_control_is_visible(app)
            && menu_animation(
                app.menu_hovered.as_ref(),
                &match app.menu_hovered {
                    Some(MenuHover::ConfirmDelete) => Target::ConfirmDelete,
                    Some(MenuHover::CancelDelete) => Target::CancelDelete,
                    _ => return false,
                },
                !app.busy,
            )
            .is_some();
    }

    if let Some(form) = app.form.as_ref() {
        if app.busy
            && form.task_id.is_none()
            && form.is_list_maker()
            && form.validation().is_none()
            && !form.uncertain
            && app.geometry.hits.iter().any(|hit| {
                hit.content.width > 0
                    && hit.content.height > 0
                    && matches!(&hit.target, Target::Save)
            })
        {
            return true;
        }
        if !hovered_boxed_control_is_visible(app) {
            return false;
        }
        return match app.menu_hovered.as_ref() {
            Some(MenuHover::TaskKind(_)) => !app.busy,
            Some(MenuHover::Selector(field)) => {
                !app.busy
                    && form.focus != *field
                    && *field != Field::Mode
                    && form.input(*field).is_none()
            }
            Some(MenuHover::Arrow(_, _)) => !app.busy,
            Some(MenuHover::Save) => {
                let blocked = form.validation().is_some() || form.uncertain;
                form_save_animation(
                    app.menu_hovered.as_ref(),
                    app.busy,
                    blocked,
                    false,
                    form.task_id.is_none() && form.is_list_maker(),
                )
                .is_some()
            }
            Some(MenuHover::Cancel) => form_menu_animation(
                app.menu_hovered.as_ref(),
                &Target::Cancel,
                app.busy,
                false,
                false,
            )
            .is_some(),
            _ => false,
        };
    }

    if !app.busy
        && !app.connections.picking
        && matches!(
            app.menu_hovered,
            Some(MenuHover::Dashboard(_) | MenuHover::UserPresence(_) | MenuHover::DagDirection | MenuHover::CleanCompleted)
        )
    {
        return true;
    }

    if !app.busy
        && matches!(
            app.menu_hovered,
            Some(
                MenuHover::ProjectRename
                    | MenuHover::ProjectDelete
                    | MenuHover::ProjectGoals
                    | MenuHover::ProjectConfirmDelete
                    | MenuHover::ProjectCancel
                    | MenuHover::ProjectSave
                    | MenuHover::ProjectLoad
            )
        )
    {
        return true;
    }

    if app.queue.playing
        || app
            .project_activity
            .values()
            .any(|state| *state == ProjectActivity::Running)
        || kanban_transition_animation_active(app)
    {
        return true;
    }
    [
        Target::New,
        Target::Agents,
        Target::Connect,
        Target::Edit,
        Target::Duplicate,
        Target::Delete,
        Target::ListMaker,
        Target::Decisions,
        Target::Refresh,
        Target::Play,
        Target::KanbanAgentPrev,
        Target::KanbanAgent,
        Target::KanbanAgentFocus,
    ]
    .iter()
    .any(|target| {
        toolbar_control_is_visible(app, target)
            && toolbar_animation_enabled(
                app.menu_hovered.as_ref(),
                app.toolbar_selected,
                target,
                toolbar_control(target).is_some_and(|control| app.toolbar_presented(control)),
            )
    })
}

#[derive(Clone, Debug)]
pub enum Target {
    Project(usize),
    ProjectCreate,
    ProjectPopup,
    ProjectRename,
    ProjectDelete,
    ProjectGoals,
    ProjectGoalsInput { lines: Vec<VisualLine> },
    ProjectGoalsRail { maximum: usize },
    ProjectGoalsSave,
    Completion(super::completion::Control),
    ProjectSave,
    ProjectLoad,
    ProjectFile(usize),
    ProjectFileOpen,
    ProjectFileCancel,
    ProjectFilePage(bool),
    Window(herdr_trackr::window_control::WindowAction),
    ProjectNameInput {
        lines: Vec<VisualLine>,
        left: usize,
        content: Rect,
    },
    ProjectRenameSave,
    ProjectConfirmDelete,
    ProjectCancel,
    Play,
    New,
    Agents,
    Edit,
    Duplicate,
    Delete,
    ListMaker,
    Decisions,
    Refresh,
    KanbanTab,
    DagTab,
    KanbanAgent,
    KanbanAgentPrev,
    KanbanAgentFocus,
    UserPresence(herdr_trackr::types::UserMode),
    Connect,
    Dock(super::inspector::Action),
    DagTask(usize),
    DagCondition(usize),
    DagZoom,
    DagDirection,
    CleanCompleted,
    ChecklistToggle(usize),
    ChecklistBody(usize),
    TodoChild {
        task: usize,
        phase: usize,
        item: Option<usize>,
    },
    Task(usize, usize),
    Field(Field),
    Arrow(Field, bool),
    TaskKind(TaskKind),
    ResizeInput(Field),
    Input {
        field: Field,
        lines: Vec<VisualLine>,
        first_row: usize,
        left: usize,
    },
    Save,
    Cancel,
    ConfirmDelete,
    CancelDelete,
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub rect: Rect,
    pub content: Rect,
    pub target: Target,
}

impl Hit {
    pub(super) fn plain(rect: Rect, target: Target) -> Self {
        Self {
            rect,
            content: rect,
            target,
        }
    }

    pub(super) fn boxed(rect: Rect, target: Target) -> Self {
        Self {
            rect,
            content: rounded().inner(rect),
            target,
        }
    }

    pub(super) fn segment(rect: Rect, target: Target) -> Self {
        if rect.width >= 3 && rect.height >= 3 { Self::boxed(rect, target) }
        else { Self::plain(rect, target) }
    }
}

#[derive(Default)]
pub struct Geometry {
    pub hits: Vec<Hit>,
    pub(super) form_stops: Vec<(FormStop, Rect)>,
    pub fifo_drop_hits: Vec<(Rect, usize)>,
    pub routing: super::connection::RoutingGeometry,
    pub body: Rect,
    pub project_tabs: Rect,
    pub(super) owner_control: Rect,
    pub details: Rect,
    pub body_height: u16,
    pub description_width: usize,
    pub columns: [Rect; 3],
    pub(super) kanban_tasks: [Rect; 3],
    pub dag: Rect,
    pub dag_headings: Vec<(Rect, super::KanbanAgent)>,
    pub(super) dag_context_headers: Vec<(Rect, super::graph_lanes::Owner)>,
    pub dag_columns: usize,
    pub dag_visible_start: usize,
    pub dag_visible_end: usize,
    pub dag_min_pan_x: i32,
    pub dag_min_pan_y: i32,
    pub dag_max_pan_x: i32,
    pub dag_max_pan_y: i32,
    dag_projection: Option<DagTransform>,
    pub dag_panning: bool,
    // Only ghost-free ordinary frames can donate layout-derived world metadata.
    // The suffix after this prefix contains live FIFO arrowheads, not layout data.
    dag_routing_stamp: Option<(std::sync::Arc<()>, usize)>,
    dynamic_text_visible: bool,
}

impl Geometry {
    pub(super) fn move_form_focus(&self, form: &mut Form, key: KeyCode) {
        let stops = &self.form_stops;
        if stops.is_empty() {
            return;
        }
        let focus = form.stop();
        let current = stops.iter().position(|&(stop, _)| stop == focus);
        let next = match key {
            KeyCode::Tab => Some(current.map_or(0, |i| (i + 1) % stops.len())),
            KeyCode::BackTab => Some(current.map_or(stops.len() - 1, |i| (i + stops.len() - 1) % stops.len())),
            _ => directional_index(stops.iter().map(|&(_, rect)| rect), current, key),
        };
        if let Some(i) = next {
            form.focus_stop(stops[i].0);
        }
    }

    pub(super) fn dag_root_origin(&self, index: usize) -> Option<((f64, f64), f64)> {
        let transform = self.dag_projection?;
        let root = self.routing.anchors.get(index)?.rect;
        Some((transform.precise_point(f64::from(root.x), f64::from(root.y)), transform.scale))
    }

    pub fn dag_heading_at(&self, x: u16, y: u16) -> bool {
        self.dag_headings.iter().any(|(rect, _)| contains(*rect, x, y))
            && !self.hits.iter().any(|hit| {
                matches!(
                    hit.target,
                    Target::DagZoom | Target::DagDirection | Target::CleanCompleted | Target::ProjectPopup
                ) && contains(hit.rect, x, y)
            })
    }

    pub fn target(&self, x: u16, y: u16) -> Option<(Target, Rect)> {
        if self.dag_heading_at(x, y) {
            return None;
        }
        self.hits
            .iter()
            .rev()
            .find(|hit| contains(hit.rect, x, y))
            .map(|hit| (hit.target.clone(), hit.rect))
    }
}

fn clipped_to(rect: Rect, clip: Rect) -> Rect {
    let left = rect.x.max(clip.x);
    let top = rect.y.max(clip.y);
    let right = rect.right().min(clip.right());
    let bottom = rect.bottom().min(clip.bottom());
    Rect::new(
        left,
        top,
        right.saturating_sub(left),
        bottom.saturating_sub(top),
    )
}

fn toolbar_control_is_visible(app: &App, target: &Target) -> bool {
    let control = toolbar_control(target);
    control.is_some()
        && app.geometry.hits.iter().any(|hit| {
            hit.content.width > 0
                && hit.content.height > 0
                && toolbar_control(&hit.target) == control
        })
}
pub fn contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}

fn menu_icon(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    rect: Rect,
    kind: super::graphics::IconKind,
    heading: bool,
    fallback: &str,
) {
    if rect.is_empty() {
        return;
    }
    if !scene.enabled {
        frame.render_widget(Paragraph::new(fallback).style(normal().fg(MAUVE)), rect);
        return;
    }
    // Leave the identity projection implicit: later labels and controls extend
    // this Scene's clip, and must not be clipped to the icon's initial bounds.
    scene.extend_clip(rect);
    scene.icons.push(super::graphics::Icon {
        heading,
        rect,
        kind,
        color: MAUVE,
        background: Color::Reset,
        gradient: None,
    });
}

fn menu_icon_fallback(kind: super::graphics::IconKind, overview: bool) -> &'static str {
    use super::graphics::IconKind;
    match kind {
        IconKind::New => "+",
        IconKind::Edit => "✎",
        IconKind::Target => "◎",
        IconKind::Delete => "×",
        IconKind::Connect => "↔",
        IconKind::Orchestrate => "✦",
        IconKind::Load => "↥",
        IconKind::Save => "↓",
        IconKind::Refresh => "↻",
        IconKind::Decisions => "!",
        IconKind::TaskPerson => "P",
        IconKind::TaskMessage => "?",
        IconKind::Keyboard => "⌨",
        IconKind::BotCompact if !overview => "AI",
        _ => "",
    }
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    app.task_numbers();
    app.cancel_inactive_input_resizes();
    app.afk_deletions
        .retain(|ghost| ghost.started.elapsed().as_millis() < 1600);
    let pixel_graphics = app.connections.scene.enabled;
    app.connections.scene.reset(pixel_graphics);
    app.connections.route_emphasis_visible = false;
    app.dag_labels_scene.reset(pixel_graphics);
    app.task_drag_scene.reset(pixel_graphics);
    app.project_tabs_scene.reset(pixel_graphics);
    app.header_scene.reset(pixel_graphics);
    app.kanban_control_scene.reset(pixel_graphics);
    app.form_scene.reset(pixel_graphics);
    app.popup_scene.reset(pixel_graphics);
    app.popup_scene.overlay = true;
    app.popup_scene.native_overlay = false;
    app.inspector.scene.reset(pixel_graphics);
    app.usage_display.scene.reset(pixel_graphics);
    app.interventions.scene.reset(pixel_graphics);
    if app.form.is_some()
        || (app.roster.active && !app.roster.renaming())
        || app.deleting.is_some()
        || app.connections.modal()
        || app.todos.active
        || app.project_files.history_open()
    {
        app.usage_display.clear();
        // These screens do not paint the header, so no tab animation can drain
        // its final frame. Settle it rather than scheduling invisible redraws.
        app.project_tab_scroll.motion = None;
    }
    let elapsed_ms = app.started.elapsed().as_millis();
    app.connections.scene.elapsed_ms = elapsed_ms;
    app.task_drag_scene.elapsed_ms = elapsed_ms;
    app.header_scene.elapsed_ms = elapsed_ms;
    app.form_scene.elapsed_ms = elapsed_ms;
    app.popup_scene.elapsed_ms = elapsed_ms;
    if app.roster.active {
        // Name-only edits are overlays; full roster editors still own the frame.
        app.sync_roster_inventory();
        app.roster.project_playback_available = app.project_playback_restriction().is_none();
    }
    if app.roster.active && !app.roster.renaming() {
        app.geometry = Geometry::default();
        app.roster.draw(
            frame,
            &mut app.header_scene,
            &app.managed_agents,
            &app.tasks,
            &app.models,
            app.models_loading,
            app.queue.playing,
            app.projects
                .iter()
                .find(|project| Some(project.id) == app.project_id)
                .map_or(1, |project| project.max_parallel_tasks),
        );
        app.roster.draw_context_dialog(frame, &mut app.popup_scene);
        if app.roster.header_close_visible() {
            let focused = app.roster.close_focused();
            window_control_icon(
                frame,
                &mut app.header_scene,
                editor_close(frame.area()),
                super::graphics::IconKind::Close,
                "x",
                focused,
                ButtonState::from(focused),
            );
        }
        return;
    }
    if app.todos.active {
        app.geometry = Geometry::default();
        app.todos.draw(frame, &mut app.header_scene);
        return;
    }
    if app.project_files.history_open() {
        let mut geometry = Geometry::default();
        frame.render_widget(Block::default().style(normal()), frame.area());
        super::project_files::draw(frame, app, &mut geometry);
        app.geometry = geometry;
        return;
    }
    if app.connections.modal() && app.form.is_none() {
        app.connections.draw(
            frame,
            &app.models,
            &app.hierarchy,
            app.started.elapsed().as_millis(),
            &mut app.form_scene,
        );
        let focused = app.connections.close_focused();
        window_control_icon(
            frame,
            &mut app.header_scene,
            editor_close(frame.area()),
            super::graphics::IconKind::Close,
            "x",
            focused,
            ButtonState::from(focused),
        );
        return;
    }
    let mut geometry = Geometry::default();
    let mut usage_tooltip = Rect::default();
    frame.render_widget(Block::default().style(normal()), frame.area());
    if app.deleting.is_some() {
        deletion(frame, app, &mut geometry);
    } else if let Some(goals) = app.form.as_mut().and_then(|form| form.goals.as_mut()).filter(|g| g.completion.open) {
        completion_sheet(frame, &mut app.popup_scene, &mut geometry.hits, &mut goals.completion, "Orchestrate · Completion check", elapsed_ms);
    } else if app.form.is_some() {
        form_view(frame, app, &mut geometry);
        let close = editor_close(frame.area());
        if !close.is_empty() {
            geometry.hits.push(Hit::plain(close, Target::Cancel));
        }
        let focused = app.form.as_ref().is_some_and(|form| form.header_close);
        window_control_icon(
            frame,
            &mut app.header_scene,
            close,
            super::graphics::IconKind::Close,
            "x",
            focused,
            ButtonState::from(focused),
        );
    } else {
        let project_tabs = board(frame, app, &mut geometry);
        render_project_tabs(frame, app, &mut geometry, project_tabs);
        let pointer = app.hover_pointer;
        usage_tooltip = app.usage_display.draw_tooltip(
            frame,
            &app.queue.usage,
            pixel_graphics,
            super::usage_display::now_ms(),
        );
        if usage_tooltip.is_empty()
            && toolbar_target_is_hovered(app.menu_hovered.as_ref(), &Target::Play)
            && let Some(reason) = app.playback_blocked_reason(app.queue.playing)
            && let Some(hit) = geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::Play))
        {
            usage_tooltip = hover_box(frame, hover_anchor(hit.rect, pointer), reason, &mut 0, &mut app.usage_display.scene).0;
        }
        if usage_tooltip.is_empty()
            && app
                .selected_task()
                .is_some_and(|task| task.native_source.is_some())
            && toolbar_target_is_hovered(app.menu_hovered.as_ref(), &Target::Duplicate)
            && let Some(hit) = geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::Duplicate))
        {
            usage_tooltip = hover_box(
                frame, hover_anchor(hit.rect, pointer),
                "Duplicate copies the saved prompt and model to a managed Default task in To do. The original record and OMP session stay unchanged. Nothing starts automatically.",
                &mut 0, &mut app.usage_display.scene,
            ).0;
        }
        if usage_tooltip.is_empty()
            && let Some(MenuHover::UserPresence(mode)) = app.menu_hovered
            && let Some(hit) = geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::UserPresence(value) if value == mode))
        {
            let description = match mode {
                UserMode::Afk => {
                    "Deletes Ask User and Prompt User to Complete Task tasks when they reach execution."
                }
                UserMode::Active => {
                    "Allows Ask prompts and task-completion requests."
                }
            };
            usage_tooltip = hover_box(frame, hover_anchor(hit.rect, pointer), description, &mut 0, &mut app.usage_display.scene).0;
        }
        if usage_tooltip.is_empty()
            && let Some(MenuHover::Checklist(index)) = app.menu_hovered
            && let Some(hit) = geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::ChecklistToggle(value) if value == index))
        {
            let expanded = app
                .tasks
                .get(index)
                .is_some_and(|task| app.native_todos.expanded(task));
            usage_tooltip = hover_box(
                frame,
                hover_anchor(hit.rect, pointer),
                if expanded {
                    "Collapse checklist"
                } else {
                    "Expand checklist"
                },
                &mut 0,
                &mut app.usage_display.scene,
            )
            .0;
        }
        if usage_tooltip.is_empty() && geometry.routing.ordinary_graph && !app.connections.picking
            && let Some((pair, exit, hit)) = app.connections.hovered_portal_end()
        {
            let (remote, endpoint, prefix) = if exit {
                (&pair.target, &pair.target_endpoint, "Destination")
            } else {
                (&pair.source, &pair.source_endpoint, "Origin")
            };
            if let Some((name, _)) = geometry.routing.agent_lanes.get(endpoint.column) {
                let label = format!("{prefix}: {name} · {}", super::inspector::task_label(app, remote));
                usage_tooltip = hover_box(frame, hover_anchor(hit, pointer), label, &mut 0, &mut app.usage_display.scene).0;
            }
        }
        render_project_action(frame, app, &mut geometry, elapsed_ms);
        app.graph_lanes.draw_menu(frame, &mut geometry, &mut app.popup_scene);
        super::inspector::draw_overlay(frame, app, &mut geometry);
    }
    super::project_files::draw(frame, app, &mut geometry);
    super::interventions::draw(frame, app, &mut geometry);
    if app.roster.renaming() {
        app.roster.draw(
            frame,
            &mut app.popup_scene,
            &app.managed_agents,
            &app.tasks,
            &app.models,
            app.models_loading,
            app.queue.playing,
            app.projects.iter().find(|project| Some(project.id) == app.project_id)
                .map_or(1, |project| project.max_parallel_tasks),
        );
        geometry.hits.push(Hit::plain(app.popup_scene.clip, Target::ProjectPopup));
    }
    let popup = geometry
        .hits
        .iter()
        .find(|hit| matches!(hit.target, Target::ProjectPopup))
        .map_or(Rect::default(), |hit| hit.rect);
    let popup = if pixel_graphics { rounded().inner(popup) } else { popup };
    // Only native text needs protection from connector glyph clearance.
    // Never cut a rectangular hole under the rounded raster perimeter.
    let native_cover = if pixel_graphics {
        rounded().inner(usage_tooltip)
    } else {
        usage_tooltip
    };
    app.project_tabs_scene.tab_exclusion = popup;
    app.header_scene.tab_exclusion = popup;
    app.kanban_control_scene.tab_exclusion = popup;
    app.inspector.scene.tab_exclusion = popup;
    app.connections.scene.native_text = native_cover;
    app.connections.scene.tab_exclusion = popup;
    app.dag_labels_scene.tab_exclusion = popup;
    app.usage_display.scene.tab_exclusion = popup;
    app.geometry = geometry;
}

pub(super) fn hover_anchor(target: Rect, pointer: Option<ratatui::layout::Position>) -> Rect {
    pointer.filter(|&p| target.contains(p)).map_or(target, |p| Rect::new(p.x, p.y, 1, 1))
}

/// Native tooltip text, with a pixel-composited perimeter when available.
pub(super) fn hover_box<'a>(
    frame: &mut Frame,
    anchor: Rect,
    content: impl Into<ratatui::text::Text<'a>>,
    scroll: &mut u16,
    scene: &mut super::graphics::Scene,
) -> (Rect, u16) {
    let screen = frame.area();
    if screen.width < 4 || screen.height < 3 {
        return (Rect::default(), 0);
    }
    let content = content.into();
    let width = (content.width() + 2).min(72).min(usize::from(screen.width)) as u16;
    let paragraph = Paragraph::new(content)
        .style(normal())
        .wrap(Wrap { trim: false });
    let rows = paragraph.line_count(width.saturating_sub(2));
    let height = (rows + 2).min(usize::from(screen.height.saturating_sub(1))) as u16;
    let prefer_x = if anchor.width == 1 { anchor.right() } else { anchor.x };
    let x = if prefer_x.saturating_add(width) <= screen.right() {
        prefer_x
    } else {
        anchor.x.saturating_sub(width).max(screen.x)
    };
    let y = if anchor.bottom().saturating_add(height) <= screen.bottom() {
        anchor.bottom()
    } else {
        anchor.y.saturating_sub(height).max(screen.y)
    };
    let rect = Rect::new(
        x.min(screen.right().saturating_sub(width)),
        y,
        width,
        height,
    );
    let maximum = rows
        .saturating_sub(usize::from(height.saturating_sub(2)))
        .min(usize::from(u16::MAX)) as u16;
    *scroll = (*scroll).min(maximum);
    let block = rounded().border_style(normal().fg(Color::DarkGray));
    let inner = block.inner(rect);
    if scene.enabled {
        // Leave *both* the original terminal cells and the underlying SIXEL
        // artwork untouched outside the curve. Its opaque inner half covers
        // the old border-cell glyphs; the label cutout exposes only our text.
        scene.clip = rect;
        scene.overlay = true;
        scene.buttons.push(super::graphics::HeaderButton {
            rect,
            label: inner,
            pixel_edges: [0; 4],
            center_contents: false,
            background: Color::Reset,
            border: Color::DarkGray,
            rounded_left: true,
            rounded_right: true,
        });
        frame.render_widget(Clear, inner);
        frame.render_widget(paragraph.scroll((*scroll, 0)), inner);
    } else {
        // ANSI has one glyph and one background per cell, not subcell alpha.
        // Keep the visible background of each replaced corner (including
        // reversed selections); don't invent a default-colored square there.
        let corners = [
            (rect.x, rect.y), (rect.right() - 1, rect.y),
            (rect.x, rect.bottom() - 1), (rect.right() - 1, rect.bottom() - 1),
        ].map(|position| {
            let cell = &frame.buffer_mut()[position];
            (position, cell.bg, cell.fg, cell.modifier.contains(Modifier::REVERSED))
        });
        frame.render_widget(Clear, rect);
        frame.render_widget(paragraph.scroll((*scroll, 0)).block(block), rect);
        for (position, bg, fg, reversed) in corners {
            let cell = &mut frame.buffer_mut()[position];
            if reversed {
                cell.set_fg(fg).set_bg(Color::DarkGray);
                cell.modifier.insert(Modifier::REVERSED);
            } else {
                cell.set_bg(bg);
            }
        }
    }
    (rect, maximum)
}

pub(super) const DAG_ZOOM_LEVELS: u8 = 12;
pub(super) const DAG_DEFAULT_ZOOM: u8 = 4;

pub(super) const DAG_EDGE: Color = Color::Rgb(238, 237, 242);
const DAG_NEUTRAL: Color = Color::Rgb(198, 195, 207);
const DAG_COMPLETE: Color = Color::Rgb(139, 212, 80);
const DAG_LOOP: Color = Color::Rgb(249, 226, 76);
const DAG_NATIVE: Color = Color::Rgb(155, 214, 230);
const DAG_CARD: Color = Color::Rgb(20, 18, 27);
// World-space widths: ordinary cards retain their original minimum and may
// grow as wide as the loop's condition box. Zoom only projects this geometry.
const DAG_TASK_MIN_WIDTH: i32 = 39;
const DAG_TASK_MAX_WIDTH: i32 = 53;
const DAG_LOOP_TEXT_WIDTH: usize = (DAG_TASK_MAX_WIDTH - 4) as usize;

fn dag_task_color(task: &Task) -> Color {
    match task.task_kind {
        TaskKind::Standard => DAG_NEUTRAL,
        TaskKind::AgenticLoop => DAG_LOOP,
        TaskKind::PromptUserToCompleteTask => DAG_COMPLETE,
        TaskKind::AskUser => Color::Rgb(216, 164, 232),
    }
}

fn dag_viewport(area: Rect) -> Rect {
    rounded().inner(area)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct DagMetrics {
    pub(super) node_width: i32,
    pub(super) node_height: i32,
    pub(super) horizontal_gutter: i32,
    pub(super) vertical_gutter: i32,
}

pub(super) fn dag_scale(zoom: u8) -> f64 {
    [
        0.5, 0.625, 0.75, 0.875, 1.0, 1.125, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0,
    ][usize::from(zoom.min(DAG_ZOOM_LEVELS - 1))]
}

pub(super) fn dag_routing_metrics(degree: usize) -> DagMetrics {
    // A single canonical scene: zoom never changes wrapping, ports or routing.
    DagMetrics {
        node_width: 33,
        node_height: 9,
        horizontal_gutter: if degree > 0 { 10 } else { 8 },
        vertical_gutter: if degree > 0 { 4 } else { 3 },
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct DagWorldRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl DagWorldRect {
    fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    fn graph_bounds(self, drawing: DagTransform) -> super::graphics::GraphBounds {
        let (x, y) = drawing.screen_point(self.x, self.y);
        super::graphics::GraphBounds {
            x,
            y,
            width: self.width,
            height: self.height,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DagNodePlacement {
    index: usize,
    rect: DagWorldRect,
    column: usize,
    exit_x: i32,
    exit_y: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DagTodoPlacement {
    owner: usize,
    phase: usize,
    item: Option<usize>,
    rect: DagWorldRect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DagPhasePlacement {
    owner: usize,
    phase: usize,
    rect: DagWorldRect,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DagLoopPlacement {
    owner: usize,
    condition: DagWorldRect,
    true_badge: DagWorldRect,
    false_badge: DagWorldRect,
    exit_y: i32,
    routes: [Vec<(i32, i32)>; 4],
}

impl DagLoopPlacement {
    fn new(
        node: DagNodePlacement,
        children: &[DagTodoPlacement],
        phases: &[DagPhasePlacement],
        task: &Task,
    ) -> Self {
        let center = node.rect.x + node.rect.width / 2;
        let condition = DagWorldRect {
            x: center - DAG_TASK_MAX_WIDTH / 2,
            y: node.exit_y + 2,
            width: DAG_TASK_MAX_WIDTH,
            height: 9.max(
                saturating_i32(
                    dag_title_lines(&dag_loop_label(task), DAG_LOOP_TEXT_WIDTH, usize::MAX).len(),
                ) + 4,
            ),
        };
        let true_badge = DagWorldRect {
            x: condition.right() + 2,
            y: condition.y + condition.height / 2 - 1,
            width: 8,
            height: 3,
        };
        let false_badge = DagWorldRect {
            x: center - 4,
            y: condition.bottom() + 2,
            width: 9,
            height: 3,
        };
        let middle = condition.y + condition.height / 2;
        let return_x = true_badge.right() + 3;
        let exit_y = false_badge.bottom() + 1;
        Self {
            owner: node.index,
            condition,
            true_badge,
            false_badge,
            exit_y,
            routes: [
                dag_body_continuation(node, children, phases, (center, condition.y - 1)).points,
                vec![(condition.right(), middle), (true_badge.x - 1, middle)],
                vec![
                    (true_badge.right(), middle),
                    (return_x, middle),
                    (return_x, node.rect.y + node.rect.height / 2),
                    (node.rect.right(), node.rect.y + node.rect.height / 2),
                ],
                vec![(center, condition.bottom()), (center, false_badge.y - 1)],
            ],
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DagTodoRoute {
    owner: usize,
    points: Vec<(i32, i32)>,
    arrow: bool,
}

impl DagTodoRoute {
    fn new(owner: usize, mut points: Vec<(i32, i32)>, arrow: bool) -> Self {
        points.dedup();
        let mut index = 1;
        while index + 1 < points.len() {
            let (a, b, c) = (points[index - 1], points[index], points[index + 1]);
            if (a.0 == b.0 && b.0 == c.0 && (a.1.min(c.1)..=a.1.max(c.1)).contains(&b.1))
                || (a.1 == b.1 && b.1 == c.1 && (a.0.min(c.0)..=a.0.max(c.0)).contains(&b.0))
            {
                points.remove(index);
            } else {
                index += 1;
            }
        }
        Self {
            owner,
            points,
            arrow,
        }
    }

    fn obstacles(&self) -> impl Iterator<Item = super::connection::WorldRect> + '_ {
        self.points.windows(2).map(|segment| {
            let (a, b) = (segment[0], segment[1]);
            super::connection::WorldRect::new(
                a.0.min(b.0),
                a.1.min(b.1),
                (a.0 - b.0).abs() + 1,
                (a.1 - b.1).abs() + 1,
            )
        })
    }
}

// Retain the established lane clearance so viewport chrome never reflows tasks.
const DAG_LANE_HEADER_WIDTH: i32 = 40;

/// Agent identity is independent of task status and execution order.
pub(super) fn task_lane(task: &Task) -> Option<(Option<uuid::Uuid>, &str, &str, Color)> {
    if let Some(agent) = &task.assigned_agent {
        Some((
            Some(agent.id),
            "",
            &agent.name,
            super::roster::color(&agent.color).unwrap_or(DAG_NEUTRAL),
        ))
    } else if let Some(id) = task.agent_id {
        Some((Some(id), "", "Unavailable agent", DAG_NEUTRAL))
    } else if let Some(source) = &task.native_source {
        Some((
            None,
            &source.agent_id,
            &source.agent_name,
            agent_lane_color(Some(&source.agent_id)),
        ))
    } else {
        task.agent_binding.as_ref().map(|agent| {
            (
                None,
                agent.agent_id.as_str(),
                agent.name.as_str(),
                agent_lane_color(Some(&agent.agent_id)),
            )
        })
    }
}

fn task_owner_accent(app: &App, task: &Task) -> Color {
    match app.current_owner(task) {
        Some(super::CurrentOwner::Managed(agent)) => super::roster::color(&agent.color).unwrap_or(DAG_NEUTRAL),
        Some(super::CurrentOwner::Native(id)) => agent_lane_color(Some(id)),
        None => DAG_NEUTRAL,
    }
}

fn task_lane_model(task: &Task) -> &str {
    task.assigned_agent
        .as_ref()
        .map(|agent| agent.model.as_str())
        .or_else(|| {
            task.agent_binding
                .as_ref()
                .map(|agent| agent.model.as_str())
        })
        .or(task.model.as_deref())
        .unwrap_or("")
}

pub(super) fn task_owner_label(task: &Task) -> std::borrow::Cow<'_, str> {
    task_lane(task).map_or(std::borrow::Cow::Borrowed("Unassigned"), |(_, _, name, _)| {
        herdr_trackr::model_catalog::agent_display_label(name, task_lane_model(task))
    })
}

fn recorded_graph_owner(task: &Task) -> (Option<uuid::Uuid>, &str) {
    if let Some(id) = task.agent_id.or_else(|| task.assigned_agent.as_ref().map(|agent| agent.id)) {
        (Some(id), "")
    } else {
        let native = task.native_source.as_ref().map(|source| source.agent_id.as_str())
            .or_else(|| task.agent_binding.as_ref().map(|binding| binding.agent_id.as_str()));
        (None, native.unwrap_or(""))
    }
}

/// History can describe an owner, but only the current roster grants a named lane.
fn graph_owner_index(task: &Task, project: Option<uuid::Uuid>, roster: &[KanbanAgentChoice]) -> Option<usize> {
    if Some(task.project_id) != project {
        return None;
    }
    if let Some(id) = task.agent_id.or_else(|| task.assigned_agent.as_ref().map(|a| a.id)) {
        if task.native_source.is_some() || task.assigned_agent.as_ref()
            .is_some_and(|agent| agent.id != id || agent.project_id != task.project_id) {
            return None;
        }
        return roster.iter().position(|row| row.agent == Some(super::KanbanAgent::Managed(id)));
    }
    roster.iter().position(|row| row.native_sources.iter().any(|pane| pane.matches(task)))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct GraphPane {
    endpoint: String,
    workspace: Option<uuid::Uuid>,
    id: String,
    tab: String,
}

impl GraphPane {
    fn matches(&self, task: &Task) -> bool {
        if let Some(source) = &task.native_source {
            !source.agent_deleted
                && source.endpoint == self.endpoint
                && Some(source.workspace_durable_id) == self.workspace
                && source.agent_id == self.id
                && source.tab_id == self.tab
        } else {
            task.agent_binding.as_ref().is_some_and(|binding|
                binding.agent_id == self.id && binding.tab_id == self.tab)
        }
    }
}

pub(super) fn agent_lane_color(id: Option<&str>) -> Color {
    const COLORS: [Color; 8] = [
        Color::Rgb(137, 180, 250),
        Color::Rgb(166, 227, 161),
        Color::Rgb(250, 179, 135),
        Color::Rgb(203, 166, 247),
        Color::Rgb(148, 226, 213),
        Color::Rgb(245, 194, 231),
        Color::Rgb(249, 226, 175),
        Color::Rgb(116, 199, 236),
    ];
    id.map_or(DAG_NEUTRAL, |id| {
        let hash = id.bytes().fold(2_166_136_261u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
        });
        COLORS[hash as usize % COLORS.len()]
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct KanbanAgentChoice {
    pub agent: Option<super::KanbanAgent>,
    pub label: String,
    pub model: String,
    pub color: Color,
    native_sources: Vec<GraphPane>,
}

pub(super) fn kanban_agent_choices(app: &App) -> Vec<KanbanAgentChoice> {
    use super::KanbanAgent;
    let mut choices: Vec<_> = app.managed_agents.iter()
        .filter(|agent| Some(agent.project_id) == app.project_id)
        .map(|agent| KanbanAgentChoice {
            agent: Some(KanbanAgent::Managed(agent.id)),
            label: herdr_trackr::model_catalog::agent_display_label(&agent.name, &agent.model).into_owned(),
            model: agent.model.clone(),
            color: super::roster::color(&agent.color).unwrap_or(DAG_NEUTRAL),
            native_sources: Vec::new(),
        })
        .collect();
    if !app.roster.hierarchy_available() { return choices; }
    let Some(workspace) = app.live_workspace_id() else { return choices };
    let Some(binding) = app.projects.iter().find(|p| Some(p.id) == app.project_id).map(|p| &p.workspace_binding) else { return choices };
    let Some(endpoint) = &binding.endpoint else { return choices };
    for live in app.hierarchy.agents.iter().filter(|agent| agent.workspace_id == workspace) {
        let pane = GraphPane {
            endpoint: endpoint.clone(),
            workspace: binding.durable_id,
            id: live.id.clone(),
            tab: live.tab_id.clone(),
        };
        if let Some(owner) = app.live_agent_managed_agent(live) {
            if live.id == live.pane_id && let Some(choice) = choices.iter_mut().find(|c| c.agent == Some(KanbanAgent::Managed(owner.id))) {
                choice.native_sources.push(pane);
            }
        } else if live.managed_agent_id.is_none() {
            let observed = app.tasks.iter().rev().find(|task| {
                live.id == live.pane_id && Some(task.project_id) == app.project_id
                    && task.agent_id.is_none() && task.assigned_agent.is_none() && pane.matches(task)
            });
            let model = observed.map_or("", task_lane_model);
            choices.push(KanbanAgentChoice {
                agent: Some(KanbanAgent::Native(live.id.clone())),
                label: herdr_trackr::model_catalog::agent_display_label(&live.name, model).into_owned(),
                model: model.to_owned(),
                color: agent_lane_color(Some(&live.id)),
                native_sources: (live.id == live.pane_id).then_some(pane).into_iter().collect(),
            });
        }
    }
    choices
}

fn kanban_agent_control(frame: &mut Frame, app: &mut App, geometry: &mut Geometry, area: Rect, choices: &[KanbanAgentChoice]) {
    if area.width < 5 || area.height == 0 {
        return;
    }
    let choice = choices
        .iter()
        .find(|choice| choice.agent == app.kanban_agent);
    let previous = Rect::new(area.x, area.y, 3, 1);
    let next = Rect::new(area.right() - 3, area.y, 3, 1);
    let selected = matches!(app.toolbar_selected, Some(ToolbarHover::Owner(_)));
    let actionable = !choices.is_empty() && app.confirmed_project_selected();
    let elapsed_ms = app.started.elapsed().as_millis();
    let part_state = |part| ButtonState::new(
        selected,
        app.pressed_button == Some(MenuHover::Toolbar(ToolbarHover::Owner(part))),
    );
    for (part, rect, glyph, target) in [
        (-1, previous, "‹", Target::KanbanAgentPrev),
        (1, next, "›", Target::KanbanAgent),
    ] {
        let hovered = actionable && toolbar_target_is_hovered(app.menu_hovered.as_ref(), &target);
        let line = menu_control_line(
            glyph,
            if selected { MAUVE } else { Color::White },
            hovered.then_some(MenuTextAnimation::Neutral),
            elapsed_ms,
        );
        super::menu::buffer_button(frame.buffer_mut(), line, rect, part_state(part), actionable, true, normal());
    }
    frame.render_widget(
        Paragraph::new(ellipsis(
            choice.map_or("Agents", |choice| choice.label.as_str()),
            usize::from(area.width.saturating_sub(6)),
        ))
        // The fill conveys focus; the name always identifies its agent by color.
        .style(part_state(0).style(actionable).fg(choice.map_or(PLACEHOLDER, |choice| choice.color)))
        .alignment(Alignment::Center),
        Rect::new(area.x + 3, area.y, area.width.saturating_sub(6), 1),
    );
    if actionable {
        geometry.owner_control = area;
        geometry
            .hits
            .push(Hit::plain(previous, Target::KanbanAgentPrev));
        geometry.hits.push(Hit::plain(next, Target::KanbanAgent));
        geometry.hits.push(Hit::plain(
            Rect::new(area.x + 3, area.y, area.width.saturating_sub(6), 1),
            Target::KanbanAgentFocus,
        ));
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DagAgentLane {
    agent: super::KanbanAgent,
    name: String,
    model: String,
    header_label: std::sync::Arc<str>,
    header_columns: usize,
    header_compact: std::sync::Arc<str>,
    header_compact_columns: usize,
    header_center: i32,
    color: Color,
    rect: DagWorldRect,
    first_task: (i32, i32),
}

impl DagAgentLane {
    fn header(
        &self,
        transform: DagTransform,
        horizontal: bool,
        first: bool,
        last: bool,
    ) -> super::graphics::GraphLaneHeader {
        let project = |value| {
            if horizontal {
                transform.precise_point(0.0, f64::from(value)).1
            } else {
                transform.precise_point(f64::from(value), 0.0).0
            }
        };
        super::graphics::GraphLaneHeader {
            viewport: transform.viewport,
            selected_offset: None,
            start: (!first).then(|| project(if horizontal { self.rect.y } else { self.rect.x })),
            end: (!last).then(|| {
                project(if horizontal {
                    self.rect.bottom()
                } else {
                    self.rect.right()
                })
            }),
            center: project(self.header_center),
            horizontal,
            color: self.color,
            label: self.header_label.clone(),
            columns: self.header_columns,
            compact_label: self.header_compact.clone(),
            compact_columns: self.header_compact_columns,
        }
    }
}

/// Terminals without raster graphics keep one clipped identity in the same band.
/// Upright graphemes advance bottom-to-top in the side label; terminal cells
/// cannot rotate glyph outlines, but retain the reading order and hit region.
fn paint_dag_lane_header(buffer: &mut Buffer, header: &super::graphics::GraphLaneHeader) {
    let rect = header.hit_rect();
    let (dx, dy) = header.selected_offset.unwrap_or_default();
    let (left, top) = (i32::from(rect.x) + dx, i32::from(rect.y) + dy);
    let (right, bottom) = (i32::from(rect.right()) + dx, i32::from(rect.bottom()) + dy);
    let clip = header.viewport.intersection(buffer.area);
    let x0 = left.max(i32::from(clip.x));
    let x1 = right.min(i32::from(clip.right()));
    let y0 = top.max(i32::from(clip.y));
    let y1 = bottom.min(i32::from(clip.bottom()));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let selected = header.selected_offset.is_some();
    let background = match header.color {
        Color::Rgb(r, g, b) if selected => Color::Rgb(28 + r / 8, 21 + g / 8, 34 + b / 8),
        _ if selected => Color::Rgb(44, 35, 49),
        Color::Rgb(r, g, b) => Color::Rgb(12 + r / 8, 10 + g / 8, 18 + b / 8),
        _ => DAG_CARD,
    };
    for y in y0..y1 {
        for x in x0..x1 {
            let cell = &mut buffer[(x as u16, y as u16)];
            // The dragged caption can cross styled node text. Start the
            // opaque header with clean cells rather than inheriting its face.
            cell.reset();
            cell.set_bg(background);
            if selected {
                let edge = if x == left { "▏" }
                    else if x == right - 1 { "▕" }
                    else if y == top { "▔" }
                    else if y == bottom - 1 { "▁" }
                    else { continue };
                cell.set_symbol(edge).set_fg(MENU_SELECTED_BORDER);
            }
        }
    }
    let prefix = "🤖 ";
    let (center, extent, full_width, compact_width) = if header.horizontal {
        (
            i32::from(rect.height) / 2,
            i32::from(rect.height),
            header.label.graphemes(true).count() + prefix.graphemes(true).count(),
            header.compact_label.graphemes(true).count() + prefix.graphemes(true).count(),
        )
    } else {
        (
            header.center.round() as i32 - i32::from(rect.x),
            i32::from(rect.width),
            header.columns + prefix.width(),
            header.compact_columns + prefix.width(),
        )
    };
    let (label, start, _) = header.caption(
        center,
        extent,
        saturating_i32(full_width),
        saturating_i32(compact_width),
        1,
    );
    let mut offset = 0_i32;
    for grapheme in prefix.graphemes(true).chain(label.graphemes(true)) {
        let width = grapheme.width().max(1) as i32;
        let (x, y) = if header.horizontal {
            (
                left + (i32::from(rect.width) - width) / 2,
                bottom - 1 - start - offset,
            )
        } else {
            (left + start + offset, top)
        };
        if x >= x0 && x + width <= x1 && y >= y0 && y < y1 {
            buffer.set_string(
                x as u16,
                y as u16,
                grapheme,
                normal().fg(header.color).bg(background),
            );
        }
        offset += if header.horizontal { 1 } else { width };
    }
}


#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct DagLayout {
    nodes: Vec<DagNodePlacement>,
    group_bounds: Vec<DagWorldRect>,
    children: Vec<DagTodoPlacement>,
    phases: Vec<DagPhasePlacement>,
    todo_routes: Vec<DagTodoRoute>,
    loops: Vec<DagLoopPlacement>,
    agent_lanes: Vec<DagAgentLane>,
    columns: usize,
    world_width: i32,
    world_height: i32,
    content_left: i32,
    content_right: i32,
    horizontal: bool,
    continuation_routes: Vec<DagTodoRoute>,
    sequence: Vec<(usize, usize)>,
}

impl DagLayout {
    fn horizontal_offset(&self, viewport_width: u16, scale: f64) -> f64 {
        let content_width = f64::from(self.content_right - self.content_left) * scale;
        if content_width <= f64::from(viewport_width) {
            ((f64::from(viewport_width) - content_width) / 2.0).floor()
                - f64::from(self.content_left) * scale
        } else {
            0.0
        }
    }

    /// Compact each owner's ordered DAG independently. Authored connections are
    /// routed separately and never become an implicit cross-owner queue edge.
    fn arrange_agent_lanes(
        &mut self,
        display: &DisplayTasks<'_>,
        roster: &[KanbanAgentChoice],
        order: &[super::KanbanAgent],
    ) {
        let mut identities: Vec<_> = roster.iter().enumerate().map(|(index, agent)| (
            index, agent.agent.clone().expect("Graph roster contains only owners"),
            agent.label.clone(), agent.model.clone(), agent.color,
        )).collect();
        let mut owners: Vec<_> = display.iter().map(|entry| {
            graph_owner_index(entry.task, display.project, roster).unwrap_or(roster.len())
        }).collect();
        if owners.contains(&roster.len()) {
            identities.push((roster.len(), super::KanbanAgent::Unassigned, "Unassigned".into(), String::new(), DAG_NEUTRAL));
        }
        if identities.is_empty() {
            return;
        }
        if !order.is_empty() {
            let ranks: std::collections::HashMap<_, _> = order.iter().zip(0..).collect();
            // Unseen owners follow the saved lanes in their canonical roster order.
            identities.sort_unstable_by_key(|(index, agent, ..)| {
                (ranks.get(agent).copied().unwrap_or(usize::MAX), *index)
            });
            let mut positions = vec![0; identities.len()];
            for (position, (source, ..)) in identities.iter().enumerate() {
                positions[*source] = position;
            }
            for owner in &mut owners {
                *owner = positions[*owner];
            }
        }

        // Measure whole owner blocks once, including checklist/loop return rails.
        let mut blocks: Vec<_> = self
            .nodes
            .iter()
            .map(|node| DagWorldRect {
                height: node.exit_y.max(node.rect.bottom()) - node.rect.y + 1,
                ..node.rect
            })
            .collect();
        let include = |block: &mut DagWorldRect, rect: DagWorldRect| {
            let right = block.right().max(rect.right());
            let bottom = block.bottom().max(rect.bottom());
            block.x = block.x.min(rect.x);
            block.y = block.y.min(rect.y);
            block.width = right - block.x;
            block.height = bottom - block.y;
        };
        for child in &self.children {
            include(&mut blocks[child.owner], child.rect);
        }
        for phase in &self.phases {
            include(&mut blocks[phase.owner], phase.rect);
        }
        for route in &self.todo_routes {
            for &(x, y) in &route.points {
                include(
                    &mut blocks[route.owner],
                    DagWorldRect {
                        x,
                        y,
                        width: 1,
                        height: 1,
                    },
                );
            }
        }
        for condition in &self.loops {
            for rect in [
                condition.condition,
                condition.true_badge,
                condition.false_badge,
            ] {
                include(&mut blocks[condition.owner], rect);
            }
            for &(x, y) in condition.routes.iter().flatten() {
                include(
                    &mut blocks[condition.owner],
                    DagWorldRect {
                        x,
                        y,
                        width: 1,
                        height: 1,
                    },
                );
            }
        }
        let label_heights: Vec<_> = identities
            .iter()
            .map(|(_, _, name, model, _)| {
                let width = saturating_i32((name.width() + 8).max(model.width() + 4))
                    .clamp(16, DAG_LANE_HEADER_WIDTH);
                saturating_i32(
                    dag_word_lines(name, (width - 8) as usize).len()
                        + dag_word_lines(model, (width - 4) as usize).len(),
                )
                .max(2)
                    + 2
            })
            .collect();
        let mut extents: Vec<_> = label_heights
            .iter()
            .map(|height| {
                if self.horizontal {
                    (height + 6).max(9)
                } else {
                    DAG_LANE_HEADER_WIDTH + 8
                }
            })
            .collect();
        let mut left_reach = vec![DAG_LANE_HEADER_WIDTH / 2; identities.len()];
        let mut right_reach = left_reach.clone();
        let mut top_reach = vec![0; identities.len()];
        let mut bottom_reach = vec![0; identities.len()];
        for (index, block) in blocks.iter().enumerate() {
            let lane = owners[index];
            if self.horizontal {
                let center = self.nodes[index].rect.y + self.nodes[index].rect.height / 2;
                top_reach[lane] = top_reach[lane].max(center - block.y);
                bottom_reach[lane] = bottom_reach[lane].max(block.bottom() - center);
                extents[lane] = top_reach[lane] + bottom_reach[lane] + label_heights[lane] + 6;
            } else {
                let center = self.nodes[index].rect.x + self.nodes[index].rect.width / 2;
                left_reach[lane] = left_reach[lane].max(center - block.x);
                right_reach[lane] = right_reach[lane].max(block.right() - center);
                extents[lane] = left_reach[lane] + right_reach[lane] + 8;
            }
        }
        let mut offset = 0;
        self.agent_lanes = identities
            .into_iter()
            .enumerate()
            .map(|(index, (_, agent, name, model, color))| {
                let rect = if self.horizontal {
                    DagWorldRect {
                        x: 0,
                        y: offset,
                        width: 0,
                        height: extents[index],
                    }
                } else {
                    DagWorldRect {
                        x: offset,
                        y: 0,
                        width: extents[index],
                        height: 0,
                    }
                };
                offset += extents[index];
                let header_compact: std::sync::Arc<str> = name.clone().into();
                let header_label = header_compact.clone();
                DagAgentLane {
                    agent,
                    header_columns: header_label.width(),
                    header_label,
                    header_compact_columns: name.width(),
                    header_compact,
                    header_center: if self.horizontal {
                        rect.y + label_heights[index] + 3
                    } else {
                        rect.x + left_reach[index] + 4
                    },
                    name,
                    model,
                    color,
                    rect,
                    first_task: if self.horizontal {
                        (
                            4 + DAG_TASK_MIN_WIDTH / 2,
                            rect.y + label_heights[index] + 3,
                        )
                    } else {
                        (rect.x + left_reach[index] + 4, label_heights[index] + 3)
                    },
                }
            })
            .collect();
        let mut cursors: Vec<_> = label_heights
            .iter()
            .map(|height| if self.horizontal { 4 } else { height + 3 })
            .collect();
        let mut previous = vec![None; self.agent_lanes.len()];
        // Sharing a neutral band is not a queue dependency between former owners.
        let mut previous_history = std::collections::HashMap::new();
        let mut bypass = std::collections::HashSet::new();
        let mut shifts = vec![(0, 0); self.nodes.len()];
        self.sequence.clear();
        for (index, block) in blocks.iter().enumerate() {
            let lane = owners[index];
            let node = self.nodes[index];
            let rect = self.agent_lanes[lane].rect;
            shifts[index] = if self.horizontal {
                (
                    cursors[lane] - block.x,
                    rect.y + label_heights[lane] + top_reach[lane] + 3
                        - (node.rect.y + node.rect.height / 2),
                )
            } else {
                (
                    rect.x + left_reach[lane] + 4 - (node.rect.x + node.rect.width / 2),
                    cursors[lane] - block.y,
                )
            };
            let predecessor = if self.agent_lanes[lane].agent == super::KanbanAgent::Unassigned {
                let key = recorded_graph_owner(display.get(index).task);
                previous_history.insert(key, index)
            } else {
                previous[lane]
            };
            if let Some(from) = predecessor {
                self.sequence.push((from, index));
                if previous[lane] != Some(from) {
                    bypass.insert(from);
                }
            }
            if previous[lane].is_none() {
                self.agent_lanes[lane].first_task = (
                    node.rect.x + node.rect.width / 2 + shifts[index].0,
                    node.rect.y + shifts[index].1,
                );
                self.agent_lanes[lane].header_center = if self.horizontal {
                    node.rect.y + node.rect.height / 2 + shifts[index].1
                } else {
                    node.rect.x + node.rect.width / 2 + shifts[index].0
                };
            }
            previous[lane] = Some(index);
            cursors[lane] += if self.horizontal {
                block.width + 10
            } else {
                block.height + 4
            };
        }
        let shift_rect = |rect: &mut DagWorldRect, owner: usize| {
            rect.x += shifts[owner].0;
            rect.y += shifts[owner].1;
        };
        for node in &mut self.nodes {
            shift_rect(&mut node.rect, node.index);
            node.exit_x += shifts[node.index].0;
            node.exit_y += shifts[node.index].1;
            node.column = owners[node.index];
        }
        for child in &mut self.children {
            shift_rect(&mut child.rect, child.owner);
        }
        for phase in &mut self.phases {
            shift_rect(&mut phase.rect, phase.owner);
        }
        for route in &mut self.todo_routes {
            for point in &mut route.points {
                point.0 += shifts[route.owner].0;
                point.1 += shifts[route.owner].1;
            }
        }
        for condition in &mut self.loops {
            shift_rect(&mut condition.condition, condition.owner);
            shift_rect(&mut condition.true_badge, condition.owner);
            shift_rect(&mut condition.false_badge, condition.owner);
            condition.exit_y += shifts[condition.owner].1;
            for point in condition.routes.iter_mut().flatten() {
                point.0 += shifts[condition.owner].0;
                point.1 += shifts[condition.owner].1;
            }
        }
        self.continuation_routes.clear();
        for &(from, to) in &self.sequence {
            let skip = bypass.contains(&from);
            if !self.horizontal && !skip {
                continue;
            }
            let from = self.nodes[from];
            let to = self.nodes[to];
            let band = self.agent_lanes[from.column].rect;
            let loop_group = self.loops.binary_search_by_key(&from.index, |item| item.owner)
                .ok().map(|index| &self.loops[index]);
            let has_body = self.phases.binary_search_by_key(&from.index, |item| item.owner).is_ok();
            let mut points = if let Some(group) = loop_group {
                vec![(from.exit_x, group.false_badge.bottom()), (from.exit_x, from.exit_y)]
            } else if has_body {
                dag_body_continuation(from, &self.children, &self.phases, (from.exit_x, from.exit_y)).points
            } else if self.horizontal {
                vec![(from.rect.right(), from.rect.y + from.rect.height / 2)]
            } else {
                vec![(from.exit_x, from.exit_y)]
            };
            if self.horizontal {
                let target = (to.rect.x - 1, to.rect.y + to.rect.height / 2);
                let rail = blocks[from.index].right() + shifts[from.index].0 + 3;
                if loop_group.is_some() || has_body {
                    points.push((from.exit_x, from.exit_y + 1));
                }
                points.push((rail, points.last().unwrap().1));
                if skip {
                    let side = band.bottom() - 2;
                    let entry = blocks[to.index].x + shifts[to.index].0 - 2;
                    points.extend([(rail, side), (entry, side), (entry, target.1)]);
                } else {
                    points.push((rail, target.1));
                }
                points.push(target);
            } else {
                // Interleaved histories share one band. Bypass intervening cards
                // rather than drawing a fake FIFO arrow through them.
                let target = (to.rect.x + to.rect.width / 2, to.rect.y - 1);
                let rail = band.right() - 2;
                let exit = blocks[from.index].bottom() + shifts[from.index].1 + 1;
                points.extend([(from.exit_x, exit), (rail, exit), (rail, target.1 - 1), (target.0, target.1 - 1), target]);
            }
            self.continuation_routes.push(DagTodoRoute::new(from.index, points, true));
        }
        for (owner, bounds) in blocks.iter_mut().enumerate() {
            shift_rect(bounds, owner);
        }
        self.group_bounds = blocks;
        self.continuation_routes.sort_unstable_by_key(|route| route.owner);
        let length = cursors
            .into_iter()
            .max()
            .unwrap_or(0)
            .max(if self.horizontal {
                DAG_LANE_HEADER_WIDTH + 8
            } else {
                12
            });
        self.world_width = if self.horizontal { length } else { offset };
        self.world_height = if self.horizontal { offset } else { length };
        for lane in &mut self.agent_lanes {
            if self.horizontal {
                lane.rect.width = self.world_width;
            } else {
                lane.rect.height = self.world_height;
            }
        }
        self.columns = if self.horizontal {
            self.nodes.len()
        } else {
            self.agent_lanes.len()
        };
        self.content_left = 0;
        self.content_right = self.world_width;
    }
}

#[derive(Default)]
pub(super) struct TaskGraphCache {
    tasks: Vec<(
        uuid::Uuid,
        TaskKind,
        Option<TaskConfig>,
        Option<herdr_trackr::types::NativeTaskTodo>,
        String,
        Option<String>,
        bool,
        bool,
        bool,
        bool,
        bool,
        bool,
        (Option<uuid::Uuid>, String),
        Option<usize>,
        usize,
        usize,
    )>,
    roster: Vec<KanbanAgentChoice>,
    lane_order: Vec<super::KanbanAgent>,
    projection_revision: u64,
    degree: usize,
    horizontal: bool,
    // Identity of a particular prepared layout, including across cache resets.
    pub(super) layout_stamp: Option<std::sync::Arc<()>>,
    layout: DagLayout,
}

impl TaskGraphCache {
    pub(super) fn lane_keys(&self) -> Vec<super::KanbanAgent> {
        self.layout.agent_lanes.iter().map(|lane| lane.agent.clone()).collect()
    }

    pub(super) fn lane_slot(
        &self, geometry: &Geometry, tasks: &[Task], agent: &herdr_trackr::types::ManagedAgent,
        x: u16, y: u16,
    ) -> Result<Option<(usize, bool)>, &'static str> {
        let stale = "The destination changed. Refresh before moving the task.";
        let transform = geometry.dag_projection.ok_or(stale)?;
        let lane = self.layout.agent_lanes.iter().position(|lane|
            lane.agent == super::KanbanAgent::Managed(agent.id) && lane.model == agent.model
        ).ok_or(stale)?;
        if tasks.len() != geometry.routing.anchors.len() {
            return Err(stale);
        }
        // Anchors include offscreen roots but not deletion ghosts. Native
        // layout advances right in horizontal bands and down in verticals.
        let horizontal = self.layout.horizontal;
        let pointer = f64::from(if horizontal { x } else { y }) + 0.5;
        let mut last = None;
        for (index, anchor) in geometry.routing.anchors.iter().enumerate() {
            if anchor.column != lane || tasks[index].native_source.is_some() { continue; }
            let rect = anchor.rect;
            let center = transform.precise_point(
                f64::from(rect.x) + f64::from(rect.width) / 2.0,
                f64::from(rect.y) + f64::from(rect.height) / 2.0,
            );
            if pointer < if horizontal { center.0 } else { center.1 } {
                return Ok(Some((index, true)));
            }
            last = Some((index, false));
        }
        Ok(last)
    }

    fn prepare(
        &mut self,
        display: &DisplayTasks<'_>,
        projection: &super::todos::Projection,
        degree: usize,
        roster: &[KanbanAgentChoice],
        order: &[super::KanbanAgent],
    ) -> &DagLayout {
        if self.degree != degree
            || self.layout.horizontal != self.horizontal
            || self.projection_revision != projection.revision
            || self.roster != roster
            || self.lane_order != order
            || self.tasks.len() != display.len()
            || self.tasks.iter().zip(display.iter()).any(
                |(
                    (
                        id,
                        kind,
                        config,
                        todo,
                        title,
                        description,
                        steering,
                        images,
                        expanded,
                        loop_metrics,
                        subagent_row,
                        failed,
                        agent,
                        owner,
                        blocker_count,
                        number,
                    ),
                    entry,
                )| {
                    *id != entry.task.id
                        || *number != entry.number
                        || *kind != entry.task.task_kind
                        || config != &entry.task.task_config
                        || title != &entry.task.title
                        || *blocker_count != entry.task.blocked_by.len()
                        || *steering != native_steering(entry.task)
                        || *images != (*steering && !entry.task.images.is_empty())
                        || description.as_deref()
                            != entry.task.description.as_deref().filter(|_| *steering)
                        || *expanded != projection.expanded(entry.task)
                        || *loop_metrics != loop_card_limits(entry.task).is_some()
                        || *subagent_row != subagent_count(entry.task).is_some()
                        || *failed != super::failed_terminal_task(entry.task)
                        || (agent.0, agent.1.as_str()) != recorded_graph_owner(entry.task)
                        || *owner != graph_owner_index(entry.task, display.project, roster)
                        || todo.as_ref()
                            != entry
                                .task
                                .native_source
                                .as_ref()
                                .and_then(|source| source.todo.as_ref())
                },
            )
        {
            self.layout = dag_task_layout(display, projection, degree);
            self.layout.horizontal = self.horizontal;
            self.layout.arrange_agent_lanes(display, roster, order);
            self.layout_stamp = Some(std::sync::Arc::new(()));
            order.clone_into(&mut self.lane_order);
            self.roster.clear();
            self.roster.extend_from_slice(roster);
            self.tasks = display
                .iter()
                .map(|entry| {
                    (
                        entry.task.id,
                        entry.task.task_kind,
                        entry.task.task_config.clone(),
                        entry
                            .task
                            .native_source
                            .as_ref()
                            .and_then(|source| source.todo.clone()),
                        entry.task.title.clone(),
                        entry
                            .task
                            .description
                            .as_ref()
                            .filter(|_| native_steering(entry.task))
                            .cloned(),
                        native_steering(entry.task),
                        native_steering(entry.task) && !entry.task.images.is_empty(),
                        projection.expanded(entry.task),
                        loop_card_limits(entry.task).is_some(),
                        subagent_count(entry.task).is_some(),
                        super::failed_terminal_task(entry.task),
                        {
                            let (managed, native) = recorded_graph_owner(entry.task);
                            (managed, native.to_owned())
                        },
                        graph_owner_index(entry.task, display.project, roster),
                        entry.task.blocked_by.len(),
                        entry.number,
                    )
                })
                .collect();
            self.degree = degree;
            self.projection_revision = projection.revision;
        }
        &self.layout
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DagRouteCell {
    x: i32,
    y: i32,
    symbol: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DagTransform {
    viewport: Rect,
    pan_x: i32,
    pan_y: i32,
    offset_x: f64,
    offset_y: f64,
    scale: f64,
}

impl DagTransform {
    fn new(viewport: Rect, layout: &DagLayout, pan_x: i32, pan_y: i32, scale: f64) -> Self {
        Self {
            viewport,
            pan_x,
            pan_y,
            offset_x: layout.horizontal_offset(viewport.width, scale),
            offset_y: ((f64::from(viewport.height) - f64::from(layout.world_height) * scale)
                .max(0.0)
                / 2.0)
                .floor(),
            scale,
        }
    }

    fn precise_point(self, world_x: f64, world_y: f64) -> (f64, f64) {
        (
            f64::from(self.viewport.x) + self.offset_x + world_x * self.scale
                - f64::from(self.pan_x),
            f64::from(self.viewport.y) + self.offset_y + world_y * self.scale
                - f64::from(self.pan_y),
        )
    }

    fn screen_point(self, world_x: i32, world_y: i32) -> (i32, i32) {
        let (x, y) = self.precise_point(f64::from(world_x), f64::from(world_y));
        (x.round() as i32, y.round() as i32)
    }

    fn screen_rect(self, world: DagWorldRect) -> DagWorldRect {
        let (left, top) = self.precise_point(f64::from(world.x), f64::from(world.y));
        let (right, bottom) =
            self.precise_point(f64::from(world.right()), f64::from(world.bottom()));
        DagWorldRect {
            x: left.floor() as i32,
            y: top.floor() as i32,
            width: (right.ceil() - left.floor()) as i32,
            height: (bottom.ceil() - top.floor()) as i32,
        }
    }

    fn clipped_rect(self, world: DagWorldRect) -> Option<Rect> {
        let screen = self.screen_rect(world);
        let left = screen.x.max(i32::from(self.viewport.x));
        let top = screen.y.max(i32::from(self.viewport.y));
        let right = screen.right().min(i32::from(self.viewport.right()));
        let bottom = screen.bottom().min(i32::from(self.viewport.bottom()));
        (left < right && top < bottom).then(|| {
            Rect::new(
                left as u16,
                top as u16,
                (right - left) as u16,
                (bottom - top) as u16,
            )
        })
    }

    fn contains_screen_point(self, x: i32, y: i32) -> bool {
        x >= i32::from(self.viewport.x)
            && x < i32::from(self.viewport.right())
            && y >= i32::from(self.viewport.y)
            && y < i32::from(self.viewport.bottom())
    }
}

fn saturating_i32(value: usize) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

fn task_dag_metrics(degree: usize) -> DagMetrics {
    DagMetrics {
        node_width: DAG_TASK_MIN_WIDTH,
        node_height: 3.max(super::connection::port_height(degree)),
        vertical_gutter: 3,
        ..dag_routing_metrics(degree)
    }
}

fn dag_title_prefix(index: usize, checklist_root: bool, expanded: Option<bool>) -> String {
    let marker = expanded.map_or(" ", checklist_chevron);
    let kind = if checklist_root { "TODO · " } else { "" };
    format!("{marker} {}. {kind}", index + 1)
}

fn dag_title_suffix_width(task: &Task) -> usize {
    // Checkbox, right pad, and (where present) the task-kind icon and its gap.
    5 + task_kind_symbol(task.task_kind).map_or(0, |_| 4)
}

fn native_steering(task: &Task) -> bool {
    task.native_source
        .as_ref()
        .is_some_and(|source| source.steering)
}

fn task_card_text(task: &Task) -> std::borrow::Cow<'_, str> {
    let failed = super::failed_terminal_task(task);
    if native_steering(task) {
        let message = task
            .description
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or(if task.images.is_empty() {
                "Empty message"
            } else {
                "Image attachment"
            });
        let prefix = if failed { "Failed · Steering" } else { "Steering" };
        format!("{prefix} · {message}").into()
    } else if failed {
        format!("Failed · {}", task.title).into()
    } else if !task.blocked_by.is_empty() {
        format!("Blocked · {}", task.title).into()
    } else {
        task.title.as_str().into()
    }
}

/// Only observed rows count as run evidence. A definition by itself is a plan.
fn subagent_count(task: &Task) -> Option<(usize, &'static str)> {
    if !task.subagents.is_empty() {
        Some((task.subagents.len(), "observed"))
    } else if let Some(TaskConfig::Subagents { agents }) = &task.task_config {
        Some((agents.len(), "planned"))
    } else {
        None
    }
}

pub(super) fn subagent_summary(task: &Task) -> Option<String> {
    let (count, kind) = subagent_count(task)?;
    match task.subagents.first() {
        Some(first) => {
            let status = if task.subagents.iter().skip(1).all(|child| child.status == first.status) {
                first.status.as_str()
            } else {
                "mixed statuses"
            };
            Some(format!("Subagents: {count} {kind} · {status}"))
        }
        None => Some(format!("Subagents: {count} {kind}")),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LoopCardMetadata {
    iterations: String,
    time: String,
    percent: Option<u8>,
}

pub(super) fn elapsed_duration(elapsed_ms: u64) -> String {
    let seconds = elapsed_ms / 1_000;
    if seconds >= 3_600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3_600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

fn loop_card_limits(task: &Task) -> Option<(u16, u16)> {
    if task.task_kind != TaskKind::AgenticLoop || task.native_source.is_some() {
        return None;
    }
    match task.task_config.as_ref()? {
        TaskConfig::AgenticLoop {
            max_iterations,
            time_limit_minutes,
            ..
        } => Some((*max_iterations, *time_limit_minutes)),
        _ => None,
    }
}

fn loop_card_metadata(task: &Task) -> Option<LoopCardMetadata> {
    let (max_iterations, time_limit_minutes) = loop_card_limits(task)?;
    let unstarted = task.status == Status::Todo
        && task.execution_state == herdr_trackr::types::ExecutionState::Idle
        && task.execution_error.is_none()
        && task.execution_output.is_none()
        && task.subtasks.is_empty();
    let progress = task
        .loop_progress
        .as_ref()
        .map(|progress| (progress.iteration, progress.elapsed_ms))
        .or_else(|| unstarted.then_some((0, 0)));
    let limit_ms = u64::from(time_limit_minutes) * 60_000;
    let (iteration, elapsed, percent) = match progress {
        Some((iteration, elapsed_ms)) => (
            iteration.to_string(),
            elapsed_duration(elapsed_ms),
            (limit_ms > 0).then(|| (elapsed_ms.saturating_mul(100) / limit_ms).min(100) as u8),
        ),
        None => ("unknown".to_owned(), "unknown".to_owned(), None),
    };
    Some(LoopCardMetadata {
        iterations: format!("Iterations {iteration}/{max_iterations}"),
        time: format!("Time {elapsed} / {time_limit_minutes}m"),
        percent,
    })
}

fn paint_loop_metadata(
    target: &mut Buffer,
    area: Rect,
    metadata: &LoopCardMetadata,
    style: Style,
    graphics: bool,
) -> Option<super::graphics::Icon> {
    if area.is_empty() {
        return None;
    }
    Paragraph::new(metadata.iterations.as_str())
        .style(style)
        .render(Rect::new(area.x, area.y, area.width, 1), target);
    if area.height < 2 {
        return None;
    }
    let y = area.y + 1;
    let timer_width = if area.width >= 4 { 3 } else { 0 };
    if timer_width > 0 && !graphics {
        let fallback = match metadata.percent {
            None | Some(0..=24) => "○ ",
            Some(25..=49) => "◔ ",
            Some(50..=74) => "◑ ",
            Some(75..=99) => "◕ ",
            Some(_) => "● ",
        };
        Paragraph::new(fallback)
            .style(style)
            .render(Rect::new(area.x, y, 2, 1), target);
    }
    Paragraph::new(metadata.time.as_str()).style(style).render(
        Rect::new(area.x + timer_width, y, area.width - timer_width, 1),
        target,
    );
    (graphics && timer_width > 0).then(|| super::graphics::Icon {
        heading: false,
        rect: Rect::new(area.x, y, 2, 1),
        kind: super::graphics::IconKind::UsagePie(metadata.percent),
        color: style.fg.unwrap_or(Color::Reset),
        background: style.bg.unwrap_or(Color::Reset),
        gradient: None,
    })
}

fn dag_loop_timer(task: &Task, node: &mut Buffer) -> Option<super::graphics::Icon> {
    let metadata = loop_card_metadata(task)?;
    let inner = rounded().inner(node.area);
    if inner.width < 4 || inner.height < 2 {
        return None;
    }
    let area = Rect::new(inner.x, inner.bottom() - 2, inner.width, 2);
    let style = node[(area.x, area.y)].style();
    for x in area.x..area.x + 2 {
        node[(x, area.y + 1)].set_symbol(" ");
    }
    paint_loop_metadata(node, area, &metadata, style, true)
}

fn dag_card_lines(task: &Task, text: &str, width: usize, max_rows: usize) -> Vec<String> {
    if !native_steering(task) {
        return dag_title_lines(text, width, max_rows);
    }
    if width == 0 || max_rows == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let wrapped = dag_title_lines(paragraph, width, usize::MAX);
        if wrapped.is_empty() {
            lines.push(String::new());
        } else {
            lines.extend(wrapped);
        }
    }
    if lines.len() > max_rows {
        lines.truncate(max_rows);
        let last = lines.last_mut().unwrap();
        *last = ellipsis(&format!("{last}…"), width);
    }
    lines
}

fn dag_card_metrics(task: &Task, index: usize, degree: usize, checklist_root: bool) -> DagMetrics {
    let prefix = dag_title_prefix(index, checklist_root, None).width();
    let chrome = prefix + dag_title_suffix_width(task) + 2;
    let text = task_card_text(task);
    let loop_metrics = loop_card_limits(task).is_some();
    let width = saturating_i32(
        text.split_whitespace().map(str::width).sum::<usize>()
            + text.split_whitespace().count().saturating_sub(1)
            + chrome,
    )
    .clamp(DAG_TASK_MIN_WIDTH, DAG_TASK_MAX_WIDTH);
    let rows = dag_card_lines(
        task,
        &text,
        (width as usize).saturating_sub(chrome),
        usize::MAX,
    )
    .len()
    .max(1);
    DagMetrics {
        node_width: width,
        node_height: task_dag_metrics(degree)
            .node_height
            .max(saturating_i32(rows) + 2 + i32::from(loop_metrics) * 2
                + i32::from(subagent_count(task).is_some())),
        ..task_dag_metrics(degree)
    }
}

fn dag_layout(task_count: usize, degree: usize) -> DagLayout {
    let metrics = task_dag_metrics(degree);
    let nodes: Vec<_> = (0..task_count)
        .map(|index| {
            let rect = DagWorldRect {
                x: 12,
                y: saturating_i32(index)
                    .saturating_mul(metrics.node_height + metrics.vertical_gutter),
                width: metrics.node_width,
                height: metrics.node_height,
            };
            DagNodePlacement {
                index,
                rect,
                column: 0,
                exit_x: rect.x + rect.width / 2,
                exit_y: rect.bottom(),
            }
        })
        .collect();
    DagLayout {
        world_height: nodes.last().map_or(0, |node| node.exit_y),
        world_width: if task_count == 0 {
            0
        } else {
            metrics.node_width + 24
        },
        content_left: nodes.first().map_or(0, |node| node.rect.x),
        content_right: nodes.first().map_or(0, |node| node.rect.right()),
        columns: usize::from(task_count > 0),
        nodes,
        group_bounds: Vec::new(),
        children: Vec::new(),
        phases: Vec::new(),
        todo_routes: Vec::new(),
        loops: Vec::new(),
        agent_lanes: Vec::new(),
        horizontal: false,
        continuation_routes: Vec::new(),
        sequence: (1..task_count).map(|index| (index - 1, index)).collect(),
    }
}

fn todo_text_height(text: &str, width: i32) -> i32 {
    saturating_i32(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .line_count(width.max(1) as u16)
            .max(1),
    )
}

fn roman_numeral(mut value: usize) -> String {
    const VALUES: &[(usize, &str)] = &[
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut numeral = String::with_capacity(8);
    for &(amount, symbol) in VALUES {
        while value >= amount {
            numeral.push_str(symbol);
            value -= amount;
        }
    }
    numeral
}

fn todo_phase_heading(index: usize, phase: super::todos::ChecklistPhase<'_>) -> String {
    let number = roman_numeral(index + 1);
    if phase.len() == 0 {
        return format!("{number}. {} · no items", phase.title());
    }
    let completed = (0..phase.len())
        .filter(|&item| phase.item(item).status == "completed")
        .count();
    format!(
        "{number}. {} · {completed}/{} complete",
        phase.title(),
        phase.len()
    )
}

fn todo_item_number(phase: usize, item: usize) -> String {
    format!("{}.{}", roman_numeral(phase + 1), item + 1)
}

fn dag_task_layout(
    display: &DisplayTasks<'_>,
    projection: &super::todos::Projection,
    degree: usize,
) -> DagLayout {
    let mut layout = dag_layout(display.len(), degree);
    let has_loops = display
        .iter()
        .any(|entry| entry.task.task_kind == TaskKind::AgenticLoop);
    // Canonical geometry never depends on the viewport or zoom.
    const WIDTH: i32 = DAG_TASK_MIN_WIDTH;
    let mut widest = DAG_TASK_MIN_WIDTH;
    for node in &mut layout.nodes {
        let entry = display.get(node.index);
        let metrics = dag_card_metrics(
            entry.task,
            entry.number.saturating_sub(1),
            degree,
            projection.checklist(entry.task).is_some(),
        );
        node.rect.width = metrics.node_width;
        node.rect.height = metrics.node_height;
        widest = widest.max(metrics.node_width);
    }
    layout.world_width = if has_loops { 96 } else { widest + 24 };
    let vertical_gutter = task_dag_metrics(degree).vertical_gutter;
    let mut y = 0;
    for node in &mut layout.nodes {
        let task = display.get(node.index).task;
        if node.index == 0 && task.task_kind == TaskKind::AgenticLoop {
            y += 2;
        }
        node.rect.x = layout.world_width / 2 - node.rect.width / 2;
        node.rect.y = y;
        node.exit_y = node.rect.bottom();
        node.exit_x = node.rect.x + node.rect.width / 2;
        let flow_start = node.exit_y;
        if let Some(checklist) = projection
            .checklist(task)
            .filter(|checklist| checklist_has_phases(*checklist) && projection.expanded(task))
        {
            let child_start = layout.children.len();
            let phase_start = layout.phases.len();
            let left = node.rect.x;
            y = flow_start + 5;
            for phase_index in 0..checklist.len() {
                let phase = checklist.phase(phase_index);
                let header_height =
                    todo_text_height(&todo_phase_heading(phase_index, phase), WIDTH);
                let top = y - 1;
                layout.children.push(DagTodoPlacement {
                    owner: node.index,
                    phase: phase_index,
                    item: None,
                    rect: DagWorldRect {
                        x: left,
                        y,
                        width: WIDTH,
                        height: header_height,
                    },
                });
                y += header_height + 1;
                for index in 0..phase.len() {
                    let item = phase.item(index);
                    let status = format!(
                        "  ☐  {} · {}",
                        todo_item_number(phase_index, index),
                        item.status
                    );
                    let height = 2
                        + todo_text_height(&status, WIDTH - 4)
                        + todo_text_height(item.content, WIDTH - 7)
                        + item
                            .blocker
                            .map_or(0, |text| 1 + todo_text_height(text, WIDTH - 7));
                    layout.children.push(DagTodoPlacement {
                        owner: node.index,
                        phase: phase_index,
                        item: Some(index),
                        rect: DagWorldRect {
                            x: left,
                            y,
                            width: WIDTH,
                            height,
                        },
                    });
                    y = y.saturating_add(height + 3);
                }
                layout.phases.push(DagPhasePlacement {
                    owner: node.index,
                    phase: phase_index,
                    rect: DagWorldRect {
                        x: left - 2,
                        y: top,
                        width: WIDTH + 4,
                        height: y - top - i32::from(phase.len() > 0),
                    },
                });
                // Leave a separate inter-phase routing channel outside the frame.
                y += 2;
            }
            layout.todo_routes.extend(dag_todo_routes(
                *node,
                &layout.children[child_start..],
                &layout.phases[phase_start..],
            ));
            // Labels, including empty phases, remain above the centered continuation.
            node.exit_y = if checklist.len() == 0 { flow_start } else { y };
        }
        if task.task_kind == TaskKind::AgenticLoop {
            let child_start = layout
                .children
                .partition_point(|child| child.owner < node.index);
            let phase_start = layout
                .phases
                .partition_point(|phase| phase.owner < node.index);
            let condition = DagLoopPlacement::new(
                *node,
                &layout.children[child_start..],
                &layout.phases[phase_start..],
                task,
            );
            node.exit_y = condition.exit_y;
            layout.loops.push(condition);
        }
        y = node.exit_y.saturating_add(vertical_gutter);
    }
    layout.world_height = layout
        .nodes
        .iter()
        .map(|node| node.exit_y + 2)
        .max()
        .unwrap_or(0);
    // Fit/pan use the rendered condition and its complete return rail, not just cards.
    for condition in &layout.loops {
        for rect in [
            condition.condition,
            condition.true_badge,
            condition.false_badge,
        ] {
            layout.world_width = layout.world_width.max(rect.right() + 1);
            layout.world_height = layout.world_height.max(rect.bottom() + 1);
        }
        for &(x, y) in condition.routes.iter().flatten() {
            layout.world_width = layout.world_width.max(x + 2);
            layout.world_height = layout.world_height.max(y + 2);
        }
    }
    // Symmetric layout gutters are routing space, not rendered content. Include
    // the asymmetric return rail when choosing the fit camera's horizontal center.
    layout.content_left = layout.nodes.first().map_or(0, |node| node.rect.x);
    layout.content_right = layout.nodes.first().map_or(0, |node| node.rect.right());
    for rect in layout
        .nodes
        .iter()
        .map(|node| node.rect)
        .chain(layout.children.iter().map(|child| child.rect))
        .chain(layout.phases.iter().map(|phase| phase.rect))
        .chain(layout.loops.iter().flat_map(|condition| {
            [
                condition.condition,
                condition.true_badge,
                condition.false_badge,
            ]
        }))
    {
        layout.content_left = layout.content_left.min(rect.x);
        layout.content_right = layout.content_right.max(rect.right());
        layout.world_height = layout.world_height.max(rect.bottom() + 2);
    }
    for &(x, _) in layout
        .todo_routes
        .iter()
        .flat_map(|route| &route.points)
        .chain(
            layout
                .loops
                .iter()
                .flat_map(|condition| condition.routes.iter().flatten()),
        )
    {
        layout.content_left = layout.content_left.min(x);
        layout.content_right = layout.content_right.max(x + 1);
    }
    layout
}

/// Checklist order is presentation only; authored dependency graphs keep their own router.
fn dag_todo_routes(
    node: DagNodePlacement,
    children: &[DagTodoPlacement],
    phases: &[DagPhasePlacement],
) -> Vec<DagTodoRoute> {
    let mut items = children.iter().filter(|child| child.item.is_some());
    let Some(first) = items.next() else {
        return Vec::new();
    };
    // Children contain one header per phase; the remainder are item routes.
    let mut routes = Vec::with_capacity(children.len().saturating_sub(phases.len()));
    // This owner slice has exactly one frame per phase, in checklist order,
    // including empty phases.
    let first_phase = phases[first.phase].rect;
    let start = (node.rect.x + node.rect.width / 2, node.rect.bottom());
    let end = (first.rect.x - 1, first.rect.y + first.rect.height / 2);
    let entry_rail = first_phase.x - 3;
    let entry = vec![
        start,
        (start.0, start.1 + 1),
        (entry_rail, start.1 + 1),
        (entry_rail, end.1),
        end,
    ];
    // A phase frame is a grouping annotation, never an intermediate flow endpoint.
    routes.push(DagTodoRoute::new(node.index, entry, true));
    let mut previous = first;
    for to in items {
        let start = (
            previous.rect.x + previous.rect.width / 2,
            previous.rect.bottom(),
        );
        let points = if previous.phase == to.phase {
            vec![start, (to.rect.x + to.rect.width / 2, to.rect.y - 1)]
        } else {
            let channel = phases[previous.phase].rect.bottom() + 1;
            let entry_rail = phases[to.phase].rect.x - 3;
            let end = (to.rect.x - 1, to.rect.y + to.rect.height / 2);
            vec![
                start,
                (start.0, channel),
                (entry_rail, channel),
                (entry_rail, end.1),
                end,
            ]
        };
        routes.push(DagTodoRoute::new(node.index, points, true));
        previous = to;
    }
    routes
}

/// Emit an outgoing checklist path only when a real next task exists.
fn dag_task_continuation(
    layout: &DagLayout,
    from: DagNodePlacement,
    to: DagNodePlacement,
) -> DagTodoRoute {
    if let Ok(index) = layout.continuation_routes.binary_search_by_key(&from.index, |route| route.owner) {
        return layout.continuation_routes[index].clone();
    }
    let target = (to.rect.x + to.rect.width / 2, to.rect.y - 1);
    if let Ok(index) = layout
        .loops
        .binary_search_by_key(&from.index, |condition| condition.owner)
    {
        let source = (from.exit_x, layout.loops[index].false_badge.bottom());
        let channel = target.1 - 1;
        return DagTodoRoute::new(
            from.index,
            vec![source, (source.0, channel), (target.0, channel), target],
            true,
        );
    }
    dag_body_continuation(from, &layout.children, &layout.phases, target)
}

/// Finish the task's repeated body before its loop condition or ordinary successor.
fn dag_body_continuation(
    from: DagNodePlacement,
    children: &[DagTodoPlacement],
    phases: &[DagPhasePlacement],
    target: (i32, i32),
) -> DagTodoRoute {
    let child_end = children.partition_point(|child| child.owner <= from.index);
    let last = children[..child_end]
        .iter()
        .rev()
        .take_while(|child| child.owner == from.index)
        .find(|child| child.item.is_some());
    let Some(last) = last else {
        let source = (from.exit_x, from.exit_y);
        let channel = target.1 - 1;
        return DagTodoRoute::new(
            from.index,
            vec![source, (source.0, channel), (target.0, channel), target],
            true,
        );
    };
    let phase_start = phases.partition_point(|phase| phase.owner < from.index);
    let phase_index = phase_start + last.phase;
    let phase = &phases[phase_index];
    debug_assert_eq!((phase.owner, phase.phase), (from.index, last.phase));
    let source = (last.rect.x + last.rect.width / 2, last.rect.bottom());
    let channel = phase.rect.bottom() + 1;
    let points = if phases
        .get(phase_index + 1)
        .is_some_and(|later| later.owner == from.index)
    {
        let rail = phase.rect.x - 3;
        vec![
            source,
            (source.0, channel),
            (rail, channel),
            (rail, target.1 - 1),
            (target.0, target.1 - 1),
            target,
        ]
    } else {
        vec![source, (source.0, channel), (target.0, channel), target]
    };
    DagTodoRoute::new(from.index, points, true)
}

fn iter_dag_route_cells(points: &[(i32, i32)]) -> impl Iterator<Item = DagRouteCell> + '_ {
    let target = points.last().copied();
    points.windows(2).enumerate().flat_map(move |(index, pair)| {
        let (a, b) = (pair[0], pair[1]);
        let dx = (b.0 - a.0).signum();
        let dy = (b.1 - a.1).signum();
        let length = (b.0 - a.0).abs() + (b.1 - a.1).abs();
        // The preceding segment already emitted the shared vertex.
        (i32::from(index != 0)..=length).map(move |step| {
            let (x, y) = (a.0 + dx * step, a.1 + dy * step);
            let symbol = if Some((x, y)) == target {
                match (dx, dy) {
                    (1, _) => "▶",
                    (-1, _) => "◀",
                    (_, -1) => "▲",
                    _ => "▼",
                }
            } else if step == length && index + 2 < points.len() {
                super::connection::elbow(a, b, points[index + 2])
            } else if dx == 0 {
                "│"
            } else {
                "─"
            };
            DagRouteCell { x, y, symbol }
        })
    })
}

#[cfg(test)]
fn dag_route_cells(points: &[(i32, i32)]) -> Vec<DagRouteCell> {
    iter_dag_route_cells(points).collect()
}

pub(super) struct Segment<'a> {
    pub rect: Rect,
    pub label: &'a str,
    pub icon: Option<super::graphics::IconKind>,
    pub hovered: bool,
    pub state: ButtonState,
    pub available: bool,
    pub rounded_left: bool,
    pub rounded_right: bool,
}

pub(super) fn segmented_button(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    elapsed_ms: u128,
    geometry: &mut Geometry,
    target: Target,
    segment: Segment<'_>,
) {
    let board_control = matches!(target, Target::DagZoom | Target::DagDirection | Target::CleanCompleted);
    let animated_icon = matches!(target, Target::DagDirection | Target::CleanCompleted);
    if !segment.rect.is_empty() && (segment.available || matches!(target, Target::CleanCompleted)) {
        geometry.hits.push(Hit::segment(segment.rect, target));
    }
    let art = if board_control { SegmentArt::Board { animated_icon } } else { SegmentArt::Ordinary };
    paint_segment(frame, scene, elapsed_ms, segment, art);
}

pub(super) fn preset_button(frame: &mut Frame, scene: &mut super::graphics::Scene, segment: Segment<'_>) {
    // Same painter, artwork and native caption/hover treatment as dashboard Save/Load.
    paint_segment(frame, scene, scene.elapsed_ms, segment, SegmentArt::Preset);
}

enum SegmentArt { Ordinary, Preset, Board { animated_icon: bool } }

fn paint_segment(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    elapsed_ms: u128,
    segment: Segment<'_>,
    art: SegmentArt,
) {
    let board_control = matches!(art, SegmentArt::Board { .. });
    let animated_icon = matches!(art, SegmentArt::Board { animated_icon: true });
    let Segment {
        rect,
        label,
        icon,
        hovered,
        state,
        available,
        rounded_left,
        rounded_right,
    } = segment;
    if rect.is_empty() {
        return;
    }
    let selection = state.style(available);
    let background = selection.bg.unwrap_or(Color::Reset);
    let style = normal()
        .bg(background)
        .fg(if available { MUTED } else { PLACEHOLDER });
    let border = selection.fg.unwrap_or(MENU_BORDER);
    let mut borders = ratatui::symbols::border::ROUNDED;
    if !rounded_left {
        borders.top_left = "┬";
        borders.bottom_left = "┴";
    }
    let block = rounded()
        .border_set(borders)
        .style(style.bg(Color::Reset))
        .border_style(style.bg(Color::Reset).fg(border));
    let boxed = rect.width >= 3 && rect.height >= 3;
    let inner = if boxed { block.inner(rect) } else if board_control && scene.enabled {
        rect.inner(ratatui::layout::Margin::new(u16::from(rect.width >= 3), 0))
    } else { rect };
    if scene.enabled && (boxed || board_control) {
        if !board_control { frame.render_widget(Block::default().style(normal()), rect); }
        scene.buttons.push(super::graphics::HeaderButton {
            rect,
            pixel_edges: [0; 4],
            label: inner,
            background,
            border,
            rounded_left,
            rounded_right,
            center_contents: board_control,
        });
        if !board_control { frame.render_widget(Block::default().style(style), inner); }
    } else if boxed {
        frame.render_widget(block.style(style.bg(Color::Reset)), rect);
        frame.render_widget(Block::default().style(style), inner);
    } else {
        frame.render_widget(Block::default().style(style), rect);
    }
    let icon = icon.filter(|_| {
        inner.width >= label.width() as u16 + 3 && (matches!(art, SegmentArt::Preset)
            || scene.enabled && boxed && (board_control || rect.width >= 11))
    });
    let with_icon = icon.is_some();
    // Graph controls keep a real separator after the icon. Other segments
    // retain their existing width parity and terminal-native label alignment.
    let label_offset = if with_icon {
        if board_control {
            3 // Two icon columns, followed by one explicit blank column.
        } else {
            2 + (usize::from(inner.width) - label.width()) % 2
        }
    } else {
        0
    };
    let group = centered_content_area(inner, label.width() + label_offset);
    let content = if let Some(kind) = icon {
        let rect = Rect::new(group.x, group.y, 2, group.height);
        if !scene.enabled {
            frame.render_widget(Paragraph::new(menu_icon_fallback(kind, false)).style(style), rect);
        } else {
            scene.icons.push(super::graphics::Icon {
                heading: false, rect, kind, color: if available { Color::White } else { PLACEHOLDER },
                background,
                gradient: (hovered && available && animated_icon).then(|| {
                    let columns = label.chars().count() + label_offset;
                    [standard_hover_color(0, columns, elapsed_ms), standard_hover_color(1, columns, elapsed_ms)]
                }),
            });
        }
        Rect::new(
            group.x + label_offset as u16,
            group.y,
            group.width - label_offset as u16,
            group.height,
        )
    } else {
        group
    };
    let mut line = if hovered && available {
        standard_hover_line_at(
            label,
            elapsed_ms,
            if animated_icon {
                label_offset
            } else {
                0
            },
        )
    } else {
        Line::from(label)
    };
    for span in &mut line.spans {
        span.style = span.style.bg(background);
    }
    if scene.enabled && board_control {
        // Reuse the configured terminal-font cache so the icon and actual glyph
        // ink can be centered together at physical-pixel, not cell, resolution.
        let column_colors = (hovered && available).then(|| {
            line.spans
                .iter()
                .map(|span| span.style.fg.unwrap_or(MUTED))
                .collect()
        });
        scene.menu_labels.push(super::graphics::MenuLabel {
            rect: content,
            pixel_offset_y: 0,
            text: std::sync::Arc::from(label),
            color: style.fg.unwrap_or(MUTED),
            column_colors,
            background,
            scale_percent: if boxed { 100 } else { 80 },
            compact_heading: false,
        });
    } else {
        frame.render_widget(Paragraph::new(line).style(style), content);
    }
}

pub(super) struct FooterTab<'a> {
    // Full, short and minimum-width labels, in order of preference.
    pub labels: [&'a str; 3],
    pub state: ButtonState,
    pub available: bool,
}

/// Both the task dock and Context presentation strip use this layout and painter.
/// Returned slots exclude dividers; callers bind hits only for available tabs.
pub(super) fn footer_tabs<const N: usize>(
    frame: &mut Frame, scene: &mut super::graphics::Scene, elapsed_ms: u128,
    area: Rect, tabs: [FooterTab<'_>; N],
    hovered: impl Fn(usize, Rect) -> bool,
) -> [Rect; N] {
    let boxed = area.height >= 3;
    let preferred = if boxed { 4 } else { 2 };
    let fits = |variant: usize| {
        tabs.iter().map(|t| t.labels[variant].width() + preferred).sum::<usize>()
            + N.saturating_sub(1) <= usize::from(area.width)
    };
    let variant = (0..3).find(|&variant| fits(variant)).unwrap_or(2);
    let padding = if fits(variant) { preferred as u16 } else if boxed { 2 } else { 0 };
    let mut x = area.x;
    std::array::from_fn(|i| {
        if i > 0 && x < area.right() {
            frame.render_widget(Clear, Rect::new(x, area.y, 1, area.height));
            frame.render_widget(
                Paragraph::new("|").style(normal().fg(Color::DarkGray)).alignment(Alignment::Center),
                Rect::new(x, area.y + area.height / 2, 1, u16::from(area.height > 0)),
            );
            x += 1;
        }
        let tab = &tabs[i];
        let label = tab.labels[variant];
        let rect = Rect::new(x, area.y, (label.width() as u16 + padding).min(area.right() - x), area.height);
        paint_segment(frame, scene, elapsed_ms, Segment {
            rect, label, icon: None, hovered: hovered(i, rect), state: tab.state,
            available: tab.available, rounded_left: true, rounded_right: true,
        }, SegmentArt::Ordinary);
        x = rect.right();
        rect
    })
}

/// Adjacent boxed modes share a single border cell but never share a hit target.
/// At compact heights their background bands meet without a separator column.
pub(super) fn joined_footer_tabs<const N: usize>(
    frame: &mut Frame, scene: &mut super::graphics::Scene, elapsed_ms: u128,
    area: Rect, tabs: [FooterTab<'_>; N], hovered: impl Fn(usize, Rect) -> bool,
) -> [Rect; N] {
    let width = area.width;
    std::array::from_fn(|i| {
        let x = (usize::from(width) * i / N) as u16;
        let end = (usize::from(width) * (i + 1) / N) as u16;
        let hit = Rect::new(area.x + x, area.y, end - x, area.height);
        let overlap = u16::from(i + 1 < N && area.height >= 3 && usize::from(width) >= 3 * N);
        let rect = Rect { width: hit.width + overlap, ..hit };
        let tab = &tabs[i];
        let space = rect.width.saturating_sub(if rect.width >= 3 && rect.height >= 3 { 2 } else { 0 });
        let label = tab.labels.into_iter().find(|s| s.width() <= usize::from(space)).unwrap_or("");
        paint_segment(frame, scene, elapsed_ms, Segment { rect, label, icon: None,
            hovered: hovered(i, hit), state: tab.state, available: tab.available,
            rounded_left: i == 0, rounded_right: i + 1 == N,
        }, SegmentArt::Ordinary);
        hit
    })
}

fn render_dashboard_tabs(frame: &mut Frame, app: &mut App, geometry: &mut Geometry, area: Rect) {
    use super::graphics::IconKind;
    if area.height < 3 {
        return;
    }
    let compact = area.width < 69;
    let terse = area.width < 51;
    let save_width = if terse {
        5
    } else if compact {
        8
    } else {
        11
    }
    .min(area.width.saturating_add(1) / 2);
    let presence_width = if terse {
        5
    } else if compact {
        9
    } else {
        12
    };
    let presence_x = area.x + save_width * 2;
    let presence_width =
        presence_width.min(area.right().saturating_sub(presence_x).saturating_add(1) / 2);
    let view_x = presence_x + presence_width * 2;
    let view_width = presence_width.min(area.right().saturating_sub(view_x).saturating_add(1) / 2);
    for x in [presence_x.saturating_sub(1), view_x.saturating_sub(1)] {
        frame.render_widget(
            Paragraph::new("|").style(normal().fg(PLACEHOLDER)),
            Rect::new(x, area.y + 1, 1, 1).intersection(area),
        );
    }
    let available = !app.connections.picking;
    let controls = [
        (
            if terse { "S" } else { "Save" },
            Target::ProjectSave,
            IconKind::Save,
            app.menu_hovered == Some(MenuHover::ProjectSave),
            false,
            Rect::new(area.x, area.y, save_width, 3),
        ),
        (
            if terse { "L" } else { "Load" },
            Target::ProjectLoad,
            IconKind::Load,
            app.menu_hovered == Some(MenuHover::ProjectLoad),
            false,
            Rect::new(area.x + save_width.saturating_sub(1), area.y, save_width, 3),
        ),
        (
            "AFK",
            Target::UserPresence(UserMode::Afk),
            IconKind::Coffee,
            app.menu_hovered == Some(MenuHover::UserPresence(UserMode::Afk)),
            app.queue.user_presence.mode == UserMode::Afk,
            Rect::new(presence_x, area.y, presence_width, 3),
        ),
        (
            if terse { "Act" } else { "Active" },
            Target::UserPresence(UserMode::Active),
            IconKind::Keyboard,
            app.menu_hovered == Some(MenuHover::UserPresence(UserMode::Active)),
            app.queue.user_presence.mode == UserMode::Active,
            Rect::new(
                presence_x + presence_width.saturating_sub(1),
                area.y,
                presence_width,
                3,
            ),
        ),
        (
            if terse { "K" } else { "Kanban" },
            Target::KanbanTab,
            IconKind::Kanban,
            app.menu_hovered == Some(MenuHover::Dashboard(DashboardView::Kanban)),
            app.dashboard_view == DashboardView::Kanban,
            Rect::new(view_x, area.y, view_width, 3),
        ),
        (
            if terse { "G" } else { "Graph" },
            Target::DagTab,
            IconKind::Graph,
            app.menu_hovered == Some(MenuHover::Dashboard(DashboardView::Dag)),
            app.dashboard_view == DashboardView::Dag,
            Rect::new(view_x + view_width.saturating_sub(1), area.y, view_width, 3),
        ),
    ];
    for (index, (label, target, icon, hovered, selected, rect)) in controls.into_iter().enumerate()
    {
        let rect = rect.intersection(area);
        if rect.width < 3 {
            continue;
        }
        let enabled =
            available && (!matches!(target, Target::ProjectSave) || app.project_id.is_some());
        let focused = super::HeaderControl::for_target(&target)
            .is_some_and(|control| app.toolbar_selected == Some(ToolbarHover::Header(control)));
        let pressed = match &target {
            Target::ProjectSave => app.pressed_button == Some(MenuHover::ProjectSave),
            Target::UserPresence(mode) => app.pressed_button == Some(MenuHover::UserPresence(*mode)),
            _ => false,
        };
        segmented_button(
            frame,
            &mut app.header_scene,
            app.started.elapsed().as_millis(),
            geometry,
            target,
            Segment {
                rect,
                label,
                icon: Some(icon),
                hovered,
                state: ButtonState::new(focused, selected || pressed),
                available: enabled,
                rounded_left: index % 2 == 0,
                rounded_right: index % 2 == 1,
            },
        );
    }
}

fn render_window_controls(frame: &mut Frame, app: &mut App, geometry: &mut Geometry, area: Rect) {
    use super::graphics::IconKind;
    use herdr_trackr::window_control::WindowAction;
    if !app.project_files.window_available {
        return;
    }
    if area.width < 9 || area.height < 3 {
        return;
    }
    let slot = if area.width >= 15 { 5 } else { 3 };
    for (index, (action, icon, fallback)) in [
        (WindowAction::Minimize, IconKind::Minimize, "_"),
        (WindowAction::Maximize, IconKind::Maximize, "[]"),
        (WindowAction::Close, IconKind::Close, "x"),
    ]
    .into_iter()
    .enumerate()
    {
        let rect = Rect::new(area.x + index as u16 * slot, area.y, slot - 1, 3);
        let hovered = app.menu_hovered == Some(MenuHover::Window(action));
        let focused = app.toolbar_selected == Some(ToolbarHover::Header(super::HeaderControl::Window(action)));
        window_control_icon(frame, &mut app.header_scene, rect, icon, fallback, hovered, ButtonState::from(focused));
        geometry.hits.push(Hit::plain(rect, Target::Window(action)));
    }
}

pub(super) fn window_control_icon(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    rect: Rect,
    icon: super::graphics::IconKind,
    fallback: &str,
    hovered: bool,
    state: ButtonState,
) {
    let content = Rect::new(
        rect.x.saturating_add(1),
        rect.y + rect.height.saturating_sub(1) / 2,
        2.min(rect.width),
        1,
    )
    .intersection(rect);
    let color = if hovered { Color::White } else { Color::Gray };
    let background = state.style(true).bg.unwrap_or(Color::Reset);
    frame.render_widget(Clear, rect);
    if state != ButtonState::Idle {
        let fill = if rect.height >= 3 { rounded().inner(rect) } else { rect };
        frame.render_widget(Block::default().style(normal().bg(background)), fill);
    }
    if scene.enabled {
        let clip = scene.extend_clip(rect);
        scene.set_transform(super::graphics::GraphTransform {
            viewport: clip,
            scale: 1.0,
            offset_x: -f64::from(clip.x),
            offset_y: -f64::from(clip.y),
        });
        scene.icons.push(super::graphics::Icon {
            heading: false,
            rect: centered_content_area(rect, usize::from(content.width)),
            kind: icon,
            color,
            background,
            gradient: None,
        });
    } else {
        frame.render_widget(
            Paragraph::new(fallback).style(normal().fg(color).bg(background)),
            centered_content_area(rect, fallback.width()),
        );
    }
}

fn clipped_tab_name(name: &str, width: usize) -> String {
    if name.width() <= width {
        return name.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".into();
    }
    let mut clipped = String::new();
    let mut used = 0;
    for grapheme in name.graphemes(true) {
        let grapheme_width = grapheme.width();
        if used + grapheme_width > width - 1 {
            break;
        }
        clipped.push_str(grapheme);
        used += grapheme_width;
    }
    clipped.push('…');
    clipped
}

const PROJECT_TAB_BACKGROUND: Color = Color::Rgb(34, 33, 40);
pub(super) const PROJECT_TAB_ACTIVE_BACKGROUND: Color = Color::Rgb(98, 55, 133);
const PROJECT_TAB_INACTIVE_BORDER: Color = MENU_BORDER;

fn project_tab(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    mut content: Line<'_>,
    rect: Rect,
    offset_x: i32,
    pixel_offset_x: Option<i32>,
    inset: u16,
    clip: Rect,
    active: bool,
    focused: bool,
) -> Rect {
    let border = button_border(active || focused);
    let background = if focused {
        ButtonState::from(true).style(true).bg.unwrap_or(PROJECT_TAB_ACTIVE_BACKGROUND)
    } else if active {
        PROJECT_TAB_ACTIVE_BACKGROUND
    } else {
        PROJECT_TAB_BACKGROUND
    };
    let left = i32::from(rect.x) + offset_x + i32::from(inset);
    let width = rect.width.saturating_sub(inset * 2);
    let visible_left = left.max(i32::from(clip.x));
    let visible_right = (left + i32::from(width)).min(i32::from(clip.right()));
    let inner = Rect::new(
        visible_left.clamp(i32::from(clip.x), i32::from(clip.right())) as u16,
        rect.y + 1,
        visible_right.saturating_sub(visible_left).max(0) as u16,
        1,
    );
    for span in &mut content.spans {
        span.style = span.style.bg(background);
    }
    scene.tabs.push(super::graphics::Tab {
        rect,
        offset_x,
        motion: pixel_offset_x.map(|pixel_offset_x| super::graphics::TabMotion {
            pixel_offset_x,
            label_origin_x: left,
        }),
        clip,
        label: inner,
        active,
        fade_left: false,
        background,
        border,
    });
    let index = scene.tabs.len() - 1;
    if pixel_offset_x.is_some() {
        // Native terminal cells cannot move by pixels. During motion, retain
        // the complete centered label and translate it with its silhouette.
        let mut label = Buffer::empty(Rect::new(0, 0, width, 1));
        Paragraph::new(content)
            .style(normal().bg(background))
            .alignment(Alignment::Center)
            .render(label.area, &mut label);
        scene.capture_moving_tab_label(index, &label);
    } else {
        // At rest, preserve the original terminal-native glyphs and clipping.
        frame.render_widget(Block::default().style(normal().bg(background)), inner);
        let text_left = left + i32::from(width.saturating_sub(content.width() as u16) / 2);
        let text_x = text_left.max(visible_left).min(i32::from(clip.right()));
        let content_area = Rect::new(
            text_x as u16,
            inner.y,
            visible_right.saturating_sub(text_x).max(0) as u16,
            1,
        );
        frame.render_widget(
            Paragraph::new(content)
                .style(normal().bg(background))
                .scroll((0, text_x.saturating_sub(text_left).max(0) as u16)),
            content_area,
        );
        scene.capture_tab_label(index, frame.buffer_mut());
    }
    inner
}

fn render_project_tabs(frame: &mut Frame, app: &mut App, geometry: &mut Geometry, area: Rect) {
    const PLUS_WIDTH: u16 = 9;
    const OVERLAP: u16 = 4;
    const MAX_TAB_WIDTH: u16 = 30;
    geometry.project_tabs = area;
    if area.height < 3 || area.width < PLUS_WIDTH {
        app.project_tab_scroll.motion = None;
        return;
    }
    let header = frame.area();
    let scene = &mut app.project_tabs_scene;
    scene.clip = Rect::new(header.x, area.y, area.right().saturating_sub(header.x), 4);
    scene.tab_baseline = Some(PROJECT_TAB_INACTIVE_BORDER);
    scene.set_transform(super::graphics::GraphTransform {
        viewport: scene.clip,
        scale: 1.0,
        offset_x: -f64::from(scene.clip.x),
        offset_y: -f64::from(scene.clip.y),
    });
    let selected = app
        .project_id
        .and_then(|id| app.projects.iter().position(|project| project.id == id))
        .unwrap_or(0)
        .min(app.projects.len().saturating_sub(1));
    let tab_capacity = area.width.saturating_sub(PLUS_WIDTH - OVERLAP);
    // Three shoulder cells plus at least one clear space on each title side.
    // Compress padding before overflowing, retaining the authored silhouettes.
    let mut padding = 3;
    let mut desired = Vec::with_capacity(app.projects.len());
    let total_width = loop {
        desired.clear();
        desired.extend(app.projects.iter().map(|project| {
            (project.name.width().min(usize::from(MAX_TAB_WIDTH)) as u16 + 6 + padding * 2)
                .min(MAX_TAB_WIDTH)
                .min(tab_capacity)
        }));
        let total = desired
            .iter()
            .map(|width| usize::from(*width))
            .sum::<usize>()
            .saturating_sub(desired.len().saturating_sub(1) * usize::from(OVERLAP));
        if total <= usize::from(tab_capacity) || padding == 1 {
            break total;
        }
        padding -= 1;
    };
    let scroll = &mut app.project_tab_scroll;
    let now = std::time::Instant::now();
    let metrics = super::graphics::Metrics::current();
    let animate = scene.enabled && metrics.is_some() && !scroll.reduced_motion;
    let previous_position = scroll.position_at(now);
    let previous_target = scroll.offset;
    let reveal = scroll.selected != app.project_id || scroll.capacity != tab_capacity;
    scroll.maximum = total_width.saturating_sub(usize::from(tab_capacity));
    if reveal {
        scroll.half_cell = false;
        if let Some(width) = desired.get(selected) {
            let start = desired[..selected]
                .iter()
                .map(|width| usize::from(width.saturating_sub(OVERLAP)))
                .sum::<usize>();
            let end = start + usize::from(*width);
            if start < scroll.offset {
                scroll.offset = start;
            } else if end > scroll.offset + usize::from(tab_capacity) {
                scroll.offset = end.saturating_sub(usize::from(tab_capacity));
            }
        }
        scroll.selected = app.project_id;
        scroll.capacity = tab_capacity;
    }
    scroll.offset = scroll.offset.min(scroll.maximum);
    if scroll.offset == scroll.maximum {
        scroll.half_cell = false;
    }
    if !animate {
        scroll.motion = None;
    } else if previous_target != scroll.offset || previous_position > scroll.maximum as f64 {
        scroll.animate_from(
            previous_position.clamp(0.0, scroll.maximum as f64),
            now,
            true,
        );
    }
    let presented = scroll.paint_position(now);
    let presented_cells = presented.floor() as usize;
    let pixel_offset = scroll
        .motion
        .as_ref()
        .map(|_| -(presented.fract() * f64::from(metrics.unwrap().width)).round() as i32);
    let fractional_cells = pixel_offset.map_or(0.0, |pixels| {
        f64::from(pixels) / f64::from(metrics.unwrap().width)
    });
    let tab_clip = Rect::new(area.x, area.y, tab_capacity, 4);
    let full_clip = Rect::new(area.x, area.y, area.width, 4);
    let plus_x = if tab_capacity < 9 || app.projects.is_empty() {
        area.x
    } else {
        area.x + total_width.min(usize::from(tab_capacity)) as u16 - OVERLAP
    };
    let plus_rect = Rect::new(plus_x, area.y, PLUS_WIDTH, 3);
    // Native labels and raster silhouettes use the same final stacking order:
    // normal projects, the selected project, and finally the fixed '+'.
    for selected_layer in [false, true] {
        let mut position = 0usize;
        for (index, &width) in desired.iter().enumerate() {
            let offset_x = position as i64 - presented_cells as i64;
            position += usize::from(width.saturating_sub(OVERLAP));
            if (index == selected) != selected_layer {
                continue;
            }
            let project = &app.projects[index];
            let active = app.project_id == Some(project.id);
            let displayed_left = offset_x as f64 + fractional_cells;
            if tab_capacity < 9
                || displayed_left + f64::from(width) <= 0.0
                || displayed_left >= f64::from(tab_clip.width)
            {
                continue;
            }
            let offset_x = offset_x as i32;
            let left = (f64::from(area.x) + displayed_left)
                .floor()
                .max(f64::from(area.x)) as u16;
            let right = (f64::from(area.x) + displayed_left + f64::from(width))
                .ceil()
                .min(f64::from(tab_clip.right())) as u16;
            let rect = Rect::new(left, area.y, right.saturating_sub(left), 3);
            let inset = (3 + padding).min((width - 1) / 2);
            let name_color = if active { Color::White } else { Color::Gray };
            let name =
                clipped_tab_name(&project.name, usize::from(width.saturating_sub(inset * 2)));
            let mut content = Line::from(Span::styled(name, normal().fg(name_color)));
            if active {
                for span in &mut content.spans {
                    span.style = span.style.add_modifier(Modifier::BOLD);
                }
            }
            let focused = app.toolbar_selected == Some(ToolbarHover::Header(super::HeaderControl::Project(project.id)));
            let inner = project_tab(
                frame,
                scene,
                content,
                Rect::new(area.x, area.y, width, 3),
                offset_x,
                pixel_offset,
                inset,
                tab_clip,
                active,
                focused,
            );
            let tab = scene.tabs.last_mut().unwrap();
            tab.fade_left = presented > 0.0;
            geometry.hits.push(Hit {
                rect,
                content: inner,
                target: Target::Project(index),
            });
        }
    }
    let color = MAUVE;
    let content = Line::from(Span::styled(
        "+",
        normal().fg(color).add_modifier(Modifier::BOLD),
    ));
    let inner = project_tab(
        frame,
        scene,
        content,
        plus_rect,
        0,
        None,
        4,
        full_clip,
        false,
        app.toolbar_selected == Some(ToolbarHover::Header(super::HeaderControl::CreateProject)),
    );
    geometry.hits.push(Hit {
        rect: plus_rect,
        content: inner,
        target: Target::ProjectCreate,
    });
    if let Some(metrics) = metrics {
        scene.capture_tab_edges(frame.buffer_mut(), metrics);
    }
}

pub(super) fn project_popup_rect(anchor: Rect, width: u16, height: u16, area: Rect) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    let x = anchor.x.min(area.right().saturating_sub(width)).max(area.x);
    let preferred_y = anchor.y;
    let y = preferred_y
        .min(area.bottom().saturating_sub(height))
        .max(area.y);
    Rect::new(x, y, width, height)
}

/// Like hover_box, retain boundary cells: the raster owns only the rounded
/// perimeter and its inner half; terminal text owns the cleared interior.
pub(super) fn popup_panel(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    panel: Rect,
) -> Rect {
    scene.extend_clip(panel);
    let block = rounded().style(normal()).border_style(normal().fg(MENU_BORDER));
    let inner = block.inner(panel);
    if scene.enabled {
        scene.buttons.push(super::graphics::HeaderButton {
            rect: panel, label: inner, pixel_edges: [0; 4], center_contents: false,
            background: Color::Reset, border: MENU_BORDER,
            rounded_left: true, rounded_right: true,
        });
        frame.render_widget(Clear, inner);
    } else {
        frame.render_widget(Clear, panel);
        frame.render_widget(block, panel);
    }
    inner
}

const MENU_TITLE_SCALE: u16 = 168;

fn raster_menu_title(scene: &mut super::graphics::Scene, rect: Rect, text: &str) {
    scene.extend_clip(rect);
    scene.menu_labels.push(super::graphics::MenuLabel {
        rect,
        pixel_offset_y: 0,
        text: text.into(),
        color: Color::Reset,
        column_colors: None,
        background: Color::Reset,
        scale_percent: MENU_TITLE_SCALE,
        compact_heading: false,
    });
}

/// Measure the compact popup before anchoring it. Reserve room for the controls
/// first; in a short terminal the heading falls back to one native text row.
pub(super) struct CompactTitle {
    text: &'static str,
    wrapped: Vec<&'static str>,
    raster_rows: u16,
}

impl CompactTitle {
    pub(super) fn new(text: &'static str, width: u16, graphics: bool) -> Self {
        let columns = usize::from(width.saturating_sub(4)) * 100 / usize::from(MENU_TITLE_SCALE);
        let raster = graphics && columns > 0;
        let wrapped = if raster && text.width() > columns {
            menu_title_lines(text, columns)
        } else { Vec::new() };
        let raster_rows = if raster { 3 * wrapped.len().max(1) as u16 } else { 0 };
        Self { text, wrapped, raster_rows }
    }

    pub(super) fn panel_height(&self, body_rows: u16) -> u16 {
        // Frame, title and divider. Keep the existing fallback geometry.
        body_rows.saturating_add(3 + self.raster_rows.max(1))
    }
}

pub(super) fn compact_dialog_header(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    panel: Rect,
    title: &CompactTitle,
    icon: super::graphics::IconKind,
    minimum_body_rows: u16,
) -> Rect {
    let inner = popup_panel(frame, scene, panel);
    let raster = title.raster_rows > 0
        && inner.height >= minimum_body_rows.saturating_add(title.raster_rows + 1);
    let title_rows = if raster { title.raster_rows } else { 1 };
    let header_rows = if inner.height >= minimum_body_rows.saturating_add(title_rows + 1) {
        title_rows + 1
    } else { inner.height.min(1) };
    if inner.is_empty() { return inner; }
    let icon_width = 2.min(inner.width);
    menu_icon(frame, scene, Rect::new(inner.x, inner.y + (title_rows - 1) / 2, icon_width, 1),
        icon, false, menu_icon_fallback(icon, false));
    let mut label = Rect::new(inner.x + icon_width, inner.y, inner.width - icon_width, 1);
    if raster {
        label.height = 3;
        let lines = if title.wrapped.is_empty() { std::slice::from_ref(&title.text) } else { &title.wrapped };
        for line in lines {
            raster_menu_title(scene, label, line);
            label.y += 3;
        }
    } else {
        frame.render_widget(Paragraph::new(title.text).style(normal().fg(Color::Reset)), label);
    }
    if header_rows > title_rows {
        frame.render_widget(Block::default().borders(Borders::TOP)
            .border_style(normal().fg(MENU_DIVIDER)),
            Rect::new(inner.x, inner.y + title_rows, inner.width, 1));
    }
    Rect::new(inner.x, inner.y + header_rows, inner.width,
        inner.height.saturating_sub(header_rows))
}

/// The three workspace dialogs share the task editor's title, text and controls.
struct WorkspaceDialog {
    panel: Rect,
    body: Rect,
    buttons: [Rect; 2],
}

enum WorkspaceDialogKind {
    Compact(super::graphics::IconKind),
    Goals,
}

impl WorkspaceDialog {
    fn draw(frame: &mut Frame, scene: &mut super::graphics::Scene, title: &str,
        kind: WorkspaceDialogKind, labels: [&str; 2], body_rows: impl FnOnce(u16) -> u16) -> Self {
        let screen = frame.area();
        let (area, width) = match kind {
            WorkspaceDialogKind::Compact(_) => (screen, screen.width.min(56)),
            WorkspaceDialogKind::Goals => {
                // Leave a strip of the board visible even after a terminal resize.
                let area = screen.inner(ratatui::layout::Margin::new(
                    (screen.width / 16).max(u16::from(screen.width > 4)),
                    (screen.height / 16).max(u16::from(screen.height > 8))));
                (area, area.width)
            }
        };
        let pad = if width >= 44 { 2 } else { 0 };
        let buttons_h: u16 = if area.height >= 7 { 3 } else { 1 };
        // Drop optional breathing room before shrinking the input or buttons.
        let (height, gap, compact_header) = match kind {
            WorkspaceDialogKind::Compact(icon) => {
                let columns = width.saturating_sub(2 + 2 * pad);
                let graphical = scene.enabled && area.height >= 10
                    && usize::from(columns.saturating_sub(7)) * 100 >= title.width() * usize::from(MENU_TITLE_SCALE);
                let header_h = if graphical { 3 } else { 1 };
                let base = (2 + header_h + buttons_h + 1).saturating_add(body_rows(columns.max(1)));
                let gap = u16::from(area.height >= base.saturating_add(2));
                (base.saturating_add(2 * gap).min(area.height), gap, Some((icon, graphical, header_h)))
            }
            WorkspaceDialogKind::Goals => (area.height, u16::from(area.height >= 16), None),
        };
        let panel = Rect::new(area.x + (area.width - width) / 2, area.y + (area.height - height) / 2,
            width, height);
        let inner = popup_panel(frame, scene, panel).inner(ratatui::layout::Margin::new(pad, 0));
        let heading_rows = if let Some((icon, graphical, header_h)) = compact_header {
            let heading = Rect::new(inner.x, inner.y, inner.width, header_h.min(inner.height));
            let icon_cols = (if graphical { 6 } else { 2 }).min(inner.width);
            let label_dx = (icon_cols + u16::from(graphical)).min(inner.width);
            menu_icon(frame, scene, Rect::new(heading.x, heading.y, icon_cols, heading.height),
                icon, graphical, menu_icon_fallback(icon, false));
            let label = Rect::new(heading.x + label_dx, heading.y, heading.width - label_dx, heading.height);
            if graphical {
                raster_menu_title(scene, label, title);
            } else {
                frame.render_widget(Paragraph::new(title).style(normal()), label);
            }
            heading.height
        } else {
            // The board-sized editor uses the full menu heading, including its
            // wrapped/stacked raster title and compact terminal fallback.
            menu_heading_rows(frame, scene, inner, title, Some(super::graphics::IconKind::Target),
                false, buttons_h + 4).saturating_sub(1)
        };
        let heading_bottom = inner.y + heading_rows;
        let bh = buttons_h.min(inner.height.saturating_sub(heading_rows));
        let y = inner.bottom() - bh;
        let rule = u16::from(y > heading_bottom + 1);
        if rule != 0 {
            menu_divider_at(frame, scene, inner, u32::from(heading_bottom) * 2 + 1);
        }
        let top = (heading_bottom + rule + gap).min(y);
        // The goals field's lower border *is* the task footer divider. Leave
        // exactly the task footer's clearance before the same button renderer.
        let footer_gap = match kind {
            WorkspaceDialogKind::Goals => super::menu::FOOTER_ACTION_BLANK_ROWS,
            WorkspaceDialogKind::Compact(_) => gap,
        };
        let body = Rect::new(inner.x, top, inner.width, y.saturating_sub(top + footer_gap));
        let between = u16::from(inner.width > 20);
        let slot = 12.min(inner.width.saturating_sub(between) / 2);
        // Native captions sit on whole cells. Match each button's width parity
        // to its caption so Center never has to round away half a cell.
        let [first, second] = labels.map(|label| {
            let cells = label.width() as u16;
            slot - u16::from(slot > cells && (slot - cells) % 2 != 0)
        });
        let buttons = [Rect::new(inner.x, y, first, bh),
            Rect::new(inner.x + first + between, y, second, bh)];
        Self { panel, body, buttons }
    }

    fn actions(&self, frame: &mut Frame, scene: &mut super::graphics::Scene,
        labels: [&str; 2], state: impl Fn(usize, Rect) -> (bool, bool, bool)) {
        for (index, rect) in self.buttons.into_iter().enumerate() {
            if rect.is_empty() { continue; }
            let (focused, hovered, enabled) = state(index, rect);
            let compact = rect.height < MENU_CONTROL_HEIGHT;
            // Hover animates the caption without claiming the keyboard selection.
            task_footer_button(frame, scene, rect, labels[index], Color::Rgb(255, 255, 255),
                (hovered && enabled).then_some(MenuTextAnimation::Neutral), scene.elapsed_ms, focused, enabled, compact);
        }
    }
}

pub(super) fn decision_dialog(
    frame: &mut Frame, scene: &mut super::graphics::Scene,
    heading: &'static str, icon: super::graphics::IconKind, question: &str, labels: [&str; 2],
    state: impl Fn(usize, Rect) -> (bool, bool, bool),
) -> (Rect, [Rect; 2]) {
    let message = Paragraph::new(question).style(form_label_style()).wrap(Wrap { trim: false });
    let dialog = WorkspaceDialog::draw(frame, scene, heading, WorkspaceDialogKind::Compact(icon), labels, |cols|
        message.line_count(cols).clamp(1, usize::from(u16::MAX)) as u16);
    frame.render_widget(message, dialog.body);
    dialog.actions(frame, scene, labels, state);
    (dialog.panel, dialog.buttons)
}

/// Shared destructive confirmation shell. Each caller owns the action/keyboard dispatch.
pub(super) fn deletion_dialog(frame: &mut Frame, scene: &mut super::graphics::Scene, panel: Rect,
    title: &CompactTitle, question: &str, question_height: u16) -> [Rect; 2] {
    let inner = compact_dialog_header(frame, scene, panel, title, super::graphics::IconKind::Delete,
        question_height.saturating_add(3));
    let action_height = if inner.height >= 4 { 3 } else { 1.min(inner.height) };
    frame.render_widget(Paragraph::new(question).style(normal().fg(MUTED)).wrap(Wrap { trim: false }),
        Rect::new(inner.x, inner.y, inner.width, question_height.min(inner.height.saturating_sub(action_height))));
    let gap = u16::from(inner.width >= 21);
    let width = 10.min(inner.width.saturating_sub(gap) / 2);
    let confirm = Rect::new(inner.x, inner.bottom().saturating_sub(action_height), width, action_height);
    let x = confirm.right() + gap;
    [confirm, Rect::new(x, confirm.y, 10.min(inner.right().saturating_sub(x)), action_height)]
}

/// Name fields share the border/content inset used by native editor inputs.
pub(super) fn rename_field(frame: &mut Frame, row: Rect, focused: bool) -> (Rect, Rect) {
    let label_width = 6.min(row.width.saturating_sub(3));
    frame.render_widget(Paragraph::new("Name:").style(normal()),
        Rect::new(row.x, row.y + row.height.saturating_sub(1) / 2, label_width, 1)
            .intersection(row));
    let control = Rect::new(row.x + label_width, row.y,
        row.width.saturating_sub(label_width), row.height);
    let block = rounded().borders(if control.height >= 3 {
        Borders::ALL
    } else {
        Borders::LEFT | Borders::RIGHT
    }).border_style(normal().fg(button_border(focused)));
    let content = block.inner(control);
    frame.render_widget(block, control);
    (control, content)
}

pub(super) fn rename_controls(inner: Rect, status_rows: u16) -> [Rect; 4] {
    let action_height = if inner.height >= 4 { 3 } else { 1.min(inner.height) };
    let field_height = if inner.height >= action_height + 3 + u16::from(status_rows > 0) {
        3
    } else {
        1.min(inner.height.saturating_sub(action_height))
    };
    let field = Rect::new(inner.x, inner.y, inner.width, field_height);
    let y = inner.bottom().saturating_sub(action_height);
    let feedback = Rect::new(inner.x, field.bottom(), inner.width, y.saturating_sub(field.bottom()));
    let save_width = 8.min(inner.width.saturating_sub(8));
    let gap = u16::from(inner.width >= save_width + 11);
    let save = Rect::new(inner.x, y, save_width, action_height);
    let cancel = Rect::new(save.right() + gap, y,
        10.min(inner.width.saturating_sub(save_width + gap)), action_height);
    [field, feedback, save, cancel]
}

pub(super) fn compact_dialog_button(frame: &mut Frame, scene: &mut super::graphics::Scene,
    rect: Rect, label: &str, ink: Color, focused: bool, hovered: bool, enabled: bool) {
    let content = if hovered && enabled {
        standard_hover_line(label, scene.elapsed_ms)
    } else {
        Line::from(Span::styled(label, normal().fg(if enabled { ink } else { PLACEHOLDER })))
    };
    super::menu::scene_button(frame, scene, content, rect, focused, enabled, false);
}

pub(super) fn context_menu(
    frame: &mut Frame,
    geometry: &mut Geometry,
    scene: &mut super::graphics::Scene,
    anchor: Rect,
    selected: usize,
    hovered: Option<usize>,
    elapsed_ms: u128,
) -> (Rect, [Rect; 2]) {
    let result = context_action_rows(frame, scene, anchor, selected, hovered, elapsed_ms,
        [("Rename", true, FOCUS), ("Delete", true, RED)]);
    geometry.hits.push(Hit::plain(result.0, Target::ProjectPopup));
    result
}

pub(super) fn context_action_rows<const N: usize>(frame: &mut Frame, scene: &mut super::graphics::Scene,
    anchor: Rect, selected: usize, hovered: Option<usize>, elapsed_ms: u128,
    actions: [(&str, bool, Color); N]) -> (Rect, [Rect; N]) {
    let panel = project_popup_rect(anchor, 28, N as u16 + 2, frame.area());
    let inner = popup_panel(frame, scene, panel);
    let mut rows = [Rect::default(); N];
    for (index, (label, enabled, accent)) in actions.into_iter().enumerate() {
        if index >= usize::from(inner.height) { break; }
        let rect = Rect::new(inner.x + 1, inner.y + index as u16, inner.width.saturating_sub(2), 1);
        rows[index] = rect;
        let text = format!("{} {label}", if selected == index { "›" } else { " " });
        let color = if !enabled { PLACEHOLDER } else if selected == index { accent } else { MUTED };
        let line = if enabled && hovered == Some(index) { standard_hover_line(&text, elapsed_ms) }
            else { Line::styled(text, normal().fg(color)) };
        super::menu::buffer_button(frame.buffer_mut(), line, rect, selected == index,
            enabled, true, normal().fg(MENU_BORDER));
    }
    (panel, rows)
}

/// Resolve dialog keys from the same visible, enabled hit boxes used by the mouse.
pub(super) fn dialog_destination<T: Copy + Eq>(
    stops: impl Iterator<Item = (T, Rect)> + Clone,
    focus: T,
    key: KeyCode,
) -> Option<T> {
    let mut stops = stops.filter(|(_, rect)| !rect.is_empty());
    let current = stops.clone().position(|(id, _)| id == focus);
    let index = match key {
        KeyCode::Home => 0,
        KeyCode::End => stops.clone().count().checked_sub(1)?,
        KeyCode::Enter => current?,
        _ => directional_index(stops.clone().map(|(_, rect)| rect), current, key)?,
    };
    stops.nth(index).map(|(id, _)| id)
}

pub(super) enum NameAction { None, Save, Cancel }

pub(super) fn name_key(key: KeyEvent, hits: &[Hit], focus: &mut usize,
    name: &mut super::input::Input, editable: bool) -> NameAction {
    let stops = hits.iter().filter_map(|hit| Some((match hit.target {
        Target::ProjectNameInput { .. } if editable => 0, Target::ProjectRenameSave => 1,
        Target::ProjectCancel => 2, _ => return None,
    }, hit.rect)));
    if key.modifiers.is_empty() && matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down)
        && !(editable && *focus == 0 && name.keeps_arrow(key, 100, false)) {
        if let Some(next) = dialog_destination(stops, *focus, key.code) { *focus = next; }
    } else if key.code == KeyCode::Enter {
        if let Some(index) = dialog_destination(stops, *focus, key.code) {
            return if index == 2 { NameAction::Cancel } else { NameAction::Save };
        }
    } else if editable && *focus == 0 {
        name.key(key, 100, false);
    }
    NameAction::None
}

/// Rename Workspace and Save Context Preset deliberately share the same field,
/// cursor projection, focus stops, spacing and buttons.
pub(super) fn name_dialog(
    frame: &mut Frame, scene: &mut super::graphics::Scene, hits: &mut Vec<Hit>,
    title: &str, icon: super::graphics::IconKind, placeholder: &str, name: &super::input::Input,
    status: &str, focus: &mut usize, editable: bool, busy: bool, hovered: impl Fn(usize, Rect) -> bool,
    elapsed: u128,
) -> Rect {
    let labels = ["Save", "Cancel"];
    let dialog = WorkspaceDialog::draw(frame, scene, title, WorkspaceDialogKind::Compact(icon), labels, |cols| {
        if status.is_empty() { 3 } else {
            3u16.saturating_add(Paragraph::new(status).wrap(Wrap { trim: false })
                .line_count(cols).min(u16::MAX as usize) as u16)
        }
    });
    hits.push(Hit::plain(dialog.panel, Target::ProjectPopup));
    let [save, cancel] = dialog.buttons;
    let body = dialog.body;
    let field_h = if body.height >= 3 { 3 } else { body.height.min(1) };
    let field_row = Rect::new(body.x, body.y, body.width, field_h);
    let feedback = Rect::new(body.x, field_row.bottom(), body.width, body.height - field_h);
    let enabled = [editable && field_row.width >= 3 && field_row.height > 0,
        !busy && !save.is_empty(), !busy && !cancel.is_empty()];
    if !enabled.get(*focus).copied().unwrap_or(false)
        && let Some(first) = enabled.iter().position(|available| *available) {
        *focus = first;
    }
    let name_w = 6.min(field_row.width.saturating_sub(3));
    let label = Rect::new(field_row.x, field_row.y + field_h.saturating_sub(1) / 2, name_w, field_h.min(1));
    frame.render_widget(Paragraph::new("Name:").style(form_label_style()), label);
    let control = Rect::new(field_row.x + name_w, field_row.y, field_row.width - name_w, field_h);
    let focused = editable && *focus == 0;
    let (field, lines, left, cursor) = single_line_editor(frame.buffer_mut(), scene, name,
        control, focused, placeholder, elapsed, button_border(focused));
    if editable && !field.is_empty() {
        hits.push(Hit { rect: control, content: field, target: Target::ProjectNameInput { lines, left, content: field } });
    }
    if let Some(cursor) = cursor { frame.set_cursor_position(cursor); }
    dialog.actions(frame, scene, labels, |i, rect| (!busy && *focus == i + 1, hovered(i, rect), !busy));
    for (rect, target) in [(save, Target::ProjectRenameSave), (cancel, Target::ProjectCancel)] {
        if !rect.is_empty() && !busy { hits.push(Hit::boxed(rect, target)); }
    }
    frame.render_widget(Paragraph::new(status).wrap(Wrap { trim: false }).style(normal().fg(MUTED)), feedback);
    dialog.panel
}

/// The same two editor surfaces own the check; the summary consumes no space
/// unless the project is enrolled or a read failed.
fn completion_entry(frame: &mut Frame, hits: &mut Vec<Hit>, area: Rect, check: &super::completion::Panel) -> Rect {
    if check.summary.is_empty() || area.height == 0 { return area; }
    let row = Rect::new(area.x, area.y, area.width, 1);
    frame.render_widget(Paragraph::new(check.summary.as_str()).style(form_label_style()), row);
    hits.push(Hit::plain(row, Target::Completion(super::completion::Control::Open)));
    Rect::new(area.x, row.bottom(), area.width, area.height - 1)
}

fn completion_sheet(frame: &mut Frame, scene: &mut super::graphics::Scene, hits: &mut Vec<Hit>,
    check: &mut super::completion::Panel, title: &str, elapsed: u128) {
    use super::completion::Control;
    let labels = ["Submit", "Back"];
    let dialog = WorkspaceDialog::draw(frame, scene, title, WorkspaceDialogKind::Goals, labels, |_| 0);
    hits.push(Hit::plain(dialog.panel, Target::ProjectPopup));
    let b = dialog.body;
    let reload = Rect::new(b.x, b.y, b.width, u16::from(b.height > 2));
    frame.render_widget(Paragraph::new("F5 Reload check & reset draft · PgUp/PgDn Scroll findings").style(form_label_style()), reload);
    if !check.busy() { hits.push(Hit::plain(reload, Target::Completion(Control::Reload))); }
    let field_h = if b.height >= 8 { 3 } else { b.height.min(1) };
    let label_h = u16::from(b.height >= 3);
    let remaining = b.height.saturating_sub(field_h + label_h + reload.height);
    let feedback = Paragraph::new(check.feedback.as_str()).wrap(Wrap { trim: false }).style(form_label_style());
    let feedback_h = if check.feedback.is_empty() { 0 } else {
        feedback.line_count(b.width.max(1)).min(usize::from(remaining)) as u16
    };
    let reader = Rect::new(b.x, reload.bottom(), b.width, remaining - feedback_h);
    let text = Paragraph::new(check.details.as_ref()).wrap(Wrap { trim: false }).style(normal());
    check.scroll = check.scroll.min(text.line_count(b.width.max(1)).saturating_sub(usize::from(reader.height)).min(usize::from(u16::MAX)) as u16);
    frame.render_widget(text.scroll((check.scroll, 0)), reader);
    let label = Rect::new(b.x, reader.bottom(), b.width, label_h);
    frame.render_widget(Paragraph::new("Candidate SHA-256").style(form_label_style()), label);
    let field = Rect::new(b.x, label.bottom(), b.width, field_h);
    let focused = check.editable() && check.focus == 0;
    let (content, _, left, cursor) = single_line_editor(frame.buffer_mut(), scene, &check.input, field,
        focused, "64 lowercase hexadecimal characters", elapsed, button_border(focused));
    if check.editable() { hits.push(Hit { rect: field, content, target: Target::Completion(Control::Input(left)) }); }
    if let Some(cursor) = cursor { frame.set_cursor_position(cursor); }
    frame.render_widget(feedback, Rect::new(b.x, field.bottom(), b.width, feedback_h));
    dialog.actions(frame, scene, labels, |i, _| {
        let enabled = if i == 0 { check.can_submit() } else { !check.busy() };
        (enabled && check.focus == i + 1, false, enabled)
    });
    if check.can_submit() { hits.push(Hit::boxed(dialog.buttons[0], Target::Completion(Control::Submit))); }
    if !check.busy() { hits.push(Hit::boxed(dialog.buttons[1], Target::Completion(Control::Back))); }
}

fn project_goals_dialog(frame: &mut Frame, app: &mut App, hits: &mut Vec<Hit>, elapsed: u128) {
    use herdr_trackr::types::MAX_PROJECT_GOALS_CHARS;

    let editor = &mut app.project_goals;
    let scene = &mut app.popup_scene;
    if editor.completion.open {
        return completion_sheet(frame, scene, hits, &mut editor.completion, "Workspace Goals · Completion check", elapsed);
    }
    let labels = ["Save", "Cancel"];
    let dialog = WorkspaceDialog::draw(frame, scene, "Set Workspace Goals",
        WorkspaceDialogKind::Goals, labels, |_| 0);
    hits.push(Hit::plain(dialog.panel, Target::ProjectPopup));
    let body = completion_entry(frame, hits, dialog.body, &editor.completion);
    let label_h = u16::from(body.height >= 3);
    let feedback = Paragraph::new(editor.status.as_str()).style(form_label_style()).wrap(Wrap { trim: false });
    let feedback_h = if editor.status.is_empty() { 0 } else {
        (feedback.line_count(body.width.max(1)) as u16).min(body.height.saturating_sub(label_h + 2))
    };
    let caption = if editor.completion.goals_locked { "Workspace Goals (read-only)" } else { "Workspace Goals (Leave blank to auto-fill)" };
    let label = menu_label(caption, None,
        Some((editor.input.text.chars().count(), MAX_PROJECT_GOALS_CHARS, "")), body.width);
    frame.render_widget(Paragraph::new(label).style(form_label_style()),
        Rect::new(body.x, body.y, body.width, label_h));
    frame.render_widget(feedback, Rect::new(body.x, body.bottom() - feedback_h, body.width, feedback_h));
    let available = body.height - label_h - feedback_h;
    let control = Rect::new(body.x, body.y + label_h, body.width, available);
    let editable = editor.editable();
    let focused = editable && app.menu_focus == 0;
    let block = rounded().borders(if control.height >= 3 { Borders::ALL } else { Borders::LEFT | Borders::RIGHT })
        .border_style(normal().fg(button_border(focused)));
    let inner = block.inner(control);
    frame.render_widget(block, control);
    // Keep the rail's column stable as the draft grows. On a very small
    // terminal preserve a usable text cell instead of drawing a partial rail.
    let rail_w = u16::from(inner.width > 1 && inner.height >= 3);
    let text = Rect::new(inner.x, inner.y, inner.width - rail_w, inner.height);
    let rail = Rect::new(text.right(), inner.y, rail_w, inner.height);
    let lines = editor.input.lines(usize::from(text.width.max(1)));
    let cursor = super::menu::input_lines(frame.buffer_mut(), &editor.input, &lines, text,
        focused, &mut editor.first_row, editor.follow_cursor, elapsed, normal());
    if editor.input.text.is_empty() && editable {
        frame.render_widget(Paragraph::new("What should this workspace achieve?")
            .wrap(Wrap { trim: false }).style(normal().fg(PLACEHOLDER)), text);
    }
    if let Some(cursor) = cursor { frame.set_cursor_position(cursor); }
    let maximum = lines.len().saturating_sub(usize::from(text.height));
    editor.rail.draw(frame, rail, true, maximum, editor.first_row);
    if editable && !text.is_empty() {
        hits.push(Hit::plain(text, Target::ProjectGoalsInput { lines }));
        if !rail.is_empty() && maximum > 0 {
            hits.push(Hit::plain(rail, Target::ProjectGoalsRail { maximum }));
        }
    }
    dialog.actions(frame, scene, labels, |i, _| {
        let enabled = if i == 0 { editor.can_save() } else { !editor.saving };
        let hover = if i == 0 { MenuHover::ProjectGoals } else { MenuHover::ProjectCancel };
        (enabled && app.menu_focus == i + 1, app.menu_hovered == Some(hover), enabled)
    });
    if editor.can_save() { hits.push(Hit::boxed(dialog.buttons[0], Target::ProjectGoalsSave)); }
    if !editor.saving { hits.push(Hit::boxed(dialog.buttons[1], Target::ProjectCancel)); }
}

fn render_project_action(
    frame: &mut Frame,
    app: &mut App,
    geometry: &mut Geometry,
    elapsed_ms: u128,
) {
    let Some(action) = app.project_action else {
        return;
    };
    let id = match action {
        ProjectAction::Menu { id, .. }
        | ProjectAction::Rename { id }
        | ProjectAction::Delete { id } => id,
        ProjectAction::Goals { .. } => return project_goals_dialog(frame, app, &mut geometry.hits, elapsed_ms),
    };
    let Some(index) = app.projects.iter().position(|project| project.id == id) else {
        return;
    };
    let area = frame.area();
    // Resizing or tab scrolling must not hide an already-open dialog.
    let anchor = app.project_context_origin.map_or_else(|| {
        let tab = geometry.hits.iter().find_map(|hit| {
            matches!(hit.target, Target::Project(hit_index) if hit_index == index).then_some(hit.rect)
        }).unwrap_or(Rect::new(area.x, area.y, 0, 0));
        Rect::new(tab.x, tab.bottom(), 0, 0)
    }, |(x, y)| Rect::new(x, y, 0, 0));
    match action {
        ProjectAction::Menu { selected, .. } => {
            let hovered = match app.menu_hovered {
                Some(MenuHover::ProjectRename) => Some(0),
                Some(MenuHover::ProjectDelete) => Some(1),
                Some(MenuHover::ProjectGoals) => Some(2),
                _ => None,
            };
            let delete_enabled = !app.busy && app.project_creation.is_none();
            let selected = if selected >= usize::from(area.height.saturating_sub(2))
                || selected == 1 && !delete_enabled { 0 } else { selected };
            app.project_action = Some(ProjectAction::Menu { id, selected });
            let (panel, [rename, delete, goals]) = context_action_rows(frame, &mut app.popup_scene,
                anchor, selected, hovered, elapsed_ms,
                [("Rename", !app.busy, FOCUS), ("Delete", delete_enabled, RED), ("Set Workspace Goals", !app.busy, FOCUS)]);
            geometry.hits.push(Hit::plain(panel, Target::ProjectPopup));
            if !app.busy {
                geometry.hits.push(Hit::plain(rename, Target::ProjectRename));
            }
            if delete_enabled {
                geometry.hits.push(Hit::plain(delete, Target::ProjectDelete));
            }
            if !app.busy && !goals.is_empty() {
                geometry.hits.push(Hit::plain(goals, Target::ProjectGoals));
            }
        }
        ProjectAction::Goals { .. } => unreachable!("the centered editor does not need its original tab geometry"),
        ProjectAction::Rename { .. } => {
            let status = if app.project_draft.uncertain {
                "Outcome unknown. Name locked; Save retries the same request."
            } else { app.message.as_str() };
            let editable = !app.busy && app.project_draft.submitted.is_none();
            name_dialog(frame, &mut app.popup_scene, &mut geometry.hits, "Rename Workspace",
                super::graphics::IconKind::Edit, "Workspace name", &app.project_draft.name, status,
                &mut app.menu_focus, editable, app.busy, |i, _| {
                    let hover = if i == 0 { MenuHover::ProjectRename } else { MenuHover::ProjectCancel };
                    app.menu_hovered.as_ref() == Some(&hover)
                }, elapsed_ms);
        }
        ProjectAction::Delete { .. } => {
            let labels = ["Delete", "Cancel"];
            let question = format!(
                "Delete \"{}\"? This will permanently remove the workspace from both Herdr and Trackr.",
                app.projects[index].name
            );
            let allowed = !app.busy && app.project_creation.is_none();
            if !app.busy && !allowed { app.menu_focus = 1; }
            let (panel, [confirm, cancel]) = decision_dialog(frame, &mut app.popup_scene,
                "Delete Workspace?", super::graphics::IconKind::Delete, &question, labels, |i, _| {
                    let enabled = if i == 0 { allowed } else { !app.busy };
                    let hover = if i == 0 { MenuHover::ProjectConfirmDelete } else { MenuHover::ProjectCancel };
                    (enabled && app.menu_focus == i, app.menu_hovered.as_ref() == Some(&hover), enabled)
                });
            geometry.hits.push(Hit::plain(panel, Target::ProjectPopup));
            if allowed && !confirm.is_empty() { geometry.hits.push(Hit::boxed(confirm, Target::ProjectConfirmDelete)); }
            if !app.busy { geometry.hits.push(Hit::boxed(cancel, Target::ProjectCancel)); }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct DagPanBounds {
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
}

fn dag_axis_pan_bounds(world_length: f64, viewport_length: i32, offset: f64) -> (i32, i32) {
    if world_length <= 0.0 || viewport_length <= 0 {
        return (0, 0);
    }
    // Keep an edge visible, not necessarily centered. Short collapsed scenes
    // still need enough pan range to preserve the clicked owner's position.
    (
        (offset - f64::from(viewport_length.saturating_sub(1))).floor() as i32,
        (offset + world_length - 1.0).ceil() as i32,
    )
}

fn dag_pan_bounds(layout: &DagLayout, viewport: Rect, scale: f64) -> DagPanBounds {
    if layout.nodes.is_empty() && layout.agent_lanes.is_empty() {
        return DagPanBounds::default();
    }
    let transform = DagTransform::new(viewport, layout, 0, 0, scale);
    let (min_x, max_x) = dag_axis_pan_bounds(
        f64::from(layout.world_width) * scale,
        i32::from(viewport.width),
        transform.offset_x,
    );
    let (min_y, max_y) = dag_axis_pan_bounds(
        f64::from(layout.world_height) * scale,
        i32::from(viewport.height),
        transform.offset_y,
    );
    DagPanBounds {
        min_x,
        max_x,
        min_y,
        max_y,
    }
}

fn dag_reveal_axis(
    pan: i32,
    node_start: f64,
    node_end: f64,
    viewport_length: i32,
    offset: f64,
    min_pan: i32,
    max_pan: i32,
) -> i32 {
    let length = f64::from(viewport_length);
    let visible_start = f64::from(pan) - offset;
    let next = if viewport_length <= 0 || node_end - node_start > length {
        ((node_start + node_end) / 2.0 + offset - length / 2.0).round()
    } else if node_start < visible_start {
        (node_start + offset).floor()
    } else if node_end > visible_start + length {
        (node_end + offset - length).ceil()
    } else {
        f64::from(pan)
    };
    (next as i32).clamp(min_pan, max_pan)
}

pub(super) fn preserve_dag_viewport(app: &App) -> DagCameraRequest {
    let transform = DagTransform::new(
        dag_viewport(app.geometry.dag),
        &app.task_graph.layout,
        app.dag_pan_x,
        app.dag_pan_y,
        dag_scale(app.dag_zoom),
    );
    DagCameraRequest::PreserveViewport {
        offset_x: transform.offset_x,
        offset_y: transform.offset_y,
    }
}

fn apply_dag_camera(app: &mut App, layout: &DagLayout, viewport: Rect) {
    let scale = dag_scale(app.dag_zoom);
    let bounds = dag_pan_bounds(layout, viewport, scale);
    let centered = DagTransform::new(viewport, layout, 0, 0, scale);
    let mut pan_x = app.dag_pan_x.clamp(bounds.min_x, bounds.max_x);
    let mut pan_y = app.dag_pan_y.clamp(bounds.min_y, bounds.max_y);
    let request = std::mem::replace(&mut app.dag_camera_request, DagCameraRequest::None);
    let selected_node = || {
        if app.selected_task().is_none() {
            return None;
        }
        // Ghosts occupy display slots, but selection always indexes live tasks.
        let index = app
            .afk_deletions
            .iter()
            .rev()
            .filter(|ghost| Some(ghost.event.task.project_id) == app.project_id)
            .fold(app.dag_selected, |index, ghost| {
                index + usize::from(ghost.event.position <= index as u64)
            });
        layout.nodes.get(index)
    };
    match request {
        DagCameraRequest::None => {}
        DagCameraRequest::CenterLane => {
            if let Some(lane) = layout
                .agent_lanes
                .iter()
                .find(|lane| Some(&lane.agent) == app.kanban_agent.as_ref())
            {
                let (x, y) = lane.first_task;
                pan_x = (f64::from(x) * scale + centered.offset_x - f64::from(viewport.width) / 2.0)
                    .round() as i32;
                pan_y = (f64::from(y) * scale + centered.offset_y
                    - f64::from(viewport.height) / 3.0)
                    .round() as i32;
                pan_x = pan_x.clamp(bounds.min_x, bounds.max_x);
                pan_y = pan_y.clamp(bounds.min_y, bounds.max_y);
            }
        }
        DagCameraRequest::PreserveViewport { offset_x, offset_y } => {
            // Checklist reflow changes centering even when the owner has not
            // moved in world space. Keep its disclosure under the pointer.
            pan_x = (f64::from(app.dag_pan_x) + centered.offset_x - offset_x).round() as i32;
            pan_y = (f64::from(app.dag_pan_y) + centered.offset_y - offset_y).round() as i32;
            pan_x = pan_x.clamp(bounds.min_x, bounds.max_x);
            pan_y = pan_y.clamp(bounds.min_y, bounds.max_y);
        }
        DagCameraRequest::RevealSelected => {
            if let Some(selected) = selected_node() {
                let condition = layout
                    .loops
                    .iter()
                    .find(|condition| condition.owner == selected.index);
                let bottom = condition
                    .filter(|condition| {
                        f64::from(condition.exit_y - selected.rect.y) * scale
                            <= f64::from(viewport.height)
                    })
                    .map_or(selected.rect.bottom(), |condition| condition.exit_y);
                pan_x = dag_reveal_axis(
                    pan_x,
                    f64::from(selected.rect.x) * scale,
                    f64::from(selected.rect.right()) * scale,
                    i32::from(viewport.width),
                    centered.offset_x,
                    bounds.min_x,
                    bounds.max_x,
                );
                pan_y = dag_reveal_axis(
                    pan_y,
                    f64::from(selected.rect.y) * scale,
                    f64::from(bottom) * scale,
                    i32::from(viewport.height),
                    centered.offset_y,
                    bounds.min_y,
                    bounds.max_y,
                );
            }
        }
        DagCameraRequest::CenterSelected => {
            if let Some(selected) = selected_node() {
                pan_x = if f64::from(layout.content_right - layout.content_left) * scale
                    > f64::from(viewport.width)
                {
                    ((f64::from(selected.rect.x) + f64::from(selected.rect.width) / 2.0) * scale
                        + centered.offset_x
                        - f64::from(viewport.width) / 2.0)
                        .round() as i32
                } else {
                    0
                }
                .clamp(bounds.min_x, bounds.max_x);
                pan_y = if f64::from(layout.world_height) * scale > f64::from(viewport.height) {
                    ((f64::from(selected.rect.y) + f64::from(selected.rect.height) / 2.0) * scale
                        - f64::from(viewport.height) / 2.0)
                        .round() as i32
                } else {
                    0
                }
                .clamp(bounds.min_y, bounds.max_y);
            }
        }
        DagCameraRequest::ZoomAt {
            screen_x,
            screen_y,
            old_zoom,
        } => {
            let old_scale = dag_scale(old_zoom);
            let old_bounds = dag_pan_bounds(layout, viewport, old_scale);
            let old = DagTransform::new(
                viewport,
                layout,
                app.dag_pan_x.clamp(old_bounds.min_x, old_bounds.max_x),
                app.dag_pan_y.clamp(old_bounds.min_y, old_bounds.max_y),
                old_scale,
            );
            let new = DagTransform::new(viewport, layout, 0, 0, scale);
            let pointer_x = f64::from(
                screen_x
                    .saturating_sub(viewport.x)
                    .min(viewport.width.saturating_sub(1)),
            );
            let pointer_y = f64::from(
                screen_y
                    .saturating_sub(viewport.y)
                    .min(viewport.height.saturating_sub(1)),
            );
            let anchor_x = (pointer_x + f64::from(old.pan_x) - old.offset_x) / old_scale;
            let anchor_y = (pointer_y + f64::from(old.pan_y) - old.offset_y) / old_scale;
            pan_x = ((anchor_x * scale + new.offset_x - pointer_x).round() as i32)
                .clamp(bounds.min_x, bounds.max_x);
            pan_y = ((anchor_y * scale + new.offset_y - pointer_y).round() as i32)
                .clamp(bounds.min_y, bounds.max_y);
        }
    }
    if !matches!(request, DagCameraRequest::None)
        && let Some(drag) = &mut app.dag_drag
    {
        // An accepted camera request supersedes the gesture's old origin,
        // without resetting its crossed threshold or moving its last pointer.
        drag.start_pan_x = pan_x;
        drag.start_pan_y = pan_y;
    }
    app.dag_pan_x = pan_x;
    app.dag_pan_y = pan_y;
}

fn dag_word_lines(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in text.split_whitespace() {
        if !line.is_empty() && used + 1 + word.width() > width {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        if !line.is_empty() {
            line.push(' ');
            used += 1;
        }
        for grapheme in word.graphemes(true) {
            let cells = grapheme.width();
            if used + cells > width && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            if cells > width {
                // A grapheme wider than a row cannot be split.
                lines.push("…".to_owned());
                continue;
            }
            line.push_str(grapheme);
            used += cells;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

pub(super) fn dag_title_lines(text: &str, width: usize, max_rows: usize) -> Vec<String> {
    if width == 0 || max_rows == 0 {
        return Vec::new();
    }
    let mut lines = dag_word_lines(text, width);
    if lines.len() > max_rows {
        lines.truncate(max_rows);
        let last = lines.last_mut().unwrap();
        *last = ellipsis(&format!("{last}…"), width);
    } else if lines.len() > 1 {
        // Find the narrowest measure retaining the same row count. This avoids
        // a nearly full first row followed by an isolated final word.
        let rows = lines.len();
        let mut low = width / 2;
        let mut high = width;
        while low + 1 < high {
            let candidate = (low + high) / 2;
            let balanced = dag_word_lines(text, candidate);
            if balanced.len() <= rows {
                high = candidate;
                lines = balanced;
            } else {
                low = candidate;
            }
        }
    }
    lines
}

fn dag_node_buffer(
    task: &Task,
    color: Color,
    index: usize,
    selected: bool,
    hovered: bool,
    metrics: DagMetrics,
    elapsed_ms: u128,
    checklist_root: bool,
    checklist_expanded: Option<bool>,
) -> Buffer {
    let node = Rect::new(0, 0, metrics.node_width as u16, metrics.node_height as u16);
    let style = normal().fg(color).bg(DAG_CARD);
    let border = if selected { button_border(true) } else { color };
    let block = rounded()
        .style(style)
        .border_style(normal().fg(border).bg(DAG_CARD));
    let inner = block.inner(node);
    let mut buffer = Buffer::empty(node);
    block.render(node, &mut buffer);
    if inner.is_empty() {
        return buffer;
    }
    let symbol = task_kind_symbol(task.task_kind);
    let symbol_width = 3;
    let suffix_width = dag_title_suffix_width(task);
    let prefix = dag_title_prefix(index, checklist_root, checklist_expanded);
    let capacity = usize::from(inner.width).saturating_sub(suffix_width);
    let title_width = capacity.saturating_sub(prefix.width());
    let text = task_card_text(task);
    let metadata = loop_card_metadata(task);
    let children = subagent_summary(task);
    let title_height = inner
        .height
        .saturating_sub(u16::from(metadata.is_some()) * 2)
        .saturating_sub(u16::from(children.is_some()));
    let mut titles = dag_card_lines(task, &text, title_width, usize::from(title_height));
    if titles.is_empty() {
        titles.push(String::new());
    }
    let content_y = inner.y + title_height.saturating_sub(titles.len() as u16) / 2;
    for (row, title) in titles.iter().enumerate() {
        let title = if row == 0 {
            format!("{prefix}{title}")
        } else {
            format!("{:padding$}{title}", "", padding = prefix.width())
        };
        let line = if hovered {
            Line::from(task_kind_gradient_spans(
                &title,
                task.task_kind,
                color,
                elapsed_ms,
                0,
                title.width(),
            ))
        } else {
            Line::from(title.as_str())
        };
        Paragraph::new(line).style(style).render(
            Rect::new(inner.x, content_y + row as u16, capacity as u16, 1),
            &mut buffer,
        );
    }
    let checkbox_x = inner.right().saturating_sub(3);
    buffer[(checkbox_x, content_y)]
        .set_symbol(if super::failed_terminal_task(task) {
            "×"
        } else if task.status == Status::Done {
            "☑"
        } else {
            "☐"
        })
        .set_style(normal().fg(if super::failed_terminal_task(task) { RED } else { DAG_NEUTRAL }).bg(DAG_CARD));
    if let Some(symbol) = symbol {
        Paragraph::new(symbol).style(style).render(
            Rect::new(
                checkbox_x.saturating_sub(symbol_width as u16 + 1),
                content_y,
                symbol_width as u16,
                1,
            ),
            &mut buffer,
        );
    }
    if let Some(expanded) = checklist_expanded {
        paint_checklist_chevron(
            &mut buffer,
            Rect::new(inner.x, content_y, capacity as u16, 1),
            expanded,
            color,
            false,
        );
    }
    if let Some(summary) = children {
        Paragraph::new(summary).style(style).render(
            Rect::new(inner.x, inner.y + title_height, inner.width, 1), &mut buffer,
        );
    }
    if let Some(metadata) = metadata {
        let area = Rect::new(
            inner.x,
            inner.bottom().saturating_sub(2),
            inner.width,
            inner.height.min(2),
        );
        paint_loop_metadata(&mut buffer, area, &metadata, style, false);
    }
    buffer
}

fn blit_dag_node(
    target: &mut Buffer,
    source: &Buffer,
    world_rect: DagWorldRect,
    transform: DagTransform,
) {
    blit_dag_layer::<false>(target, source, world_rect, transform);
}

fn blit_dag_layer<const SPARSE: bool>(
    target: &mut Buffer, source: &Buffer, world_rect: DagWorldRect, transform: DagTransform,
) {
    let source_width = u16::try_from(world_rect.width).unwrap_or(0);
    for local_y in 0..u16::try_from(world_rect.height).unwrap_or(0) {
        let mut local_x = 0;
        while local_x < source_width {
            if SPARSE && source[(local_x, local_y)].bg == Color::Reset && source[(local_x, local_y)].symbol() == " " {
                local_x += 1;
                continue;
            }
            let symbol_width = u16::try_from(source[(local_x, local_y)].symbol().width())
                .unwrap_or(u16::MAX)
                .max(1)
                .min(source_width - local_x);
            let (screen_x, screen_y) = transform.screen_point(
                world_rect.x.saturating_add(i32::from(local_x)),
                world_rect.y.saturating_add(i32::from(local_y)),
            );
            let glyph_right = screen_x.saturating_add(i32::from(symbol_width));
            if screen_y >= i32::from(transform.viewport.y)
                && screen_y < i32::from(transform.viewport.bottom())
                && screen_x >= i32::from(transform.viewport.x)
                && glyph_right <= i32::from(transform.viewport.right())
            {
                for offset in 0..symbol_width {
                    target[(
                        u16::try_from(screen_x + i32::from(offset)).unwrap_or(0),
                        u16::try_from(screen_y).unwrap_or(0),
                    )] = source[(local_x + offset, local_y)].clone();
                }
            }
            local_x = local_x.saturating_add(symbol_width);
        }
    }
}

/// Only the visible canonical slice of a dragged group is materialized. Its
/// graph transform retains the fractional grab offset across camera zooms.
struct DragGroup {
    owner: usize,
    buffer: Buffer,
    drawing: DagTransform,
    projection: super::graphics::GraphTransform,
}

impl DragGroup {
    fn new(
        node: DagNodePlacement, bounds: DagWorldRect, drag: &super::TaskDrag, viewport: Rect,
        scale: f64, scene: &mut super::graphics::Scene,
    ) -> Self {
        let axis = |root: i32, grab: f64, pointer: u16, start: u16, end: u16, lo: i32, hi: i32| {
            let offset = f64::from(pointer) - (grab + f64::from(root)) * scale;
            let first = lo.max(((f64::from(start) - offset) / scale).floor() as i32);
            let last = hi.min(((f64::from(end) - offset) / scale).ceil() as i32);
            (first, last.saturating_sub(first).clamp(0, i32::from(u16::MAX)) as u16,
             offset + f64::from(first) * scale - f64::from(start))
        };
        let (pan_x, width, offset_x) = axis(node.rect.x, drag.grab.0, drag.pointer.0,
            viewport.x, viewport.right(), bounds.x, bounds.right());
        let (pan_y, height, offset_y) = axis(node.rect.y, drag.grab.1, drag.pointer.1,
            viewport.y, viewport.bottom(), bounds.y, bounds.bottom());
        let clip = Rect::new(0, 0, width, height);
        let mut buffer = scene.take_graph_buffer();
        buffer.reset();
        buffer.resize(clip);
        scene.clip = clip;
        scene.overlay = true;
        scene.graph_grid = true;
        Self {
            owner: node.index, buffer,
            drawing: DagTransform { viewport: clip, pan_x, pan_y, offset_x: 0.0, offset_y: 0.0, scale: 1.0 },
            projection: super::graphics::GraphTransform { viewport, scale, offset_x, offset_y },
        }
    }

    fn local_rect(&self, root: DagWorldRect, local: Rect) -> Option<Rect> {
        let rect = self.drawing.clipped_rect(DagWorldRect {
            x: root.x + i32::from(local.x), y: root.y + i32::from(local.y),
            width: i32::from(local.width), height: i32::from(local.height),
        })?;
        (rect.width == local.width && rect.height == local.height).then_some(rect)
    }
}

fn attachment_surface<'a>(
    group: &'a mut Option<DragGroup>, owner: usize, ghost: &'a mut super::graphics::Scene,
    target: &'a mut Buffer, scene: &'a mut super::graphics::Scene, drawing: DagTransform,
) -> (&'a mut Buffer, &'a mut super::graphics::Scene, DagTransform) {
    if let Some(group) = group.as_mut().filter(|group| group.owner == owner) {
        (&mut group.buffer, ghost, group.drawing)
    } else {
        (target, scene, drawing)
    }
}

/// A visual-only scene: no task reference, hit target, or connector is copied.
fn set_kanban_ghost(
    scene: &mut super::graphics::Scene,
    mut buffer: Buffer,
    viewport: Rect,
    origin: (f64, f64),
) {
    scene.clip = buffer.area;
    scene.overlay = true;
    scene.opaque_background(&mut buffer);
    scene.set_graph(
        buffer,
        super::graphics::GraphTransform {
            viewport,
            scale: 1.0,
            offset_x: origin.0 - f64::from(viewport.x),
            offset_y: origin.1 - f64::from(viewport.y),
        },
    );
}

fn render_text_task_ghost(target: &mut Buffer, scene: &mut super::graphics::Scene) {
    if scene.enabled {
        return;
    }
    let Some(transform) = scene.graph_transform() else {
        return;
    };
    let buffer = scene.take_graph_buffer();
    let world = DagWorldRect {
        x: (f64::from(transform.viewport.x) + transform.offset_x).round() as i32,
        y: (f64::from(transform.viewport.y) + transform.offset_y).round() as i32,
        width: i32::from(buffer.area.width), height: i32::from(buffer.area.height),
    };
    let projection = DagTransform {
        viewport: transform.viewport, pan_x: 0, pan_y: 0,
        offset_x: -f64::from(transform.viewport.x), offset_y: -f64::from(transform.viewport.y), scale: 1.0,
    };
    if scene.graph_grid {
        blit_dag_layer::<true>(target, &buffer, world, projection);
    } else {
        blit_dag_node(target, &buffer, world, projection);
    }
    scene.set_graph(buffer, transform);
}

fn dag_visible_content(
    source: &Buffer,
    local_inner: Rect,
    world_rect: DagWorldRect,
    transform: DagTransform,
) -> Rect {
    let mut visible = None;
    for local_y in local_inner.y..local_inner.bottom() {
        let mut local_x = local_inner.x;
        while local_x < local_inner.right() {
            let symbol = source[(local_x, local_y)].symbol();
            let symbol_width = u16::try_from(symbol.width())
                .unwrap_or(u16::MAX)
                .max(1)
                .min(local_inner.right() - local_x);
            if !symbol.trim().is_empty() {
                if let Some(glyph) = transform.clipped_rect(DagWorldRect {
                    x: world_rect.x.saturating_add(i32::from(local_x)),
                    y: world_rect.y.saturating_add(i32::from(local_y)),
                    width: i32::from(symbol_width),
                    height: 1,
                }) {
                    visible = Some(visible.map_or(glyph, |rect: Rect| rect.union(glyph)));
                }
            }
            local_x = local_x.saturating_add(symbol_width);
        }
    }
    visible.unwrap_or_default()
}

#[derive(Clone, Copy)]
struct DisplayTask<'a> {
    task: &'a Task,
    index: Option<usize>,
    number: usize,
    opacity: f64,
}

/// Reconstruct visual slots only during deletion animation. Canonical tasks,
/// selection indices, routing dependencies and mutation targets stay unchanged.
struct DisplayTasks<'a> {
    tasks: &'a [Task],
    numbers: &'a [usize],
    project: Option<uuid::Uuid>,
    animated: Vec<DisplayTask<'a>>,
}

impl<'a> DisplayTasks<'a> {
    fn new(
        tasks: &'a [Task],
        ghosts: &'a [super::AfkDeletionGhost],
        project: Option<uuid::Uuid>,
        numbers: &'a [usize],
    ) -> Self {
        let mut animated = Vec::new();
        if ghosts
            .iter()
            .any(|ghost| Some(ghost.event.task.project_id) == project)
        {
            animated = tasks
                .iter()
                .enumerate()
                .map(|(index, task)| DisplayTask {
                    task,
                    index: Some(index),
                    number: numbers[index],
                    opacity: 1.0,
                })
                .collect();
            // Positions describe the list immediately before each deletion.
            for ghost in ghosts
                .iter()
                .rev()
                .filter(|ghost| Some(ghost.event.task.project_id) == project)
            {
                let elapsed = ghost.started.elapsed().as_millis();
                let opacity = 1.0 - elapsed.saturating_sub(800).min(800) as f64 / 800.0;
                animated.insert(
                    (ghost.event.position as usize).min(animated.len()),
                    DisplayTask {
                        task: &ghost.event.task,
                        index: None,
                        number: 0,
                        opacity,
                    },
                );
            }
        }
        Self { tasks, numbers, project, animated }
    }

    fn len(&self) -> usize {
        if self.animated.is_empty() {
            self.tasks.len()
        } else {
            self.animated.len()
        }
    }

    fn get(&self, index: usize) -> DisplayTask<'a> {
        if self.animated.is_empty() {
            DisplayTask {
                task: &self.tasks[index],
                index: Some(index),
                number: self.numbers[index],
                opacity: 1.0,
            }
        } else {
            self.animated[index]
        }
    }

    fn iter(&self) -> impl Iterator<Item = DisplayTask<'a>> {
        (0..self.len()).map(|index| self.get(index))
    }
}

fn deletion_color(opacity: f64) -> Color {
    let fade = |foreground: u8, background: u8| {
        (f64::from(background) + f64::from(foreground - background) * opacity) as u8
    };
    Color::Rgb(fade(220, 16), fade(190, 16), fade(235, 20))
}

/// Paint only visible canonical cells, even for very long checklist groups.
fn dag_paint_path(
    target: &mut Buffer,
    scene: &mut super::graphics::Scene,
    transform: DagTransform,
    points: &[(i32, i32)],
    color: Color,
    arrow: bool,
) {
    let left = transform.pan_x - transform.offset_x as i32;
    let top = transform.pan_y - transform.offset_y as i32;
    let right = left + i32::from(transform.viewport.width);
    let bottom = top + i32::from(transform.viewport.height);
    for (index, segment) in points.windows(2).enumerate() {
        let (a, b) = (segment[0], segment[1]);
        let horizontal = a.1 == b.1;
        if (horizontal && (a.1 < top || a.1 >= bottom))
            || (!horizontal && (a.0 < left || a.0 >= right))
        {
            continue;
        }
        let (start, end) = if horizontal {
            (a.0.min(b.0).max(left), a.0.max(b.0).min(right - 1))
        } else {
            (a.1.min(b.1).max(top), a.1.max(b.1).min(bottom - 1))
        };
        for offset in start..=end {
            let point = if horizontal {
                (offset, a.1)
            } else {
                (a.0, offset)
            };
            let symbol = if arrow && point == *points.last().unwrap() {
                if horizontal {
                    if b.0 > a.0 { "▶" } else { "◀" }
                } else if b.1 > a.1 {
                    "▼"
                } else {
                    "▲"
                }
            } else if point == b && index + 2 < points.len() {
                super::connection::elbow(a, b, points[index + 2])
            } else if point == a && index > 0 {
                continue;
            } else if (point == a && index == 0) || (point == b && index + 2 == points.len()) {
                // Canonical route vertices are cell centers. Full-cell endpoint
                // strokes create false branches at checklist joins.
                let other = if point == a { b } else { a };
                if horizontal {
                    if other.0 > point.0 { "╶" } else { "╴" }
                } else if other.1 > point.1 {
                    "╷"
                } else {
                    "╵"
                }
            } else if horizontal {
                "─"
            } else {
                "│"
            };
            let (x, y) = transform.screen_point(point.0, point.1);
            if transform.contains_screen_point(x, y) {
                scene.cell(x, y, symbol, color, false, super::graphics::Departure::None);
                let symbol = match (target[(x as u16, y as u16)].symbol(), symbol) {
                    ("╵", "╴") | ("╴", "╵") => "╯",
                    ("╵", "╶") | ("╶", "╵") => "╰",
                    ("╷", "╴") | ("╴", "╷") => "╮",
                    ("╷", "╶") | ("╶", "╷") => "╭",
                    ("╵", "╷") | ("╷", "╵") => "│",
                    _ => symbol,
                };
                target[(x as u16, y as u16)]
                    .set_symbol(symbol)
                    .set_style(normal().fg(color));
            }
        }
    }
}

fn todo_status_color(status: &str) -> Color {
    match status {
        "completed" => DAG_COMPLETE,
        "in progress" => DAG_LOOP,
        "blocked" => Color::Rgb(232, 146, 154),
        _ => DAG_NEUTRAL,
    }
}

fn graph_control_fill(selected: Option<ToolbarHover>, control: ToolbarHover) -> Color {
    if selected == Some(control) { super::menu::FOCUSED_FILL } else { DAG_CARD }
}

fn paint_dag_phase(target: &mut Buffer, rect: DagWorldRect, transform: DagTransform, color: Color, background: Color) {
    let Some(visible) = transform.clipped_rect(rect) else {
        return;
    };
    let screen = transform.screen_rect(rect);
    for y in visible.y..visible.bottom() {
        for x in visible.x..visible.right() {
            let left = i32::from(x) == screen.x;
            let right = i32::from(x) == screen.right() - 1;
            let top = i32::from(y) == screen.y;
            let bottom = i32::from(y) == screen.bottom() - 1;
            let symbol = match (left, right, top, bottom) {
                (true, _, true, _) => "╭",
                (_, true, true, _) => "╮",
                (true, _, _, true) => "╰",
                (_, true, _, true) => "╯",
                (_, _, true, _) | (_, _, _, true) if (i32::from(x) - screen.x) % 3 != 0 => "─",
                (true, _, _, _) | (_, true, _, _) if (i32::from(y) - screen.y) % 2 == 1 => "│",
                _ => " ",
            };
            target[(x, y)]
                .set_symbol(symbol)
                .set_style(normal().fg(color).bg(background));
        }
    }
}

fn paint_todo_card(
    target: &mut Buffer,
    placement: DagTodoPlacement,
    transform: DagTransform,
    phase: super::todos::ChecklistPhase<'_>,
    color: Color,
    background: Color,
    text_only: bool,
) {
    let rect = placement.rect;
    let phase_index = placement.phase;
    let item_index = placement.item;
    let Some(visible) = transform.clipped_rect(rect) else {
        return;
    };
    let (_, screen_top) = transform.screen_point(rect.x, rect.y);
    let local_first_row = (i32::from(visible.y) - screen_top).max(0);
    let first_row = local_first_row;
    let rows = i32::from(visible.height);
    // Materialize only the visible vertical slice, even for a maximum-size item.
    let mut buffer = Buffer::empty(Rect::new(0, 0, rect.width as u16, rows as u16));
    if item_index.is_none() {
        let label = todo_phase_heading(phase_index, phase);
        Paragraph::new(label)
            .wrap(Wrap { trim: false })
            .scroll((first_row as u16, 0))
            .style(normal().fg(color).bg(background))
            .render(buffer.area, &mut buffer);
        blit_dag_node(
            target,
            &buffer,
            DagWorldRect {
                y: rect.y + local_first_row,
                height: rows,
                ..rect
            },
            transform,
        );
        return;
    }
    buffer.set_style(buffer.area, normal().fg(DAG_NEUTRAL).bg(background));
    let mut source_row = 1;
    let mut paint = |text: &str, indent: u16, color: Color| {
        let width = rect.width as u16 - indent - 2;
        let paragraph = Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .style(normal().fg(color).bg(background));
        let height = paragraph.line_count(width).max(1) as i32;
        let start = source_row.max(first_row);
        let end = (source_row + height).min(first_row + rows);
        if end > start {
            paragraph.scroll(((start - source_row) as u16, 0)).render(
                Rect::new(
                    indent,
                    (start - first_row) as u16,
                    width,
                    (end - start) as u16,
                ),
                &mut buffer,
            );
        }
        source_row += height;
    };
    if let Some(index) = item_index {
        let item = phase.item(index);
        let marker = if item.status == "completed" {
            "☑"
        } else {
            "☐"
        };
        paint(
            &format!(
                "  {marker}  {} · {}",
                todo_item_number(phase_index, index),
                item.status
            ),
            2,
            todo_status_color(item.status),
        );
        paint(item.content, 5, DAG_NEUTRAL);
        if let Some(blocker) = item.blocker {
            paint("Blocker:", 5, RED);
            paint(blocker, 5, RED);
        }
    }
    for local_y in 0..rows {
        let y = first_row + local_y;
        for x in 0..rect.width {
            let symbol = if y == 0 || y == rect.height - 1 {
                if x == 0 {
                    if y == 0 { "╭" } else { "╰" }
                } else if x == rect.width - 1 {
                    if y == 0 { "╮" } else { "╯" }
                } else if x % 3 != 0 {
                    "─"
                } else {
                    " "
                }
            } else if (x == 0 || x == rect.width - 1) && y % 2 == 1 {
                "│"
            } else {
                continue;
            };
            buffer[(x as u16, local_y as u16)]
                .set_symbol(symbol)
                .set_style(normal().fg(color).bg(background));
        }
    }
    if text_only {
        paint_text_checkboxes(&mut buffer);
    }
    blit_dag_node(
        target,
        &buffer,
        DagWorldRect {
            y: rect.y + local_first_row,
            height: rows,
            ..rect
        },
        transform,
    );
}

fn paint_text_checkboxes(buffer: &mut Buffer) {
    let area = buffer.area;
    for y in area.y..area.bottom() {
        for x in area.x.saturating_add(1)..area.right().saturating_sub(1) {
            let completed = match buffer[(x, y)].symbol() {
                "☑" => true,
                "☐" => false,
                _ => continue,
            };
            buffer[(x - 1, y)].set_symbol("[").set_fg(DAG_NEUTRAL);
            buffer[(x, y)]
                .set_symbol(if completed { "✓" } else { " " })
                .set_fg(DAG_COMPLETE);
            buffer[(x + 1, y)].set_symbol("]").set_fg(DAG_NEUTRAL);
        }
    }
}

fn dag_loop_label(task: &Task) -> String {
    match task.task_config.as_ref() {
        Some(TaskConfig::AgenticLoop { end_condition, .. }) if !end_condition.trim().is_empty() => {
            format!("While: not ({end_condition})")
        }
        _ => "While: condition unavailable".to_owned(),
    }
}

fn paint_dag_loop(
    target: &mut Buffer,
    scene: &mut super::graphics::Scene,
    drawing: DagTransform,
    placement: &DagLoopPlacement,
    task: &Task,
    hovered: bool,
    background: Color,
    elapsed_ms: u128,
) {
    for points in &placement.routes {
        dag_paint_path(target, scene, drawing, points, DAG_EDGE, true);
    }
    let condition = placement.condition;
    if drawing.clipped_rect(condition).is_some() {
        let local = Rect::new(0, 0, condition.width as u16, condition.height as u16);
        let mut buffer = Buffer::empty(local);
        if scene.enabled {
            scene.graph_boxes.push(super::graphics::GraphBox {
                bounds: condition.graph_bounds(drawing),
                background,
                behind_edges: false,
            });
        }
        let block = rounded()
            .style(normal().bg(background))
            .border_style(normal().fg(DAG_LOOP).bg(background));
        let inner = block.inner(local);
        block.render(local, &mut buffer);
        let lines = dag_title_lines(
            &dag_loop_label(task),
            DAG_LOOP_TEXT_WIDTH,
            usize::from(inner.height.saturating_sub(2)),
        );
        let first_y = inner.y + inner.height.saturating_sub(lines.len() as u16) / 2;
        for (row, text) in lines.iter().enumerate() {
            let (prefix, expression) = if row == 0 {
                text.strip_prefix("While:")
                    .map_or(("", text.as_str()), |rest| ("While:", rest))
            } else {
                ("", text.as_str())
            };
            let mut line = if hovered {
                task_kind_hover_line(prefix, TaskKind::AgenticLoop, elapsed_ms)
            } else {
                Line::from(Span::styled(prefix, normal().fg(DAG_LOOP)))
            };
            if hovered {
                line.spans
                    .extend(standard_hover_line(expression, elapsed_ms).spans);
            } else {
                line.spans.push(Span::styled(expression, normal()));
            }
            Paragraph::new(line)
                .style(normal().bg(background))
                .alignment(Alignment::Center)
                .render(
                    Rect::new(inner.x + 1, first_y + row as u16, inner.width - 2, 1),
                    &mut buffer,
                );
        }
        blit_dag_node(target, &buffer, condition, drawing);
    }
    for (rect, label) in [
        (placement.true_badge, "True"),
        (placement.false_badge, "False"),
    ] {
        if drawing.clipped_rect(rect).is_none() {
            continue;
        }
        if scene.enabled {
            scene.graph_boxes.push(super::graphics::GraphBox {
                bounds: rect.graph_bounds(drawing),
                background,
                behind_edges: false,
            });
        }
        let local = Rect::new(0, 0, rect.width as u16, rect.height as u16);
        let mut buffer = Buffer::empty(local);
        let style = normal().fg(DAG_LOOP).bg(background);
        let line = if hovered {
            task_kind_hover_line(label, TaskKind::AgenticLoop, elapsed_ms)
        } else {
            Line::from(label)
        };
        Paragraph::new(line)
            .alignment(Alignment::Center)
            .style(style)
            .block(rounded().style(style).border_style(style))
            .render(local, &mut buffer);
        blit_dag_node(target, &buffer, rect, drawing);
    }
}

const BOARD_CONTROL_WIDTH: u16 = 13; // Borders + two-cell broom + gap + "Clean-up".

fn graph_control_rects(viewport: Rect) -> [Rect; 3] {
    let width = viewport.width.min(BOARD_CONTROL_WIDTH);
    // Keep full-height controls side by side when the graph is too short for
    // a vertical stack. Labels must never share a border's centerline.
    if viewport.height < 9 && viewport.width >= width * 3 {
        return std::array::from_fn(|index| Rect::new(
            viewport.right() - width * (3 - index as u16), viewport.y,
            width, if viewport.height >= 3 { 3 } else { viewport.height.min(1) }));
    }
    let height = if viewport.height >= 9 { 3 } else { 1 };
    std::array::from_fn(|index| {
        let y = viewport.y.saturating_add(index as u16 * height);
        Rect::new(
            viewport.right().saturating_sub(width + u16::from(viewport.width > width)),
            y, width, height.min(viewport.bottom().saturating_sub(y)),
        )
    })
}

fn kanban_cleanup_rect(column: Rect, play: Rect, cell: Option<super::graphics::Metrics>) -> Rect {
    let inner = rounded().inner(column);
    let width = inner.width.min(BOARD_CONTROL_WIDTH);
    let x = (play.x + play.width / 2).saturating_sub(width / 2)
        .clamp(inner.x, inner.right().saturating_sub(width));
    // Preserve the Play-aligned horizontal position. Match its inset as
    // closely as the row grid allows, without covering the task area on short terminals.
    let right = inner.right() - (x + width);
    let height = if inner.height >= 6 && column.width >= 7 { 3 } else { inner.height.min(1) };
    let bottom = cell.map_or(right, |cell| {
        ((i32::from(right) * cell.width + cell.height / 2) / cell.height) as u16
    });
    let bottom = bottom.min(inner.height.saturating_sub(height + 3));
    Rect::new(x, inner.bottom() - bottom - height, width, height)
}

fn extend_header_clip(scene: &mut super::graphics::Scene, rect: Rect) {
    let clip = scene.extend_clip(rect);
    scene.set_transform(super::graphics::GraphTransform {
        viewport: clip, scale: 1.0, offset_x: -f64::from(clip.x), offset_y: -f64::from(clip.y),
    });
}

fn draw_cleanup(frame: &mut Frame, app: &mut App, geometry: &mut Geometry, rect: Rect, elapsed_ms: u128) {
    if rect.is_empty() {
        return;
    }
    if !app.header_scene.enabled { frame.render_widget(Clear, rect); }
    let inner_width = rect.width.saturating_sub(2 * u16::from(rect.width >= 3 && rect.height >= 3));
    let label = match (app.header_scene.enabled, inner_width) {
        (true, 11..) => "Clean-up",
        (false, 11..) => "🧹 Clean-up",
        (true, 3..) => "",
        (_, 2..) => "🧹",
        _ => "U",
    };
    let available = app.cleanup_available();
    if app.dashboard_view == DashboardView::Kanban {
        let hovered = available && app.menu_hovered == Some(MenuHover::CleanCompleted);
        let icon = super::graphics::IconKind::Broom;
        let content = if hovered {
            standard_hover_line_at(label, elapsed_ms, if app.header_scene.enabled { 3 } else { 0 })
        } else {
            Line::from(label)
        };
        let scene = &mut app.kanban_control_scene;
        scene.extend_clip(rect);
        toolbar_button(
            frame, content, rect,
            normal().fg(if available { MUTED } else { PLACEHOLDER }),
            ButtonState::new(app.toolbar_selected == Some(ToolbarHover::Cleanup), app.pressed_button == Some(MenuHover::CleanCompleted)).style(available), 0,
            Some((scene, Some((icon, if available { Color::White } else { PLACEHOLDER })))),
        );
        if hovered && let Some(broom) = scene.icons.last_mut().filter(|i| i.kind == icon) {
            let columns = label.width() + 3;
            broom.gradient = Some([standard_hover_color(0, columns, elapsed_ms), standard_hover_color(1, columns, elapsed_ms)]);
        }
        geometry.hits.push(if rect.height == 3 {
            Hit::boxed(rect, Target::CleanCompleted)
        } else {
            Hit::plain(rect, Target::CleanCompleted)
        });
        return;
    }
    segmented_button(frame, &mut app.header_scene, elapsed_ms, geometry, Target::CleanCompleted, Segment {
        rect, label, icon: Some(super::graphics::IconKind::Broom),
        hovered: app.menu_hovered == Some(MenuHover::CleanCompleted),
        state: ButtonState::new(app.toolbar_selected == Some(ToolbarHover::Cleanup), app.pressed_button == Some(MenuHover::CleanCompleted)),
        available, rounded_left: true, rounded_right: true,
    });
}

fn prepare_dag_routing_world(
    geometry: &mut Geometry,
    previous: &mut Geometry,
    layout: &DagLayout,
    layout_stamp: Option<&std::sync::Arc<()>>,
    display: &DisplayTasks<'_>,
) {
    geometry.routing.agent_lanes = std::mem::take(&mut previous.routing.agent_lanes);
    geometry.routing.graph_dividers = std::mem::take(&mut previous.routing.graph_dividers);
    geometry.routing.anchors = std::mem::take(&mut previous.routing.anchors);

    // The layout key checks ordered task IDs, but not whether each slot is a
    // deletion ghost. Only reuse metadata when all slots are live in both frames.
    let reusable = layout_stamp
        .filter(|_| display.animated.is_empty() && geometry.routing.protected.is_empty());
    if let Some((previous_stamp, prefix)) = previous.dag_routing_stamp.take()
        && reusable.is_some_and(|stamp| std::sync::Arc::ptr_eq(stamp, &previous_stamp))
        && geometry.routing.anchors.len() == layout.nodes.len()
        && previous.routing.protected.len() >= prefix
    {
        geometry.routing.protected = std::mem::take(&mut previous.routing.protected);
        geometry.routing.protected.truncate(prefix);
        geometry.dag_routing_stamp = Some((previous_stamp, prefix));
        return;
    }

    geometry.routing.agent_lanes.clear();
    geometry.routing.agent_lanes.extend(layout.agent_lanes.iter().map(|lane| (lane.header_compact.clone(), lane.color)));
    geometry.routing.graph_dividers.clear();
    geometry.routing.graph_dividers.extend(layout.agent_lanes.iter().skip(1).map(|lane| {
        if layout.horizontal { lane.rect.y } else { lane.rect.x }
    }));
    let mut anchor_count = 0;
    let mut id_buffer = uuid::Uuid::encode_buffer();
    for placement in &layout.nodes {
        let entry = display.get(placement.index);
        if entry.index.is_none() {
            continue;
        }
        let rect = super::connection::WorldRect::new(
            placement.rect.x,
            placement.rect.y,
            placement.rect.width,
            placement.rect.height,
        );
        if let Some(anchor) = geometry.routing.anchors.get_mut(anchor_count) {
            let id: &str = entry.task.id.hyphenated().encode_lower(&mut id_buffer);
            if anchor.reference["kind"] != "task" || anchor.reference["task_id"] != id {
                anchor.reference = super::connection::task_ref(entry.task.id);
            }
            anchor.rect = rect;
            anchor.column = placement.column;
        } else {
            geometry.routing.anchors.push(super::connection::Anchor {
                reference: super::connection::task_ref(entry.task.id),
                rect,
                column: placement.column,
            });
        }
        anchor_count += 1;
    }
    geometry.routing.anchors.truncate(anchor_count);
    geometry
        .routing
        .protected
        .extend(layout.children.iter().map(|child| {
            super::connection::WorldRect::new(
                child.rect.x,
                child.rect.y,
                child.rect.width,
                child.rect.height,
            )
        }));
    geometry
        .routing
        .protected
        .extend(layout.phases.iter().map(|phase| {
            super::connection::WorldRect::new(
                phase.rect.x,
                phase.rect.y,
                phase.rect.width,
                phase.rect.height,
            )
        }));
    geometry.routing.protected.extend(
        layout
            .todo_routes
            .iter()
            .filter(|route| display.get(route.owner).index.is_some())
            .flat_map(DagTodoRoute::obstacles),
    );
    for condition in &layout.loops {
        for rect in [
            condition.condition,
            condition.true_badge,
            condition.false_badge,
        ] {
            geometry
                .routing
                .protected
                .push(super::connection::WorldRect::new(
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                ));
        }
        // A protected return shaft encloses the owner's right port. Like FIFO
        // links, protect the tips while allowing authored routes to cross shafts.
        for points in condition.routes.iter().take(4) {
            if let Some(&(x, y)) = points.last() {
                geometry
                    .routing
                    .protected
                    .push(super::connection::WorldRect::new(x, y, 1, 1));
            }
        }
    }
    geometry.dag_routing_stamp = reusable.map(|stamp| (stamp.clone(), geometry.routing.protected.len()));
}

fn render_dag(
    frame: &mut Frame,
    app: &mut App,
    geometry: &mut Geometry,
    area: Rect,
    elapsed_ms: u128,
) {
    app.task_numbers();
    geometry.dag = area;
    app.connections.scene.graph_grid = true;
    let viewport = dag_viewport(area);
    app.connections.scene.clip = viewport;
    let pixel_graph = app.connections.scene.enabled;
    app.dag_zoom = if pixel_graph {
        app.dag_zoom.min(DAG_ZOOM_LEVELS - 1)
    } else {
        if matches!(app.dag_camera_request, DagCameraRequest::ZoomAt { .. }) {
            app.dag_camera_request = DagCameraRequest::None;
        }
        DAG_DEFAULT_ZOOM
    };
    let scale = dag_scale(app.dag_zoom);
    let degree = app.connections.task_max_degree();
    let mut cache = std::mem::take(&mut app.task_graph);
    cache.horizontal = app.dag_horizontal;
    {
        let display = DisplayTasks::new(&app.tasks, &app.afk_deletions, app.project_id, app.task_numbers.get().unwrap());
        cache.prepare(
            &display,
            &app.native_todos,
            degree,
            &kanban_agent_choices(app),
            app.project_id.and_then(|id| app.graph_lanes.orders.get(&id)).map_or(&[], Vec::as_slice),
        );
    }
    let layout = &cache.layout;
    apply_dag_camera(app, &layout, viewport);
    let display = DisplayTasks::new(&app.tasks, &app.afk_deletions, app.project_id, app.task_numbers.get().unwrap());
    let bounds = dag_pan_bounds(&layout, viewport, scale);
    geometry.dag_columns = layout.columns;
    geometry.dag_visible_start = 0;
    geometry.dag_visible_end = app.tasks.len();
    geometry.dag_min_pan_x = bounds.min_x;
    geometry.dag_min_pan_y = bounds.min_y;
    geometry.dag_max_pan_x = bounds.max_x;
    geometry.dag_max_pan_y = bounds.max_y;
    geometry.dag_panning = app.dag_drag.is_some_and(|drag| drag.panning);
    let transform = DagTransform::new(viewport, &layout, app.dag_pan_x, app.dag_pan_y, scale);
    geometry.dag_projection = Some(transform);
    // Only rasterize the canonical cells intersecting the physical viewport.
    // Integer source origin plus fractional translation avoids per-component snapping.
    let source_x = ((f64::from(app.dag_pan_x) - transform.offset_x) / scale).floor() as i32 - 1;
    let source_y = ((f64::from(app.dag_pan_y) - transform.offset_y) / scale).floor() as i32 - 1;
    let source_area = Rect::new(
        0,
        0,
        ((f64::from(viewport.width) / scale).ceil() as u16).saturating_add(2),
        ((f64::from(viewport.height) / scale).ceil() as u16).saturating_add(2),
    );
    let drawing = if pixel_graph {
        DagTransform {
            viewport: source_area,
            pan_x: source_x,
            pan_y: source_y,
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 1.0,
        }
    } else {
        transform
    };
    let raster_transform = super::graphics::GraphTransform {
        viewport,
        scale,
        offset_x: transform.offset_x + f64::from(source_x) * scale - f64::from(app.dag_pan_x),
        offset_y: transform.offset_y + f64::from(source_y) * scale - f64::from(app.dag_pan_y),
    };
    let (offset_x, offset_y) = drawing.screen_point(0, 0);
    geometry.routing.viewport = super::connection::RouteViewport {
        area: drawing.viewport,
        offset_x,
        offset_y,
    };
    let route_margin = super::connection::ROUTE_ROW_GUTTER;
    geometry.routing.ordinary_graph = true;
    geometry.routing.graph_rows = layout.horizontal;
    geometry.routing.bounds = super::connection::WorldRect::new(
        layout.content_left - route_margin - 1,
        -route_margin,
        layout.content_right - layout.content_left + route_margin * 2 + 3,
        layout.world_height + route_margin * 2,
    );
    prepare_dag_routing_world(geometry, &mut app.geometry, layout, cache.layout_stamp.as_ref(), &display);
    if !pixel_graph {
        frame.render_widget(
            rounded().border_style(normal().fg(Color::Rgb(83, 76, 96))),
            area,
        );
    }
    let [zoom_rect, direction_rect, cleanup_rect] = graph_control_rects(viewport);
    let percentage = (scale * 100.0).round() as u16;
    let mut raster = app.connections.scene.take_graph_buffer();
    let target = if pixel_graph {
        // Scene reset normally leaves zero live cells. Clear any survivors
        // before resizing; Buffer::resize already initializes new cells.
        raster.reset();
        raster.resize(source_area);
        &mut raster
    } else {
        frame.buffer_mut()
    };
    app.connections.scene.clip = drawing.viewport;
    if !pixel_graph {
        for y in (viewport.y..viewport.bottom()).step_by(2) {
            for x in (viewport.x..viewport.right()).step_by(4) {
                target[(x, y)]
                    .set_symbol("·")
                    .set_fg(Color::Rgb(62, 55, 73));
            }
        }
    }
    if layout.nodes.is_empty() {
        Paragraph::new("No tasks")
            .style(normal().fg(DAG_NEUTRAL))
            .render(drawing.viewport, target);
    }
    for (index, lane) in layout.agent_lanes.iter().enumerate() {
        let start = (index > 0).then(|| {
            if layout.horizontal {
                drawing.screen_point(0, lane.rect.y).1
            } else {
                drawing.screen_point(lane.rect.x, 0).0
            }
        });
        let end = (index + 1 < layout.agent_lanes.len()).then(|| {
            if layout.horizontal {
                drawing.screen_point(0, lane.rect.bottom()).1
            } else {
                drawing.screen_point(lane.rect.right(), 0).0
            }
        });
        if pixel_graph {
            app.connections
                .scene
                .graph_lanes
                .push(super::graphics::GraphLane {
                    start,
                    end,
                    horizontal: layout.horizontal,
                    color: lane.color,
                });
        } else {
            let (low, high) = if layout.horizontal {
                (i32::from(viewport.y), i32::from(viewport.bottom()))
            } else {
                (i32::from(viewport.x), i32::from(viewport.right()))
            };
            let begin = start.unwrap_or(low).max(low);
            let finish = end.unwrap_or(high).min(high);
            if begin >= finish {
                continue;
            }
            let tint = match lane.color {
                Color::Rgb(r, g, b) => Color::Rgb(12 + r / 16, 10 + g / 16, 18 + b / 16),
                _ => DAG_CARD,
            };
            let strip = if layout.horizontal {
                Rect::new(
                    viewport.x,
                    begin as u16,
                    viewport.width,
                    (finish - begin) as u16,
                )
            } else {
                Rect::new(
                    begin as u16,
                    viewport.y,
                    (finish - begin) as u16,
                    viewport.height,
                )
            };
            for y in strip.y..strip.bottom() {
                for x in strip.x..strip.right() {
                    target[(x, y)].set_bg(tint);
                    if start
                        == Some(if layout.horizontal {
                            i32::from(y)
                        } else {
                            i32::from(x)
                        })
                    {
                        target[(x, y)]
                            .set_symbol(if layout.horizontal { "─" } else { "│" })
                            .set_fg(Color::Rgb(83, 67, 100));
                    }
                }
            }
        }
    }
    let mut ghost = app.task_drag.as_ref().filter(|drag| drag.moved).and_then(|drag| {
        let node = layout.nodes.iter().find(|node| display.get(node.index).task.id == drag.source)?;
        Some(DragGroup::new(*node, layout.group_bounds[node.index], drag, viewport, scale, &mut app.task_drag_scene))
    });
    for phase in &layout.phases {
        let entry = display.get(phase.owner);
        let Some(task_index) = entry.index else { continue };
        if let Some(rect) = transform.clipped_rect(phase.rect) {
            geometry.hits.push(Hit::plain(rect, Target::TodoChild { task: task_index, phase: phase.phase, item: None }));
        }
        let color = task_owner_accent(app, entry.task);
        let background = graph_control_fill(app.toolbar_selected, ToolbarHover::Todo(entry.task.id, phase.phase, None));
        let (target, scene, drawing) = attachment_surface(&mut ghost, phase.owner, &mut app.task_drag_scene,
            target, &mut app.connections.scene, drawing);
        if pixel_graph && drawing.clipped_rect(phase.rect).is_some() {
            scene.graph_boxes
                .push(super::graphics::GraphBox {
                    bounds: phase.rect.graph_bounds(drawing),
                    background,
                    behind_edges: true,
                });
        }
        paint_dag_phase(
            target,
            phase.rect,
            drawing,
            color,
            background,
        );
    }
    for route in &layout.todo_routes {
        if display.get(route.owner).index.is_some() {
            let (target, scene, drawing) = attachment_surface(&mut ghost, route.owner, &mut app.task_drag_scene,
                target, &mut app.connections.scene, drawing);
            dag_paint_path(
                target,
                scene,
                drawing,
                &route.points,
                DAG_EDGE,
                route.arrow,
            );
        }
    }
    for condition in &layout.loops {
        let entry = display.get(condition.owner);
        let Some(task_index) = entry.index else {
            continue;
        };
        let background = graph_control_fill(app.toolbar_selected, ToolbarHover::Condition(entry.task.id));
        let (target, scene, drawing) = attachment_surface(&mut ghost, condition.owner, &mut app.task_drag_scene,
            target, &mut app.connections.scene, drawing);
        paint_dag_loop(
            target,
            scene,
            drawing,
            condition,
            entry.task,
            app.hovered_task_id == Some(entry.task.id),
            background,
            elapsed_ms,
        );
        for rect in [
            condition.condition,
            condition.true_badge,
            condition.false_badge,
        ] {
            if let Some(clipped) = transform.clipped_rect(rect) {
                geometry
                    .hits
                    .push(Hit::plain(clipped, Target::DagCondition(task_index)));
            }
        }
    }
    for child in &layout.children {
        let entry = display.get(child.owner);
        let Some(task_index) = entry.index else {
            continue;
        };
        if let Some(clipped) = transform.clipped_rect(child.rect) {
            geometry.hits.push(Hit::plain(clipped, Target::TodoChild {
                task: task_index, phase: child.phase, item: child.item,
            }));
        }
        let projection = ghost.as_ref().filter(|group| group.owner == child.owner).map_or(drawing, |group| group.drawing);
        if projection.clipped_rect(child.rect).is_some() {
            let color = task_owner_accent(app, entry.task);
            let background = graph_control_fill(app.toolbar_selected, ToolbarHover::Todo(entry.task.id, child.phase, child.item));
            let (target, scene, drawing) = attachment_surface(&mut ghost, child.owner, &mut app.task_drag_scene,
                target, &mut app.connections.scene, drawing);
            if pixel_graph && child.item.is_some() {
                scene.graph_boxes
                    .push(super::graphics::GraphBox {
                        bounds: child.rect.graph_bounds(drawing),
                        background,
                        behind_edges: false,
                    });
            }
            let checklist = app.native_todos.checklist(entry.task).unwrap();
            paint_todo_card(
                target,
                *child,
                drawing,
                checklist.phase(child.phase),
                color,
                background,
                !pixel_graph,
            );
        }
    }

    for placement in &layout.nodes {
        let entry = display.get(placement.index);
        let task = entry.task;
        let drag = app
            .task_drag
            .as_ref()
            .filter(|drag| drag.moved && drag.source == task.id);
        let clipped = transform.clipped_rect(placement.rect);
        if clipped.is_none() && drag.is_none() {
            continue;
        }
        let Some(task_index) = entry.index else {
            let rect = Rect::new(
                0,
                0,
                placement.rect.width as u16,
                placement.rect.height as u16,
            );
            let mut node = Buffer::empty(rect);
            let border = rounded().border_style(normal().fg(deletion_color(entry.opacity)));
            let inner = border.inner(rect);
            border.render(rect, &mut node);
            Paragraph::new(task_card_text(task))
                .wrap(Wrap { trim: false })
                .style(normal().fg(deletion_color(entry.opacity)))
                .render(inner, &mut node);
            blit_dag_node(target, &node, placement.rect, drawing);
            continue;
        };
        let selected = !app.selection_hidden
            && app.connections.selected.is_none()
            && task_index == app.dag_selected;
        let hovered = app.hovered_task_id == Some(task.id);
        let checklist = app.native_todos.checklist(task);
        let checklist_root = checklist.is_some();
        let checklist_expanded = checklist
            .filter(|checklist| checklist_has_phases(*checklist))
            .map(|_| app.native_todos.expanded(task));
        let color = if task.task_kind == TaskKind::Standard {
            task_owner_accent(app, task)
        } else {
            dag_task_color(task)
        };
        let mut node = dag_node_buffer(
            task,
            color,
            entry.number - 1,
            selected,
            hovered,
            DagMetrics {
                node_width: placement.rect.width,
                node_height: placement.rect.height,
                ..task_dag_metrics(degree)
            },
            elapsed_ms,
            checklist_root,
            checklist_expanded,
        );
        let loop_timer = pixel_graph
            .then(|| dag_loop_timer(task, &mut node))
            .flatten();
        let disclosure = checklist_expanded.map(|expanded| {
            let inner = rounded().inner(node.area);
            let y = (inner.y..inner.bottom())
                .find(|&y| node[(inner.x, y)].symbol() == checklist_chevron(expanded))
                .unwrap_or(inner.y);
            let hovered = matches!(app.menu_hovered, Some(MenuHover::Checklist(index)) if index == task_index);
            let focused = app.toolbar_selected == Some(ToolbarHover::Checklist(task.id));
            let color = if focused { button_border(true) } else if hovered && task.task_kind == TaskKind::Standard {
                owner_accent_stop(color, STANDARD_HOVER_PALETTE.len() - 1)
            } else {
                color
            };
            let source = paint_checklist_chevron(
                &mut node,
                Rect::new(inner.x, y, inner.width, 1),
                expanded,
                color,
                hovered,
            );
            if focused { node[(source.x, source.y)].set_bg(super::menu::FOCUSED_FILL); }
            if pixel_graph {
                node[(source.x, source.y)].set_symbol(" ");
            }
            super::graphics::GraphDisclosure { source, expanded, color }
        });
        if !pixel_graph {
            paint_text_checkboxes(&mut node);
        }
        if let Some(clipped) = clipped {
            if pixel_graph {
                app.connections
                    .scene
                    .graph_boxes
                    .push(super::graphics::GraphBox {
                        bounds: placement.rect.graph_bounds(drawing),
                        background: DAG_CARD,
                        behind_edges: false,
                    });
            }
            blit_dag_node(target, &node, placement.rect, drawing);
            if let Some(mut icon) = loop_timer.clone() {
                let (x, y) = drawing.screen_point(
                    placement.rect.x + i32::from(icon.rect.x),
                    placement.rect.y + i32::from(icon.rect.y),
                );
                if x >= i32::from(drawing.viewport.x)
                    && y >= i32::from(drawing.viewport.y)
                    && x + i32::from(icon.rect.width) <= i32::from(drawing.viewport.right())
                    && y < i32::from(drawing.viewport.bottom())
                {
                    icon.rect.x = x as u16;
                    icon.rect.y = y as u16;
                    app.connections.scene.icons.push(icon);
                }
            }
            let local_inner = rounded().inner(Rect::new(
                0,
                0,
                u16::try_from(placement.rect.width).unwrap_or(0),
                u16::try_from(placement.rect.height).unwrap_or(0),
            ));
            let content = dag_visible_content(&node, local_inner, placement.rect, transform);
            geometry.hits.push(Hit {
                rect: clipped,
                content,
                target: Target::DagTask(task_index),
            });
            if let Some(disclosure) = disclosure {
                let world = DagWorldRect {
                    x: placement.rect.x + i32::from(disclosure.source.x),
                    y: placement.rect.y + i32::from(disclosure.source.y),
                    width: 1,
                    height: 1,
                };
                let control = if pixel_graph {
                    drawing.clipped_rect(world).map(|source| {
                        let disclosure = super::graphics::GraphDisclosure {
                            source,
                            ..disclosure
                        };
                        let hit = disclosure.hit_rect(raster_transform);
                        app.connections.scene.graph_disclosures.push(disclosure);
                        hit
                    })
                } else {
                    transform.clipped_rect(world)
                };
                if let Some(control) = control.filter(|rect| !rect.is_empty()) {
                    geometry
                        .hits
                        .push(Hit::plain(control, Target::ChecklistToggle(task_index)));
                }
            }
            if drag.is_some() {
                if pixel_graph {
                    app.connections.scene.faded_node = drawing.clipped_rect(placement.rect);
                } else {
                    app.connections.scene.fade_cells(target, clipped);
                }
            }
        }
        if let Some(group) = ghost.as_mut().filter(|group| group.owner == placement.index)
            && group.drawing.clipped_rect(placement.rect).is_some()
        {
            blit_dag_node(&mut group.buffer, &node, placement.rect, group.drawing);
            if let Some(mut icon) = loop_timer
                && let Some(rect) = group.local_rect(placement.rect, icon.rect)
            {
                icon.rect = rect;
                app.task_drag_scene.icons.push(icon);
            }
            if pixel_graph && let Some(mut disclosure) = disclosure
                && let Some(rect) = group.local_rect(placement.rect, disclosure.source)
            {
                disclosure.source = rect;
                app.task_drag_scene.graph_disclosures.push(disclosure);
            }
            app.task_drag_scene.graph_boxes.push(super::graphics::GraphBox {
                bounds: placement.rect.graph_bounds(group.drawing), background: DAG_CARD, behind_edges: false,
            });
        }
    }
    for &(from, to) in &layout.sequence {
        let pair = [layout.nodes[from], layout.nodes[to]];
        let Some(destination_index) = display.get(pair[1].index).index else {
            continue;
        };
        if display.get(pair[0].index).index.is_none() {
            continue;
        }
        let destination = &app.tasks[destination_index];
        if destination.trigger_mode == herdr_trackr::types::TaskTriggerMode::ConnectionOnly {
            continue;
        }
        let managed_pair = display.get(pair[0].index).task.native_source.is_none()
            && destination.native_source.is_none();
        let continuation = dag_task_continuation(&layout, pair[0], pair[1]);
        for (index, cell) in iter_dag_route_cells(&continuation.points).enumerate() {
            if matches!(cell.symbol, "▼" | "▶" | "◀") {
                geometry
                    .routing
                    .protected
                    .push(super::connection::WorldRect::new(cell.x, cell.y, 1, 1));
            }
            if managed_pair
                && let Some(rect) = transform.clipped_rect(DagWorldRect {
                    x: cell.x,
                    y: cell.y,
                    width: 1,
                    height: 1,
                })
            {
                geometry.fifo_drop_hits.push((rect, destination_index));
            }
            let (screen_x, screen_y) = drawing.screen_point(cell.x, cell.y);
            let color = DAG_EDGE;
            app.connections.scene.cell(
                screen_x,
                screen_y,
                cell.symbol,
                color,
                true,
                if index == 0 {
                    if layout.horizontal
                        && continuation
                            .points
                            .first()
                            .zip(continuation.points.get(1))
                            .is_some_and(|(a, b)| a.1 == b.1)
                    {
                        super::graphics::Departure::Right
                    } else {
                        super::graphics::Departure::Down
                    }
                } else {
                    super::graphics::Departure::None
                },
            );
            if !drawing.contains_screen_point(screen_x, screen_y) {
                continue;
            }
            let target = &mut target[(
                u16::try_from(screen_x).unwrap_or(0),
                u16::try_from(screen_y).unwrap_or(0),
            )];
            target.set_symbol(cell.symbol);
            target.set_style(normal().fg(color));
        }
    }
    app.connections.draw_projected_arrows(
        target, &geometry.routing, true, elapsed_ms, pixel_graph.then_some(raster_transform),
    );
    if let Some(mut group) = ghost {
        app.task_drag_scene.clear_glyphs(&mut group.buffer);
        app.task_drag_scene.set_graph(group.buffer, group.projection);
        render_text_task_ghost(target, &mut app.task_drag_scene);
    }
    // Identity is viewport chrome, never an obstacle or a second moving label.
    // The same projected lane boundaries partition both the strip and its band.
    app.dag_labels_scene.reset(pixel_graph);
    app.dag_labels_scene.clip = if pixel_graph { area } else { viewport };
    app.dag_labels_scene.graph_frame = pixel_graph.then_some(area);
    app.dag_labels_scene.overlay = true;
    let mut dragged = None;
    for (index, lane) in layout.agent_lanes.iter().enumerate() {
        let mut header = lane.header(
            transform,
            layout.horizontal,
            index == 0,
            index + 1 == layout.agent_lanes.len(),
        );
        let mut hit = header.hit_rect();
        if hit.is_empty() {
            continue;
        }
        if pixel_graph {
            // Raster headers also paint the inner halves of the frame's border
            // cells. Those visible strips belong to the same click target.
            let (left, top, right, bottom) = header.bounds();
            let viewport = header.viewport;
            let x = if left == f64::from(viewport.x) { area.x } else { hit.x };
            let y = if top == f64::from(viewport.y) { area.y } else { hit.y };
            let right = if right == f64::from(viewport.right()) { area.right() } else { hit.right() };
            let bottom = if bottom == f64::from(viewport.bottom()) { area.bottom() } else { hit.bottom() };
            hit = Rect::new(x, y, right - x, bottom - y);
        }
        geometry.dag_headings.push((hit, lane.agent.clone()));
        if lane.agent != super::KanbanAgent::Unassigned
            && let Some(owner) = app.lane_owner(&lane.agent) {
            geometry.dag_context_headers.push((hit, owner));
        }
        if app.graph_lanes.selected(&lane.agent) {
            let displacement = app.graph_lanes.displacement();
            header.selected_offset = Some(displacement.unwrap_or_default());
            if displacement.is_some() {
                dragged = Some(header);
                continue;
            }
        }
        if pixel_graph {
            app.dag_labels_scene.graph_lane_headers.push(header);
        } else {
            paint_dag_lane_header(target, &header);
        }
    }
    if let Some(header) = dragged {
        if pixel_graph {
            app.dag_labels_scene.graph_lane_headers.push(header);
        } else {
            paint_dag_lane_header(target, &header);
        }
    }
    if pixel_graph {
        app.connections.scene.clear_glyphs(target);
        app.connections.transform_arrow_hits(raster_transform);
        app.connections.scene.set_graph(raster, raster_transform);
        app.connections.scene.graph_frame = Some(area);
    }
    extend_header_clip(&mut app.header_scene, zoom_rect.union(direction_rect).union(cleanup_rect));
    if !app.header_scene.enabled {
        frame.render_widget(Clear, zoom_rect);
        frame.render_widget(Clear, direction_rect);
    }
    let zoom_label = if app.header_scene.enabled {
        format!("{percentage}%")
    } else {
        format!("⌕ {percentage}%")
    };
    segmented_button(
        frame,
        &mut app.header_scene,
        elapsed_ms,
        geometry,
        Target::DagZoom,
        Segment {
            rect: zoom_rect,
            label: &zoom_label,
            icon: Some(super::graphics::IconKind::Search),
            hovered: false,
            state: ButtonState::Idle,
            available: true,
            rounded_left: true,
            rounded_right: true,
        },
    );
    let direction_label = if app.header_scene.enabled {
        "Rotate"
    } else if app.dag_horizontal {
        "↷ Rotate"
    } else {
        "↶ Rotate"
    };
    segmented_button(
        frame,
        &mut app.header_scene,
        elapsed_ms,
        geometry,
        Target::DagDirection,
        Segment {
            rect: direction_rect,
            label: direction_label,
            icon: Some(if app.dag_horizontal {
                super::graphics::IconKind::RotateClockwise
            } else {
                super::graphics::IconKind::RotateCounterclockwise
            }),
            hovered: app.menu_hovered == Some(MenuHover::DagDirection),
            state: ButtonState::new(app.toolbar_selected == Some(ToolbarHover::Rotate), app.pressed_button == Some(MenuHover::DagDirection)),
            available: !app.connections.picking,
            rounded_left: true,
            rounded_right: true,
        },
    );
    draw_cleanup(frame, app, geometry, cleanup_rect, elapsed_ms);
    app.task_graph = cache;
}

fn kanban_parent_text(
    marker: &str,
    number: usize,
    title: &str,
    text_width: u16,
) -> (String, String) {
    let full = format!("{marker} {number}. ");
    let compact_spacing = format!("{marker}{number}. ");
    let compact_punctuation = format!("{marker}{number}.");
    let minimal = format!("{marker}{number}");
    let text_width = usize::from(text_width);
    let content_width = if minimal.width().saturating_add(2) <= text_width {
        text_width - 2
    } else {
        text_width
    };
    let mut prefix = [
        full.as_str(),
        compact_spacing.as_str(),
        compact_punctuation.as_str(),
        minimal.as_str(),
    ]
    .into_iter()
    .find(|candidate| candidate.width() <= content_width)
    .map_or_else(|| clipped_text(&minimal, content_width), ToOwned::to_owned);
    let title = clipped_text(title, content_width.saturating_sub(prefix.width()));
    if title.is_empty() && prefix.ends_with(". ") {
        prefix.pop();
    }
    (prefix, title)
}

pub(super) fn inspector_details(
    app: &App,
    task: &herdr_trackr::types::Task,
    elapsed_ms: u128,
) -> Vec<Line<'static>> {
    let description = task.description.as_deref();
    let mut workspace_line = vec![Span::styled("Workspace: ", normal().fg(MUTED))];
    if let Some(space_name) = task.space_name.as_deref() {
        workspace_line.extend(user_text_line(space_name, normal(), elapsed_ms).spans);
    } else {
        workspace_line.push(Span::raw(
            task.space_id
                .clone()
                .unwrap_or_else(|| "Not selected".into()),
        ));
    }
    workspace_line.push(Span::styled(
        format!("  ·  {}", task.execution_state.as_str()),
        normal().fg(MUTED),
    ));
    let mut lines = vec![
        Line::from("Description"),
        Line::from(vec![
            Span::styled(
                if matches!(task.task_config, Some(TaskConfig::TodoList { .. } | TaskConfig::Subagents { .. })) {
                    "Owning OMP model: "
                } else {
                    "Model: "
                },
                normal().fg(MUTED),
            ),
            Span::raw(task.model.clone().unwrap_or_else(|| "Not selected".into())),
        ]),
        Line::from(workspace_line),
    ];
    lines.push(Line::from(format!("Images: {}", task.images.len())));
    for (index, image) in task.images.iter().enumerate() {
        lines.push(Line::from(format!(
            "  Image {} · {}",
            index + 1,
            image.mime_type
        )));
    }
    if let Some(agent) = app.task_display_agent(task) {
        lines.push(Line::from(vec![
            Span::styled("Named owner: ", normal().fg(MUTED)),
            Span::styled(
                agent.name.clone(),
                normal().fg(super::roster::color(&agent.color).unwrap_or(CYAN)),
            ),
        ]));
        lines.push(Line::from(if agent.paused {
            "Agent paused · No new work. Active turns pause between model or tool calls."
        } else {
            "Agent permitted · Work still requires project Play and available quota."
        }));
        lines.push(Line::from(format!("Roster ID: {}", agent.id)));
    } else if let Some(id) = task.agent_id.or_else(|| task.assigned_agent.as_ref().map(|agent| agent.id)) {
        let name = task.assigned_agent.as_ref().map_or("Unavailable agent", |agent| agent.name.as_str());
        lines.push(Line::from(format!("Recorded owner: {name} · {id}")));
    }
    if let Some(binding) = &task.agent_binding {
        lines.push(Line::from(vec![
            Span::styled("Agent: ", normal().fg(MUTED)),
            Span::raw(binding.name.clone()),
        ]));
        lines.push(Line::from(format!(
            "Agent ID: {} · Tab: {}",
            binding.agent_id, binding.tab_id
        )));
    }
    let description_lines = description
        .unwrap_or("No description.")
        .lines()
        .map(|text| user_text_line(text, normal(), elapsed_ms));
    lines.splice(1..1, description_lines);
    if let Some(details) = super::inspector::native_details(task) {
        lines.extend(
            details
                .lines()
                .map(|line| user_text_line(line, normal(), elapsed_ms)),
        );
    }
    lines.push(Line::from(vec![
        Span::styled("Type: ", normal().fg(MUTED)),
        Span::raw(task.task_kind.label()),
    ]));
    match task.task_config.as_ref() {
        Some(TaskConfig::AgenticLoop {
            loop_pattern,
            end_condition,
            time_limit_minutes,
            max_iterations,
            poll_interval_seconds,
            verification_command,
            verification_timeout_seconds,
            fallback_agent,
            fallback_model,
            escalate_after_iterations,
        }) => {
            lines.push(Line::from(vec![
                Span::styled("Pattern: ", normal().fg(MUTED)),
                Span::raw(loop_pattern.label()),
            ]));
            let mut end_condition_line = vec![Span::styled("End condition: ", normal().fg(MUTED))];
            end_condition_line.extend(user_text_line(end_condition, normal(), elapsed_ms).spans);
            lines.push(Line::from(end_condition_line));
            lines.push(Line::from(vec![
                Span::styled("Limits: ", normal().fg(MUTED)),
                Span::raw(format!(
                    "{time_limit_minutes} minutes or {max_iterations} iterations"
                )),
            ]));
            if let Some(seconds) = poll_interval_seconds {
                lines.push(Line::from(vec![
                    Span::styled("Poll interval: ", normal().fg(MUTED)),
                    Span::raw(format!("{seconds} seconds")),
                ]));
            }
            if let (Some(command), Some(seconds)) =
                (verification_command, verification_timeout_seconds)
            {
                lines.push(Line::from(vec![
                    Span::styled("Verifier timeout: ", normal().fg(MUTED)),
                    Span::raw(format!("{seconds} seconds")),
                ]));
                lines.push(Line::from(Span::styled(
                    "Verification command:",
                    normal().fg(MUTED),
                )));
                lines.extend(
                    command
                        .lines()
                        .map(|line| user_text_line(line, normal(), elapsed_ms)),
                );
            }
            if let (Some(agent), Some(model), Some(threshold)) =
                (fallback_agent, fallback_model, escalate_after_iterations)
            {
                lines.push(Line::from(vec![
                    Span::styled("Fallback: ", normal().fg(MUTED)),
                    Span::raw(format!("{} · {model}", agent.label())),
                ]));
                lines.push(Line::from(vec![
                    Span::styled("Escalation: ", normal().fg(MUTED)),
                    Span::raw(format!(
                        "one child on iteration {}",
                        threshold.saturating_add(1)
                    )),
                ]));
            }
        }
        Some(TaskConfig::AskUser { agent_name, .. }) => {
            let mut dialog_agent = vec![Span::styled("Dialog agent: ", normal().fg(MUTED))];
            dialog_agent.extend(user_text_line(agent_name, normal(), elapsed_ms).spans);
            lines.push(Line::from(dialog_agent));
        }
        Some(TaskConfig::TodoList { phases }) => {
            lines.push(Line::from(format!(
                "Planned Todo phases: {} · up to 32,768 UTF-8 bytes per item",
                phases.len()
            )));
            lines.push(Line::from("OMP sets up the native list, then runs items in order. The owning OMP handles unassigned items."));
            for phase in phases {
                lines.push(user_text_line(&phase.title, normal(), elapsed_ms));
                lines.push(Line::from(format!("Phase definition ID: {}", phase.id)));
                for item in &phase.items {
                    lines.push(user_text_line(&item.content, normal(), elapsed_ms));
                    lines.push(Line::from(format!("Item definition ID: {}", item.id)));
                    if let Some(execution) = &item.execution {
                        lines.push(Line::from(format!(
                            "Assigned: {} · {}",
                            execution.agent.label(),
                            execution.model
                        )));
                        lines.push(user_text_line(
                            &execution.instructions,
                            normal(),
                            elapsed_ms,
                        ));
                    } else {
                        lines.push(Line::from("Assigned to the owning OMP (execution: null)"));
                    }
                }
            }
        }
        Some(TaskConfig::Subagents { agents }) => {
            lines.push(Line::from(format!("Subagent plan: {} requested (this doesn't confirm they ran)", agents.len())));
            for child in agents {
                lines.push(Line::from(format!("{} · role: {}", child.name, child.agent)));
                lines.extend(child.task.lines().map(|line| user_text_line(line, normal(), elapsed_ms)));
            }
        }
        None => {}
    }
    if !task.subagents.is_empty() {
        lines.push(Line::from(format!("Observed OMP subagents: {}", task.subagents.len())));
        for child in &task.subagents {
            lines.push(Line::from(format!("{} · role: {} · status: {}", child.id, child.agent, child.status.as_str())));
            lines.push(Line::from("Assignment:"));
            lines.extend(child.task.lines().map(|line| user_text_line(line, normal(), elapsed_ms)));
            lines.push(Line::from("Result:"));
            lines.extend(child.result.as_deref().unwrap_or("No result reported.").lines()
                .map(|line| user_text_line(line, normal(), elapsed_ms)));
        }
    } else if matches!(task.task_config, Some(TaskConfig::Subagents { .. })) {
        lines.push(Line::from("No OMP subagent runs reported."));
    }
    lines.push(Line::from(format!("Task ID: {}", task.id)));
    lines
}

fn board(frame: &mut Frame, app: &mut App, geometry: &mut Geometry) -> Rect {
    use super::graphics::IconKind;
    app.native_todos.reconcile(&app.tasks);
    let area = frame.area();
    let header_height = 7;
    let title_width = if area.width >= 111 { 8 } else { 0 };
    let window_width = if app.project_files.window_available {
        if area.width >= 96 { 15 } else { 9 }
    } else {
        0
    };
    let group_width = if area.width >= 124 {
        69
    } else if area.width >= 88 {
        51
    } else {
        29
    };
    let detail_height = app.inspector.height(area.height, header_height);
    let regions = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_height),
            Constraint::Min(5),
            Constraint::Length(detail_height),
            Constraint::Length(1),
        ])
        .split(area);
    let top = regions[0];
    let controls_right = top
        .right()
        .saturating_sub(window_width + u16::from(window_width > 0));
    let controls = Rect::new(
        controls_right.saturating_sub(group_width).max(top.x),
        top.y,
        group_width.min(controls_right.saturating_sub(top.x)),
        3.min(top.height),
    );
    let project_tabs_x = top.x + title_width.min(top.width);
    let project_tabs = Rect::new(
        project_tabs_x,
        top.y,
        controls.x.saturating_sub(project_tabs_x).saturating_sub(1),
        3.min(top.height),
    );
    frame.render_widget(
        Paragraph::new(" Trackr").style(normal().fg(MAUVE)),
        Rect::new(
            top.x,
            top.y + 1.min(top.height.saturating_sub(1)),
            title_width.min(top.width),
            1.min(top.height),
        ),
    );
    app.header_scene.clip = top;
    app.header_scene
        .set_transform(super::graphics::GraphTransform {
            viewport: top,
            scale: 1.0,
            offset_x: -f64::from(top.x),
            offset_y: -f64::from(top.y),
        });
    render_window_controls(
        frame,
        app,
        geometry,
        Rect::new(
            top.right().saturating_sub(window_width),
            top.y,
            window_width,
            3.min(top.height),
        ),
    );
    render_dashboard_tabs(frame, app, geometry, controls);
    let elapsed_ms = app.started.elapsed().as_millis();
    let doing_summary;
    let summary = if let Some(error) = &app.project_watch_error {
        Line::from(Span::styled(
            format!(" Workspace updates unavailable: {error}"),
            normal().fg(RED),
        ))
    } else if let Some(project) = app
        .projects
        .iter()
        .find(|project| Some(project.id) == app.project_id)
        .filter(|project| {
            !app.project_creation_pending()
                && project.workspace_binding.status
                    != herdr_trackr::types::WorkspaceBindingStatus::Ready
        })
    {
        Line::from(Span::styled(
            format!(" Workspace {}", App::project_binding_status(project)),
            normal().fg(RED),
        ))
    } else {
        let counts = [Status::Todo, Status::Doing, Status::Done].map(|status| {
            app.tasks
                .iter()
                .filter(|task| task.status == status && app.kanban_matches(task))
                .count()
        });
        let total = counts.iter().sum::<usize>();
        let percent = if total == 0 {
            0
        } else {
            counts[2] * 100 / total
        };
        let active_agents = app
            .tasks
            .iter()
            .filter(|task| app.queue.active_task_ids.contains(&task.id))
            .filter_map(|task| {
                match app.current_owner(task)? {
                    super::CurrentOwner::Managed(agent) => Some((Some(agent.id), "")),
                    super::CurrentOwner::Native(id) => Some((None, id)),
                }
            })
            .collect::<std::collections::HashSet<_>>()
            .len();
        let active_summary = format!(" {active_agents} Active Agents ·");
        let progress = if app.header_scene.enabled {
            app.header_scene.icons.push(super::graphics::Icon {
                heading: false,
                rect: Rect::new(top.x + active_summary.width() as u16 + 1, top.y + 3, 2, 1),
                kind: IconKind::Completion(percent as u8),
                color: Color::White,
                background: Color::Reset,
                gradient: None,
            });
            "    "
        } else {
            match percent {
                0..=24 => " ○ ",
                25..=49 => " ◔ ",
                50..=74 => " ◑ ",
                75..=99 => " ◕ ",
                _ => " ● ",
            }
        };
        doing_summary = format!("· Doing {} ", counts[1]);
        let completion_label = if top.width >= 100 { "% complete" } else { "%" };
        let mut summary = vec![
            Span::styled(active_summary, normal().fg(MUTED)),
            Span::styled(
                format!("{progress}{percent}{completion_label} · "),
                normal().fg(MUTED),
            ),
            Span::styled(format!("To do {} ", counts[0]), normal().fg(CYAN)),
        ];
        if app.queue.playing {
            summary.extend(doing_line(&doing_summary, elapsed_ms).spans);
        } else {
            summary.push(Span::styled(doing_summary, normal().fg(YELLOW)));
        }
        summary.push(Span::styled(
            format!("· Done {} ", counts[2]),
            normal().fg(GREEN),
        ));
        Line::from(summary)
    };
    if top.height > 3 {
        let right_padding = if top.width >= 100 { 2 } else { 0 };
        let usage_right = top.right().saturating_sub(right_padding);
        let usage_available = usage_right.saturating_sub(top.x);
        let agent_choices = kanban_agent_choices(app);
        let requested_selector = agent_choices.iter().find(|choice| choice.agent == app.kanban_agent)
            .map_or(20, |choice| u16::try_from(choice.label.width()).unwrap_or(u16::MAX).saturating_add(6))
            .max(20)
            .min(if top.width < 100 { (top.width / 5).max(5) } else { (top.width / 3).clamp(5, 40) });
        let reserved_summary = u16::try_from(summary.width()).unwrap_or(u16::MAX)
            .saturating_add(requested_selector);
        let usage_width = super::usage_display::width(
            &app.queue.usage,
            usage_available
                .saturating_sub(reserved_summary)
                .saturating_sub(1),
        );
        let gap = u16::from(usage_width > 0 && usage_width < usage_available);
        let summary_width = usage_available.saturating_sub(usage_width + gap);
        let selector_width = requested_selector.min(summary_width);
        if selector_width > 0 {
            kanban_agent_control(
                frame,
                app,
                geometry,
                Rect::new(top.x, top.y + 3, selector_width, 1),
                &agent_choices,
            );
            for icon in &mut app.header_scene.icons {
                if matches!(icon.kind, IconKind::Completion(_)) {
                    icon.rect.x += selector_width;
                }
            }
        }
        frame.render_widget(
            Paragraph::new(summary),
            Rect::new(
                top.x + selector_width,
                top.y + 3,
                summary_width.saturating_sub(selector_width),
                1,
            ),
        );
        app.usage_display.draw(
            frame,
            &app.queue.usage,
            Rect::new(
                usage_right.saturating_sub(usage_width),
                top.y + 3,
                usage_width,
                1,
            ),
            &mut app.header_scene,
            super::usage_display::now_ms(),
        );
    }
    let divider_width = if top.width >= 48 { 3 } else { 1 };
    let control_width = top.width.saturating_sub(divider_width * 2);
    let weights = [11_u16, 10, 7, 10, 8, 9, 13, 12, 10, 10];
    let mut widths =
        weights.map(|weight| (u32::from(control_width) * u32::from(weight) / 100) as u16);
    let remainder = control_width.saturating_sub(widths.iter().sum());
    for width in widths.iter_mut().take(usize::from(remainder)) {
        *width += 1;
    }
    let mut control_x = top.x;
    let controls = std::array::from_fn::<_, 10, _>(|index| {
        if index == 5 || index == 7 {
            control_x += divider_width;
        }
        let rect = Rect::new(
            control_x,
            top.y + 4.min(top.height),
            widths[index],
            3.min(top.height.saturating_sub(4)),
        );
        control_x += widths[index];
        rect
    });
    for index in [4, 6] {
        frame.render_widget(
            Paragraph::new("│").style(normal().fg(MAUVE)),
            Rect::new(
                controls[index].right() + divider_width / 2,
                controls[index].y + 1,
                1,
                1,
            )
            .intersection(top),
        );
    }
    let connect_label = if app.connections.picking {
        "Cancel"
    } else {
        "Connect"
    };
    let labels = if area.width < 90 {
        [
            "New",
            connect_label,
            "Edit",
            "Duplicate",
            "Delete",
            "Orch",
            "Decisions",
            "Refresh",
        ]
    } else {
        [
            "New Task",
            connect_label,
            "Edit",
            "Duplicate",
            "Delete",
            "Orchestrate",
            "Decisions",
            "Refresh",
        ]
    };
    for (index, (label, target)) in labels
        .into_iter()
        .zip([
            Target::New,
            Target::Connect,
            Target::Edit,
            Target::Duplicate,
            Target::Delete,
            Target::ListMaker,
            Target::Decisions,
            Target::Refresh,
        ])
        .enumerate()
    {
        let control = controls[index + usize::from(index >= 5)];
        let label_overhead = if app.header_scene.enabled { 7 } else { 2 };
        let label = if label.width() <= usize::from(control.width.saturating_sub(label_overhead)) {
            label
        } else {
            [
                "New",
                if app.connections.picking {
                    "Stop"
                } else {
                    "Link"
                },
                "Edit",
                "Dup",
                "Del",
                "Orch",
                "Decide",
                "Sync",
            ][index]
        };
        let available =
            toolbar_control(&target).is_some_and(|control| app.toolbar_presented(control));
        let animated = toolbar_animation_enabled(
            app.menu_hovered.as_ref(),
            app.toolbar_selected,
            &target,
            available,
        );
        let selected = toolbar_target_is_selected(app.toolbar_selected, &target);
        let (label_color, _) = toolbar_control_colors(&target, available);
        let pressed = toolbar_target_is_hovered(app.pressed_button.as_ref(), &target)
            || matches!(target, Target::Connect) && app.connections.picking;
        let paint = ButtonState::new(selected, pressed).style(available);
        let content = if animated && matches!(&target, Target::ListMaker) {
            orchestrate_line(label, elapsed_ms)
        } else if animated {
            standard_hover_line(label, elapsed_ms)
        } else {
            Line::from(label)
        };
        toolbar_button(
            frame,
            content,
            control,
            normal().fg(label_color),
            paint,
            2,
            Some((
                &mut app.header_scene,
                Some((
                    [
                        IconKind::New,
                        if app.connections.picking {
                            IconKind::Close
                        } else {
                            IconKind::Connect
                        },
                        IconKind::Edit,
                        IconKind::Duplicate,
                        IconKind::Delete,
                        IconKind::Orchestrate,
                        IconKind::Decisions,
                        IconKind::Refresh,
                    ][index],
                    if !available {
                        PLACEHOLDER
                    } else if matches!(target, Target::Decisions) {
                        if app.interventions.indicator_bright(elapsed_ms) {
                            YELLOW
                        } else {
                            MUTED_AMBER
                        }
                    } else {
                        Color::White
                    },
                )),
            )),
        );
        if !app.connections.picking || matches!(target, Target::Connect) {
            geometry.hits.push(Hit::boxed(control, target));
        }
    }
    let agents = controls[5].intersection(top);
    if agents.width >= 3 && agents.height >= 2 {
        let available = app.toolbar_presented(ToolbarHover::Agents);
        let label = if agents.width >= 8 { "Agents" } else { "A" };
        let animated = toolbar_animation_enabled(
            app.menu_hovered.as_ref(),
            app.toolbar_selected,
            &Target::Agents,
            available,
        );
        toolbar_button(
            frame,
            if animated {
                standard_hover_line(label, elapsed_ms)
            } else {
                Line::from(label)
            },
            agents,
            normal().fg(if available { Color::White } else { PLACEHOLDER }),
            ButtonState::new(
                app.toolbar_selected == Some(ToolbarHover::Agents),
                app.pressed_button == Some(MenuHover::Toolbar(ToolbarHover::Agents)),
            ).style(available),
            1,
            Some((&mut app.header_scene, Some((IconKind::Bot, Color::White)))),
        );
        if !app.connections.picking {
            geometry.hits.push(Hit::boxed(agents, Target::Agents));
        }
    }
    let playing = app.queue.playing;
    let playback_full_label = if playing { "Ⅱ Pause" } else { "▶ Play" };
    let playback_label = if usize::from(controls[9].width) >= playback_full_label.width() + 4 {
        playback_full_label
    } else if playing {
        "Ⅱ"
    } else {
        "▶"
    };
    let playback_content = playback_line(
        playback_label,
        playing,
        toolbar_animation_enabled(
            app.menu_hovered.as_ref(),
            app.toolbar_selected,
            &Target::Play,
            app.toolbar_presented(ToolbarHover::Play),
        ),
        elapsed_ms,
    );
    let playback_available = app.toolbar_presented(ToolbarHover::Play);
    toolbar_button(
        frame,
        playback_content,
        controls[9],
        normal().fg(if !playback_available {
            PLACEHOLDER
        } else if playing {
            RED
        } else {
            GREEN
        }),
        ButtonState::new(
            toolbar_target_is_selected(app.toolbar_selected, &Target::Play),
            playing || app.pressed_button == Some(MenuHover::Toolbar(ToolbarHover::Play)),
        ).style(playback_available),
        2,
        Some((&mut app.header_scene, None)),
    );
    if !app.connections.picking {
        geometry.hits.push(Hit::boxed(controls[9], Target::Play));
    }
    let mut kanban_areas = [Rect::default(); 3];
    let mut cleanup = Rect::default();
    if matches!(&app.dashboard_view, DashboardView::Kanban) {
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Ratio(1, 3); 3])
            .split(regions[1]);
        cleanup = kanban_cleanup_rect(columns[2], controls[9], app.cell_metrics);
        let edges = app.connections.world_edges();
        let mut lane_counts = [[0u16; 2]; 3];
        if !edges.is_empty() {
            let task_columns: std::collections::HashMap<_, _> = app
                .tasks
                .iter()
                .filter(|task| app.kanban_matches(task))
                .map(|task| {
                    let column = match task.status {
                        Status::Todo => 0,
                        Status::Doing => 1,
                        Status::Done => 2,
                    };
                    (task.id, column)
                })
                .collect();
            for edge in &edges {
                for (reference, side) in [(&edge.target, 0), (&edge.source, 1)] {
                    let Some(column) = reference["task_id"]
                        .as_str()
                        .and_then(|id| uuid::Uuid::parse_str(id).ok())
                        .and_then(|id| task_columns.get(&id))
                    else {
                        continue;
                    };
                    lane_counts[*column][side] = (lane_counts[*column][side] + 1)
                        .min(herdr_trackr::routing::MAX_CONNECTIONS_PER_SIDE as u16);
                }
            }
        }
        for (column, area) in kanban_areas.iter_mut().enumerate() {
            *area = kanban_task_area(columns[column], if column == 2 { cleanup } else { Rect::default() });
            let left = lane_counts[column][0].min(area.width.saturating_sub(1));
            let right = lane_counts[column][1].min(area.width.saturating_sub(left + 1));
            area.x += left;
            area.width -= left + right;
        }
        geometry.kanban_tasks = kanban_areas;
        for (column, (status, label, color)) in [
            (Status::Todo, "To do", CYAN),
            (Status::Doing, "Doing", YELLOW),
            (Status::Done, "Done", GREEN),
        ]
        .into_iter()
        .enumerate()
        {
            let transition = match column {
                0 | 2 => transition_phase(app, column),
                _ => None,
            };
            let display = DisplayTasks::new(&app.tasks, &app.afk_deletions, app.project_id, app.task_numbers.get().unwrap());
            let tasks = app
                .tasks
                .iter()
                .enumerate()
                .filter(|(_, task)| {
                    task.status == status
                        && app.kanban_matches(task)
                })
                .collect::<Vec<_>>();
            app.selected[column] = app.selected[column].min(tasks.len().saturating_sub(1));
            let drop_status = app
                .task_drag
                .as_ref()
                .is_some_and(|drag| drag.moved && drag.destination_status == Some(status));
            let title = if drop_status {
                format!(" Drop → {label} [{}] ", tasks.len())
            } else {
                format!(" {label} [{}] ", tasks.len())
            };
            let heading = if drop_status {
                Line::from(Span::styled(title, normal().fg(FOCUS)))
            } else if column == 1 && app.queue.playing {
                doing_line(&title, elapsed_ms)
            } else if let Some(phase) = transition {
                Line::from(wave_spans(
                    &title,
                    color,
                    if column == 0 {
                        Color::LightCyan
                    } else {
                        Color::LightGreen
                    },
                    phase,
                ))
            } else {
                Line::from(Span::styled(title, normal().fg(color)))
            };
            let outline = columns[column];
            let block = rounded().border_style(normal().fg(
                if drop_status
                    || (!app.selection_hidden
                        && app.connections.selected.is_none()
                        && app.toolbar_selected.is_none()
                        && app.column == column)
                {
                    button_border(true)
                } else {
                    MUTED
                },
            ));

            let inner = kanban_areas[column];
            frame.render_widget(block.title(heading), outline);
            geometry.columns[column] = columns[column];
            let visible = inner.height as usize;
            if app.selected[column] < app.offsets[column] {
                app.offsets[column] = app.selected[column];
            }
            while app.offsets[column] < app.selected[column]
                && tasks[app.offsets[column]..=app.selected[column]]
                    .iter()
                    .map(|(_, task)| kanban_row_height(task, &app.native_todos, inner))
                    .sum::<usize>()
                    > visible
            {
                app.offsets[column] += 1;
            }
            if !display.iter().any(|entry| {
                entry.task.status == status
                    && app.kanban_matches(entry.task)
            }) {
                frame.render_widget(Paragraph::new(" No tasks").style(normal().fg(MUTED)), inner);
            }
            let mut y = inner.y;
            let mut next_row = 0;
            for entry in display.iter() {
                if entry.task.status != status
                    || !app.kanban_matches(entry.task)
                {
                    continue;
                }
                let row = next_row;
                if entry.index.is_some() {
                    next_row += 1;
                }
                if row < app.offsets[column] {
                    continue;
                }
                let task = entry.task;
                if y >= inner.bottom() {
                    break;
                }
                let Some(task_index) = entry.index else {
                    let paragraph = Paragraph::new(task_card_text(task))
                        .wrap(Wrap { trim: false })
                        .style(normal().fg(deletion_color(entry.opacity)));
                    let height = paragraph.line_count(inner.width.max(1)).max(1) as u16;
                    frame.render_widget(
                        paragraph,
                        Rect::new(inner.x, y, inner.width, height.min(inner.bottom() - y)),
                    );
                    y = y.saturating_add(height);
                    continue;
                };
                let display_kind = task.task_kind;
                let selected = !app.selection_hidden
                    && app.connections.selected.is_none()
                    && app.column == column
                    && app.selected[column] == row;
                let hovered = !selected && app.hovered_task_id == Some(task.id);
                let marker = if app.task_drag.as_ref().is_some_and(|drag| {
                    drag.moved
                        && drag.destination_status.is_none()
                        && drag.target == Some(task.id)
                        && drag.source != task.id
                }) {
                    "↓"
                } else {
                    " "
                };
                let symbol = task_kind_symbol(display_kind).filter(|_| inner.width >= 3);
                let terminal_blank_x = inner.right().saturating_sub(2);
                let (leader_end, symbol_x) = symbol.map_or_else(
                    || (terminal_blank_x, None),
                    |_| {
                        let symbol_x = inner.right().saturating_sub(4).max(inner.x);
                        (symbol_x.saturating_sub(1), Some(symbol_x))
                    },
                );
                let text_width = leader_end.saturating_sub(inner.x);
                let checklist_expanded = app
                    .native_todos
                    .checklist(task)
                    .filter(|checklist| checklist_has_phases(*checklist))
                    .map(|_| app.native_todos.expanded(task));
                let marker = if marker == "↓" {
                    marker
                } else {
                    checklist_expanded.map_or(marker, checklist_chevron)
                };
                let text = task_card_text(task);
                let text = if native_steering(task) {
                    text.replace(['\n', '\r', '\t'], " ").into()
                } else {
                    text
                };
                let (prefix, title) = kanban_parent_text(marker, entry.number, &text, text_width);
                let left_text = format!("{prefix}{title}");
                let total_cells = left_text.width() + symbol.map_or(0, UnicodeWidthStr::width);
                let accent = task_accent(app, task);
                let parent = if selected || hovered {
                    task_kind_gradient_spans(
                        &left_text,
                        display_kind,
                        accent,
                        elapsed_ms,
                        0,
                        total_cells,
                    )
                } else {
                    let number_style = if display_kind == TaskKind::Standard {
                        task_title_style(task, accent, normal()).add_modifier(Modifier::DIM)
                    } else {
                        normal().fg(color)
                    };
                    let mut spans = vec![Span::styled(prefix.as_str(), number_style)];
                    spans.extend(
                        user_text_line(&title, task_title_style(task, accent, normal()), elapsed_ms).spans,
                    );
                    spans
                };
                frame.render_widget(
                    Paragraph::new(Line::from(parent)),
                    Rect::new(inner.x, y, text_width, 1),
                );
                let disclosure_rect = checklist_expanded.map(|expanded| {
                    let focused = app.toolbar_selected == Some(ToolbarHover::Checklist(task.id));
                    let rect = paint_checklist_chevron(
                        frame.buffer_mut(),
                        Rect::new(inner.x, y, text_width, 1),
                        expanded,
                        if focused { button_border(true) } else { accent },
                        matches!(app.menu_hovered, Some(MenuHover::Checklist(index)) if index == task_index),
                    );
                    if focused { frame.buffer_mut().set_style(rect, Style::default().bg(super::menu::FOCUSED_FILL)); }
                    rect
                });
                let rendered_content_width = u16::try_from(left_text.width())
                    .unwrap_or(u16::MAX)
                    .min(text_width);
                let leader_start = inner
                    .x
                    .saturating_add(rendered_content_width)
                    .saturating_add(1)
                    .min(leader_end);
                for x in (leader_start..leader_end).step_by(2) {
                    frame.render_widget(
                        Paragraph::new(Span::styled("-", normal().fg(Color::DarkGray))),
                        Rect::new(x, y, 1, 1),
                    );
                }
                if let (Some(symbol), Some(symbol_x)) = (symbol, symbol_x) {
                    let symbol_spans = if selected || hovered {
                        task_kind_gradient_spans(
                            symbol,
                            display_kind,
                            accent,
                            elapsed_ms,
                            left_text.width(),
                            total_cells,
                        )
                    } else {
                        vec![Span::styled(
                            symbol,
                            normal().fg(task_kind_base(display_kind)),
                        )]
                    };
                    frame.render_widget(
                        Paragraph::new(Line::from(symbol_spans)),
                        Rect::new(symbol_x, y, 1, 1),
                    );
                }
                let start = y;
                y += 1;
                let loop_metadata = loop_card_metadata(task);
                let loop_timer = loop_metadata.as_ref().and_then(|metadata| {
                    let indent = (prefix.width() as u16).saturating_add(2).min(inner.width);
                    let metadata_area = Rect::new(
                        inner.x + indent,
                        y,
                        inner.width.saturating_sub(indent),
                        inner.bottom().saturating_sub(y).min(2),
                    );
                    y = y.saturating_add(metadata_area.height);
                    let timer = paint_loop_metadata(
                        frame.buffer_mut(),
                        metadata_area,
                        metadata,
                        task_title_style(task, accent, normal()),
                        app.connections.scene.enabled,
                    );
                    for (row, content_width) in [
                        metadata.iterations.width(),
                        metadata.time.width() + usize::from(metadata_area.width >= 4) * 3,
                    ]
                    .into_iter()
                    .enumerate()
                    .take(usize::from(metadata_area.height))
                    {
                        let guide_start = metadata_area.x.saturating_add(content_width as u16 + 1);
                        for x in (guide_start..terminal_blank_x).step_by(2) {
                            frame.render_widget(
                                Paragraph::new(Span::styled("-", normal().fg(Color::DarkGray))),
                                Rect::new(x, metadata_area.y + row as u16, 1, 1),
                            );
                        }
                    }
                    timer
                });
                if let Some(icon) = loop_timer.clone() {
                    app.connections.scene.icons.push(icon);
                }
                let checklist_reserve = u16::from(checklist_expanded == Some(true));
                if y < inner.bottom().saturating_sub(checklist_reserve)
                    && let Some(summary) = subagent_summary(task)
                {
                    frame.render_widget(
                        Paragraph::new(summary).style(normal().fg(MUTED)),
                        Rect::new(inner.x + 1, y, inner.width.saturating_sub(2), 1),
                    );
                    y += 1;
                }
                if task.task_kind == TaskKind::Standard {
                    for (index, subtask) in task.subtasks.iter().enumerate() {
                        if y >= inner.bottom().saturating_sub(checklist_reserve) {
                            break;
                        }
                        let mut spans = vec![Span::styled(
                            format!("   {}{}. ", row + 1, subtask_suffix(index)),
                            normal().fg(color),
                        )];
                        spans.extend(user_text_line(subtask, normal().fg(MUTED), elapsed_ms).spans);
                        let line = Line::from(spans);
                        frame.render_widget(
                            Paragraph::new(line),
                            Rect::new(inner.x, y, inner.width.saturating_sub(2), 1),
                        );
                        y += 1;
                    }
                }
                let mut checklist_rect = None;
                if checklist_expanded == Some(true) && y < inner.bottom() {
                    let total =
                        checklist_height(app.native_todos.checklist(task).unwrap(), inner.width);
                    let height = total.min(usize::from(inner.bottom() - y)) as u16;
                    let body = Rect::new(inner.x, y, inner.width, height);
                    app.native_todos
                        .clamp_scroll(task.id, total.saturating_sub(usize::from(height)));
                    paint_kanban_checklist(
                        frame.buffer_mut(),
                        body,
                        app.native_todos.checklist(task).unwrap(),
                        app.native_todos.scroll(task.id),
                    );
                    checklist_rect = Some(body);
                    y += height;
                }
                let rect = Rect::new(inner.x, start, inner.width, y - start);
                if let Some(drag) = app
                    .task_drag
                    .as_ref()
                    .filter(|drag| drag.moved && drag.source == task.id)
                {
                    // Capture only the task row, before any connector layer.
                    let mut ghost = app.task_drag_scene.take_graph_buffer();
                    ghost.resize(Rect::new(0, 0, rect.width, rect.height));
                    for local_y in 0..rect.height {
                        for local_x in 0..rect.width {
                            ghost[(local_x, local_y)] =
                                frame.buffer_mut()[(rect.x + local_x, rect.y + local_y)].clone();
                        }
                    }
                    if app.connections.scene.enabled {
                        // Use the same raster path for the source and ghost so
                        // embedded-color glyphs also receive half opacity.
                        let mut source = app.connections.scene.take_graph_buffer();
                        source.resize(rect);
                        for local_y in 0..rect.height {
                            for local_x in 0..rect.width {
                                source[(rect.x + local_x, rect.y + local_y)] =
                                    ghost[(local_x, local_y)].clone();
                                frame.buffer_mut()[(rect.x + local_x, rect.y + local_y)].reset();
                            }
                        }
                        app.connections.scene.faded_node = Some(rect);
                        app.connections.scene.set_graph(
                            source,
                            super::graphics::GraphTransform {
                                viewport: regions[1],
                                scale: 1.0,
                                offset_x: -f64::from(regions[1].x),
                                offset_y: -f64::from(regions[1].y),
                            },
                        );
                    } else {
                        app.connections.scene.fade_cells(frame.buffer_mut(), rect);
                    }
                    set_kanban_ghost(
                        &mut app.task_drag_scene,
                        ghost,
                        regions[1],
                        (
                            f64::from(rect.x) + f64::from(drag.pointer.0) - f64::from(drag.start.0),
                            f64::from(rect.y) + f64::from(drag.pointer.1) - f64::from(drag.start.1),
                        ),
                    );
                    if let Some(mut icon) = loop_timer {
                        icon.rect.x = icon.rect.x.saturating_sub(rect.x);
                        icon.rect.y = icon.rect.y.saturating_sub(rect.y);
                        app.task_drag_scene.icons.push(icon);
                    }
                }
                let content = if rendered_content_width > 0 {
                    let right = if loop_metadata.is_some() {
                        inner.right()
                    } else {
                        symbol_x
                            .map(|x| x.saturating_add(1))
                            .unwrap_or_else(|| inner.x.saturating_add(rendered_content_width))
                    };
                    Rect::new(
                        inner.x,
                        start,
                        right.saturating_sub(inner.x),
                        if loop_metadata.is_some() {
                            y - start
                        } else {
                            1
                        },
                    )
                } else if let Some(symbol_x) = symbol_x {
                    Rect::new(symbol_x, start, 1, 1)
                } else {
                    Rect::new(inner.x, start, 0, 0)
                };
                geometry.hits.push(Hit {
                    rect,
                    content,
                    target: Target::Task(column, row),
                });
                if let Some(rect) = disclosure_rect {
                    geometry
                        .hits
                        .push(Hit::plain(rect, Target::ChecklistToggle(task_index)));
                }
                if let Some(rect) = checklist_rect {
                    geometry
                        .hits
                        .push(Hit::plain(rect, Target::ChecklistBody(task_index)));
                }
            }
        }
    } else {
        render_dag(frame, app, geometry, regions[1], elapsed_ms);
    }
    if app.dashboard_view == DashboardView::Kanban {
        geometry.routing.viewport = super::connection::RouteViewport {
            area: regions[1],
            offset_x: 0,
            offset_y: 0,
        };
        let mut world_bottom = i32::from(regions[1].bottom());
        for (column, status) in [Status::Todo, Status::Doing, Status::Done]
            .into_iter()
            .enumerate()
        {
            let rect = geometry.columns[column];
            let inner = kanban_areas[column];
            let mut world_y = i32::from(inner.y);
            let mut scroll = 0;
            let display = DisplayTasks::new(&app.tasks, &app.afk_deletions, app.project_id, app.task_numbers.get().unwrap());
            let mut row = 0;
            for entry in display.iter() {
                if entry.task.status != status
                    || !app.kanban_matches(entry.task)
                {
                    continue;
                }
                let task = entry.task;
                if entry.index.is_none() {
                    let height = saturating_i32(
                        Paragraph::new(task_card_text(task))
                            .wrap(Wrap { trim: false })
                            .line_count(inner.width.max(1))
                            .max(1),
                    );
                    if row < app.offsets[column] {
                        scroll += height;
                    }
                    world_y += height;
                    continue;
                }
                let height = saturating_i32(kanban_row_height(task, &app.native_todos, inner));
                if row < app.offsets[column] {
                    scroll += height;
                }
                geometry.routing.anchors.push(super::connection::Anchor {
                    reference: super::connection::task_ref(task.id),
                    rect: super::connection::WorldRect::new(
                        i32::from(inner.x),
                        world_y,
                        i32::from(inner.width.saturating_sub(2)),
                        height,
                    ),
                    column,
                });
                world_y += height;
                row += 1;
            }
            world_bottom = world_bottom.max(world_y + 8);
            let route_top = rect.y + 1;
            let route_bottom = if column == 2 && !cleanup.is_empty() {
                cleanup.y
            } else {
                rect.bottom().saturating_sub(1)
            };
            geometry
                .routing
                .column_viewports
                .push(super::connection::RouteViewport {
                    area: Rect::new(
                        rect.x,
                        route_top,
                        rect.width,
                        route_bottom.saturating_sub(route_top),
                    ),
                    offset_x: 0,
                    offset_y: -scroll,
                });
        }
        geometry.routing.bounds = super::connection::WorldRect::new(
            i32::from(regions[1].x),
            i32::from(regions[1].y),
            i32::from(regions[1].width),
            world_bottom - i32::from(regions[1].y),
        );
        geometry.routing.columns = geometry
            .columns
            .iter()
            .map(|rect| {
                super::connection::WorldRect::new(
                    i32::from(rect.x),
                    i32::from(rect.y),
                    i32::from(rect.width),
                    world_bottom - i32::from(rect.y),
                )
            })
            .collect();
    }
    if app.dashboard_view == DashboardView::Kanban {
        app.connections.draw_arrows(
            frame.buffer_mut(),
            &geometry.routing,
            false,
            elapsed_ms,
        );
    }
    if app.dashboard_view == DashboardView::Kanban {
        render_text_task_ghost(frame.buffer_mut(), &mut app.task_drag_scene);
        draw_cleanup(frame, app, geometry, cleanup, elapsed_ms);
    }
    super::inspector::draw(frame, app, regions[2], geometry);
    geometry.dynamic_text_visible = geometry
        .columns
        .into_iter()
        .chain([geometry.dag, geometry.details])
        .any(|rect| buffer_rect_contains_magic(frame.buffer_mut(), rect));
    super::inspector::footer(frame, app, regions[3], geometry);
    project_tabs
}

pub(super) struct Body {
    pub buffer: Buffer,
    pub hits: Vec<Hit>,
    pub fields: Vec<(Field, Rect)>,
    pub cursor: Option<(u16, u16)>,
    pub height: u16,
    pub scene: super::graphics::Scene,
}

impl Body {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            buffer: Buffer::empty(Rect::new(0, 0, width.max(1), height.max(1))),
            hits: Vec::new(),
            fields: Vec::new(),
            cursor: None,
            height,
            scene: super::graphics::Scene::default(),
        }
    }
}

fn form_label_style() -> Style { normal().fg(MUTED) }

/// New Task's Title control. Return the same visual line and horizontal offset
/// used to paint the field so a click after scrolling lands on the visible text.
fn single_line_editor(
    buffer: &mut Buffer, scene: &mut super::graphics::Scene, input: &super::input::Input,
    control: Rect, focused: bool, placeholder: &str, elapsed: u128, border: Color,
) -> (Rect, Vec<VisualLine>, usize, Option<(u16, u16)>) {
    let boxed = control.height >= MENU_CONTROL_HEIGHT;
    let block = rounded().borders(if boxed { Borders::ALL } else { Borders::LEFT | Borders::RIGHT })
        .border_style(normal().fg(border));
    let inner = block.inner(control);
    if boxed && scene.enabled {
        scene.extend_clip(control);
        scene.buttons.push(super::graphics::HeaderButton {
            rect: control, label: inner, pixel_edges: [0; 4], center_contents: false,
            background: Color::Reset, border, rounded_left: true, rounded_right: true,
        });
        Block::default().style(normal()).render(control, buffer);
    } else {
        block.render(control, buffer);
    }
    let lines = vec![VisualLine { text: input.text.clone(), start: 0, end: input.text.chars().count() }];
    let (_, col) = input.cursor_position(&lines);
    let left = if focused { col.saturating_sub(usize::from(inner.width.saturating_sub(1))) } else { 0 };
    if input.text.is_empty() {
        Paragraph::new(placeholder).style(normal().fg(PLACEHOLDER)).render(inner, buffer);
    } else {
        let selection = focused.then(|| input.selection()).flatten();
        Paragraph::new(input_line(&input.text, &lines[0], selection, elapsed)).style(normal())
            .scroll((0, left.min(usize::from(u16::MAX)) as u16)).render(inner, buffer);
    }
    let cursor = (focused && !input.resize_focused() && !inner.is_empty()).then(||
        (inner.x + (col - left) as u16, inner.y));
    (inner, lines, left, cursor)
}

/// Shared New/Edit Task and Connection editor input: wrapping, selection, cursor and hit geometry.
pub(super) fn editor_input(
    body: &mut Body,
    input: &super::input::Input,
    field: Field,
    control: Rect,
    focused: bool,
    multiline: bool,
    placeholder: &str,
    elapsed: u128,
    expansion_handle: bool,
) {
    editor_input_with_border(body, input, field, control, focused, multiline, placeholder,
        elapsed, expansion_handle, button_border(focused));
}

pub(super) fn editor_input_with_border(
    body: &mut Body,
    input: &super::input::Input,
    field: Field,
    control: Rect,
    focused: bool,
    multiline: bool,
    placeholder: &str,
    elapsed: u128,
    expansion_handle: bool,
    border: Color,
) {
    if !multiline {
        let (inner, lines, left, cursor) = single_line_editor(&mut body.buffer, &mut body.scene,
            input, control, focused, placeholder, elapsed, border);
        if focused { body.cursor = cursor; }
        body.hits.push(Hit::boxed(control, Target::Field(field)));
        body.hits.push(Hit::plain(inner, Target::Input { field, lines, first_row: 0, left }));
        return;
    }
    let block = rounded().border_style(normal().fg(border));
    let inner = block.inner(control);
    block.render(control, &mut body.buffer);
    let lines = input.lines(inner.width.max(1) as usize);
    let (row, col) = input.cursor_position(&lines);
    let mut first = if focused {
        row.saturating_sub(inner.height.saturating_sub(1) as usize)
    } else {
        0
    };
    if input.text.is_empty() {
        Paragraph::new(placeholder)
            .style(normal().fg(PLACEHOLDER))
            .wrap(Wrap { trim: false })
            .render(inner, &mut body.buffer);
    } else {
        if let Some(cursor) = super::menu::input_lines(
            &mut body.buffer,
            input,
            &lines,
            inner,
            focused,
            &mut first,
            true,
            elapsed,
            normal(),
        ) {
            body.cursor = Some(cursor);
        }
    }
    if focused && inner.width > 0 && inner.height > 0 {
        body.cursor = Some((
            inner.x + col.min(inner.width.saturating_sub(1) as usize) as u16,
            inner.y
                + row
                    .saturating_sub(first)
                    .min(inner.height.saturating_sub(1) as usize) as u16,
        ));
    }
    if focused && input.resize_focused() {
        body.cursor = None;
    }
    body.hits.push(Hit::boxed(control, Target::Field(field)));
    body.hits.push(Hit::plain(
        inner,
        Target::Input {
            field,
            lines,
            first_row: first,
            left: 0,
        },
    ));
    if expansion_handle {
        let handle = super::menu::input_affordance(&mut body.buffer, input, control, true, focused);
        body.hits
            .push(Hit::plain(handle, Target::ResizeInput(field)));
    }
}

/// Shared menu geometry. Narrow terminals retain usable arrows without changing hit semantics.
pub(super) const MENU_BORDER: Color = Color::Rgb(151, 111, 160);
pub(super) const MENU_SELECTED_BORDER: Color = Color::Rgb(245, 194, 231);

pub(super) fn button_border(selected: bool) -> Color {
    if selected {
        MENU_SELECTED_BORDER
    } else {
        MENU_BORDER
    }
}
pub(super) const MENU_DIVIDER: Color = Color::Rgb(83, 67, 100);
pub(super) const MENU_CONTROL_HEIGHT: u16 = 3;

/// Approved AGENTS-to-rule optical gap, in half terminal rows.
pub(super) const MENU_DIVIDER_GAP_HALF_ROWS: u32 = 3;

pub(super) fn menu_divider_at(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    available: Rect,
    position_half_rows: u32,
) -> u16 {
    let y = (position_half_rows / 2).min(u32::from(u16::MAX)) as u16;
    if available.is_empty() || y < available.y || y >= available.bottom() {
        return 0;
    }
    let line = Rect::new(available.x, y, available.width, 1);
    if scene.enabled {
        scene.extend_clip(line);
        let symbol = if position_half_rows % 2 == 0 {
            "▔"
        } else {
            "─"
        };
        for x in line.x..line.right() {
            scene.cell(
                i32::from(x),
                i32::from(y),
                symbol,
                MENU_DIVIDER,
                false,
                super::graphics::Departure::None,
            );
        }
    } else {
        frame.render_widget(
            Block::default()
                .borders(Borders::TOP)
                .border_style(normal().fg(MENU_DIVIDER)),
            line,
        );
    }
    line.bottom() - available.y
}

pub(super) fn menu_label(
    title: &str,
    requirement: Option<&str>,
    counter: Option<(usize, usize, &str)>,
    available_width: u16,
) -> String {
    use std::fmt::Write as _;

    let requirement_width = requirement.map_or(1, |value| 4 + value.width());
    let counter_width = counter.map_or(0, |(used, maximum, unit)| {
        1 + decimal_digits(used)
            + 1
            + decimal_digits(maximum)
            + if unit.is_empty() { 0 } else { 1 + unit.width() }
    });
    let title_width = usize::from(available_width)
        .saturating_sub(requirement_width.saturating_add(counter_width));
    let suffix_capacity =
        requirement.map_or(0, str::len) + counter.map_or(0, |(_, _, unit)| unit.len()) + 48;
    let mut label = String::with_capacity(title.len().saturating_add(suffix_capacity));
    label.push_str(title);
    if title.width() > title_width {
        let prefix_width = title_width.saturating_sub(1);
        let mut used_width = 0_usize;
        let mut end = 0;
        for (index, grapheme) in UnicodeSegmentation::grapheme_indices(title, true) {
            let grapheme_width = grapheme.width();
            if used_width.saturating_add(grapheme_width) > prefix_width {
                break;
            }
            used_width = used_width.saturating_add(grapheme_width);
            end = index + grapheme.len();
        }
        label.truncate(end);
        if title_width > 0 {
            label.push('…');
        }
    }
    if let Some(requirement) = requirement {
        label.push_str(" (");
        label.push_str(requirement);
        label.push_str("):");
    } else {
        label.push(':');
    }
    if let Some((used, maximum, unit)) = counter {
        let _ = write!(label, " {used}/{maximum}");
        if !unit.is_empty() {
            label.push(' ');
            label.push_str(unit);
        }
    }
    label
}

fn decimal_digits(mut value: usize) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

/// Adjustment is distinct from ordinary component navigation and text selection.
pub(super) fn selector_adjustment(key: KeyEvent) -> Option<bool> {
    if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
        return None;
    }
    match key.code {
        KeyCode::Left if key.modifiers.contains(KeyModifiers::SHIFT) => Some(false),
        KeyCode::Right if key.modifiers.contains(KeyModifiers::SHIFT) => Some(true),
        KeyCode::Char('<') => Some(false),
        KeyCode::Char('>') => Some(true),
        _ => None,
    }
}

pub(super) fn editor_selector(control: Rect) -> [Rect; 3] {
    let arrow = (if control.width < 20 { 3 } else { 5 }).min(control.width / 2);
    let gap = u16::from(control.width >= 14);
    [
        Rect::new(control.x, control.y, arrow, control.height),
        Rect::new(
            control.x + arrow + gap,
            control.y,
            control.width.saturating_sub(2 * (arrow + gap)),
            control.height,
        ),
        Rect::new(
            control.right().saturating_sub(arrow),
            control.y,
            arrow,
            control.height,
        ),
    ]
}

pub(super) fn editor_area(area: Rect) -> Rect {
    let inset_x = if area.width >= 100 {
        2
    } else {
        u16::from(area.width > 40)
    };
    let inset_y = u16::from(area.height > 20);
    Rect::new(
        area.x + inset_x,
        area.y + inset_y,
        area.width.saturating_sub(inset_x * 2),
        area.height.saturating_sub(inset_y * 2),
    )
}

pub(super) fn editor_close(area: Rect) -> Rect {
    let inner = rounded().inner(editor_area(area));
    Rect::new(
        inner.right().saturating_sub(3.min(inner.width)),
        inner.y,
        3.min(inner.width),
        1.min(inner.height),
    )
}

/// Pick a visible neighbor by distance between hit boxes, not declaration order.
pub(super) fn directional_index(
    rects: impl Iterator<Item = Rect> + Clone,
    current: Option<usize>,
    key: KeyCode,
) -> Option<usize> {
    if !matches!(key, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down) {
        return None;
    }
    let Some((current, origin)) = current
        .and_then(|index| rects.clone().nth(index).map(|rect| (index, rect)))
        .filter(|(_, rect)| !rect.is_empty())
    else {
        return rects.clone().position(|rect| !rect.is_empty());
    };
    let horizontal = matches!(key, KeyCode::Left | KeyCode::Right);
    let positive = matches!(key, KeyCode::Right | KeyCode::Down);
    let widths = |rect: Rect| {
        let x = (i64::from(rect.x), i64::from(rect.right()));
        let y = (i64::from(rect.y), i64::from(rect.bottom()));
        if horizontal { (x, y) } else { (y, x) }
    };
    let ((a, b), (c, d)) = widths(origin);
    rects
        .enumerate()
        .filter(|(index, rect)| *index != current && !rect.is_empty())
        .filter_map(|(index, rect)| {
            let ((e, f), (g, h)) = widths(rect);
            let primary = (e + f) - (a + b);
            if primary == 0 || (primary > 0) != positive {
                return None;
            }
            let cross_overlap = c < h && g < d;
            if !cross_overlap && a < f && e < b {
                return None; // Beside the origin, not above/below it (or vice versa).
            }
            let gap = (e - b).max(a - f).max(0);
            let cross_gap = (g - d).max(c - h).max(0);
            let secondary = (g + h) - (c + d);
            Some(((gap * gap + cross_gap * cross_gap, !cross_overlap,
                   primary * primary + secondary * secondary), index))
        })
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, index)| index)
}

#[cfg(test)]
mod spatial_navigation_tests {
    use super::*;

    #[test]
    fn arrows_pick_near_hitboxes_not_list_order_or_far_aligned_controls() {
        let controls = [
            Rect::default(),
            Rect::new(20, 10, 10, 3), // current
            Rect::new(20, 50, 10, 3), // aligned but far below
            Rect::new(31, 14, 10, 3), // close diagonally
            Rect::new(31, 11, 10, 3), // to the right despite its lower center
        ];
        let step = |current, key| directional_index(controls.iter().copied(), current, key);
        assert_eq!(step(None, KeyCode::Down), Some(1));
        assert_eq!(step(Some(1), KeyCode::Down), Some(3));
        assert_eq!(step(Some(1), KeyCode::Right), Some(4));
        assert_eq!(step(Some(1), KeyCode::Up), None);
        assert_eq!(step(Some(1), KeyCode::Enter), None);
    }
}

/// The approved AGENTS title treatment, shared by full-screen editors and popups.
pub(super) fn editor_header(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    title: Line<'_>,
    icon: Option<super::graphics::IconKind>,
    close: Option<bool>,
) -> Rect {
    menu_header_at(
        frame,
        scene,
        editor_area(frame.area()),
        title,
        icon,
        close,
        6,
    )
}

pub(super) fn menu_title_lines(mut title: &str, columns: usize) -> Vec<&str> {
    let mut lines = Vec::new();
    while !title.is_empty() {
        if title.width() <= columns {
            lines.push(title);
            break;
        }
        let mut width = 0;
        let mut end = 0;
        let mut space = None;
        for (offset, character) in title.char_indices() {
            let next_width = width + character.width().unwrap_or(0);
            if next_width > columns {
                break;
            }
            if character.is_whitespace() {
                space = Some(offset);
            }
            width = next_width;
            end = offset + character.len_utf8();
        }
        let end = space.filter(|offset| *offset > 0).unwrap_or(end);
        if end == 0 {
            lines.push(title);
            break;
        }
        lines.push(title[..end].trim_end());
        title = title[end..].trim_start();
    }
    lines
}

pub(super) fn menu_close_at(area: Rect) -> Rect {
    let inner = rounded().inner(area);
    Rect::new(
        inner.right().saturating_sub(3.min(inner.width)),
        inner.y,
        3.min(inner.width),
        1.min(inner.height),
    )
}

/// Returns the body below the shared title rule; callers lay every control out
/// from these bounds. The icon is queued here, in the caller's exported Scene.
pub(super) fn menu_header_at(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    area: Rect,
    title: Line<'_>,
    icon: Option<super::graphics::IconKind>,
    close: Option<bool>,
    minimum_body_rows: u16,
) -> Rect {
    let block = rounded().border_style(normal().fg(MENU_BORDER));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.is_empty() {
        return inner;
    }
    let full_text = match title.spans.as_slice() {
        [span] => std::borrow::Cow::Borrowed(span.content.as_ref()),
        spans => std::borrow::Cow::Owned(
            spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
        ),
    };
    let overview = icon == Some(super::graphics::IconKind::BotCompact) && close.is_none();
    let header_rows = menu_heading_rows(frame, scene, inner, full_text.trim(), icon, overview, minimum_body_rows);
    if let Some(enabled) = close {
        frame.render_widget(
            Paragraph::new("x")
                .alignment(Alignment::Center)
                .style(normal().fg(if enabled { Color::Gray } else { MUTED })),
            menu_close_at(area),
        );
    }
    if header_rows > 0 {
        frame.render_widget(
            Block::default()
                .borders(Borders::TOP)
                .border_style(normal().fg(MENU_DIVIDER)),
            Rect::new(inner.x, inner.y + header_rows - 1, inner.width, 1),
        );
    }
    Rect::new(
        inner.x,
        inner.y + header_rows,
        inner.width,
        inner.height.saturating_sub(header_rows),
    )
}

/// Draw the title and icon in an already framed menu. Includes the divider row
/// in the returned height so the caller can paint it with the shell's divider.
fn menu_heading_rows(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    inner: Rect,
    text: &str,
    icon: Option<super::graphics::IconKind>,
    overview: bool,
    minimum_body_rows: u16,
) -> u16 {
    if inner.is_empty() { return 0; }
    let label_offset: u16 = 7;
    let side_width = inner
        .width
        .saturating_sub(label_offset + if !overview { 3 } else { 0 });
    let stacked = text
        .split_whitespace()
        .any(|word| word.width() * usize::from(MENU_TITLE_SCALE) > usize::from(side_width) * 100);
    let label_width = if stacked {
        inner.width.saturating_sub(3)
    } else {
        side_width
    };
    let columns = usize::from(label_width) * 100 / usize::from(MENU_TITLE_SCALE);
    let wrapped = if scene.enabled && columns > 0 && text.width() > columns {
        menu_title_lines(text, columns)
    } else { Vec::new() };
    let lines = if wrapped.is_empty() { std::slice::from_ref(&text) } else { &wrapped };
    let title_rows = (lines.len().max(1).min(usize::from(u16::MAX / 3)) as u16) * 3;
    let icon_rows = if stacked { 3 } else { 0 };
    let group_rows = title_rows.saturating_add(icon_rows);
    let graphical = scene.enabled
        && columns > 0 && inner.width >= 6
        && lines.iter().all(|line| line.width() <= columns)
        && inner.height >= group_rows.saturating_add(minimum_body_rows);
    let header_rows;
    if graphical {
        let icon_rect = if stacked {
            Rect::new(inner.x + label_width.saturating_sub(6) / 2, inner.y, 6, 3)
        } else {
            Rect::new(inner.x, inner.y + (title_rows - 3) / 2, 6, 3)
        };
        if let Some(kind) = icon {
            menu_icon(frame, scene, icon_rect, kind, true, "");
        }
        for (row, line) in lines.iter().enumerate() {
            let width = (line.width() * usize::from(MENU_TITLE_SCALE)).div_ceil(100)
                .min(usize::from(label_width)) as u16;
            let x = if stacked {
                inner.x + label_width.saturating_sub(width) / 2
            } else {
                inner.x + label_offset
            };
            let rect = Rect::new(x, inner.y + icon_rows + row as u16 * 3, width, 3);
            raster_menu_title(scene, rect, line);
        }
        header_rows = group_rows + 1;
    } else if inner.width >= (text.width().min(usize::from(u16::MAX)) as u16).saturating_add(6) {
        // Keep AGENTS' established compact placement and header height.
        header_rows = (if inner.height >= 38 { 3 } else { 2 }).min(inner.height);
        let label_offset = if scene.enabled && header_rows == 3 {
            5
        } else {
            3
        };
        frame.render_widget(
            Paragraph::new(Line::styled(text, normal().fg(Color::Reset)))
                .alignment(Alignment::Left),
            Rect::new(
                inner.x + label_offset.min(inner.width),
                inner.y,
                inner.width.saturating_sub(label_offset + 3),
                1,
            ),
        );
        let icon_rect = Rect::new(
            inner.x + u16::from(!scene.enabled),
            inner.y,
            2.min(inner.width),
            1,
        );
        if let Some(kind) = icon {
            menu_icon(
                frame,
                scene,
                icon_rect,
                kind,
                false,
                menu_icon_fallback(kind, overview),
            );
        }
    } else {
        let icon_width = if overview { 0 } else { 3.min(inner.width) };
        let width = inner.width.saturating_sub(icon_width + 3);
        let paragraph = Paragraph::new(text)
            .style(normal().fg(Color::Reset))
            .wrap(Wrap { trim: false });
        let rows = (paragraph
            .line_count(width.max(1))
            .min(usize::from(u16::MAX)) as u16)
            .min(inner.height.saturating_sub(3))
            .min(inner.height.saturating_sub(minimum_body_rows).max(1));
        frame.render_widget(
            paragraph,
            Rect::new(inner.x + icon_width, inner.y, width, rows),
        );
        if icon_width >= 2
            && rows > 0
            && let Some(kind) = icon
        {
            menu_icon(
                frame,
                scene,
                Rect::new(inner.x, inner.y, 2, 1),
                kind,
                false,
                menu_icon_fallback(kind, overview),
            );
        }
        header_rows = (rows + 1).min(inner.height);
    }
    header_rows
}

pub(super) fn editor_scrollbar(frame: &mut Frame, rect: Rect, maximum: u16, position: u16) {
    editor_axis_scrollbar(frame, rect, ScrollbarOrientation::VerticalRight, rect.height, maximum.into(), position.into());
}

pub(super) fn editor_axis_scrollbar(
    frame: &mut Frame, rect: Rect, orientation: ScrollbarOrientation,
    page: u16, maximum: usize, position: usize,
) {
    let mut scrollbar = ScrollbarState::new(maximum.saturating_add(1))
        .position(position)
        .viewport_content_length(page.into());
    let (begin, end) = if orientation.is_vertical() { ("▲", "▼") } else { ("◀", "▶") };
    frame.render_stateful_widget(
        Scrollbar::new(orientation)
            .begin_symbol(Some(begin))
            .end_symbol(Some(end))
            .thumb_style(normal().fg(MAUVE))
            .track_style(normal().fg(MUTED)),
        rect,
        &mut scrollbar,
    );
}

pub(super) fn editor_mount(
    frame: &mut Frame,
    body: Body,
    rect: Rect,
    scroll: &mut u16,
    follow: &mut bool,
    focus: Field,
    busy: bool,
    hits: &mut Vec<Hit>,
) -> u16 {
    editor_mount_inner(frame, body, rect, scroll, follow, focus, busy, hits, None)
}

pub(super) fn editor_mount_scene(
    frame: &mut Frame,
    body: Body,
    rect: Rect,
    scroll: &mut u16,
    follow: &mut bool,
    focus: Field,
    busy: bool,
    hits: &mut Vec<Hit>,
    scene: &mut super::graphics::Scene,
) -> u16 {
    editor_mount_inner(
        frame,
        body,
        rect,
        scroll,
        follow,
        focus,
        busy,
        hits,
        Some(scene),
    )
}

fn editor_mount_inner(
    frame: &mut Frame,
    body: Body,
    rect: Rect,
    scroll: &mut u16,
    follow: &mut bool,
    focus: Field,
    busy: bool,
    hits: &mut Vec<Hit>,
    scene: Option<&mut super::graphics::Scene>,
) -> u16 {
    let maximum = body.height.saturating_sub(rect.height);
    if *follow {
        if let Some((_, field)) = body.fields.iter().find(|(field, _)| *field == focus) {
            if field.y < *scroll {
                *scroll = field.y;
            }
            if field.bottom() > scroll.saturating_add(rect.height) {
                *scroll = field.bottom().saturating_sub(rect.height);
            }
            if field.height > rect.height {
                if let Some((_, y)) = body.cursor {
                    if y < *scroll {
                        *scroll = y;
                    }
                    if y >= scroll.saturating_add(rect.height) {
                        *scroll = y.saturating_add(1).saturating_sub(rect.height);
                    }
                } else if let Some(hit) = body.hits.iter().find(|hit| match hit.target {
                    Target::Field(target) | Target::Arrow(target, _) => target == focus,
                    Target::TaskKind(_) => focus == Field::Mode,
                    _ => false,
                }) {
                    *scroll = hit.rect.bottom().saturating_sub(rect.height).max(field.y);
                } else {
                    *scroll = field.y;
                }
            }
        }
        *follow = false;
    }
    *scroll = (*scroll).min(maximum);
    for y in 0..rect.height {
        for x in 0..rect.width {
            if y + *scroll < body.height {
                frame.buffer_mut()[(rect.x + x, rect.y + y)] =
                    body.buffer[(x, y + *scroll)].clone();
            }
        }
    }
    if let Some(scene) = scene {
        scene.clip = body.buffer.area;
        scene.buttons = body.scene.buttons;
        scene.set_transform(super::graphics::GraphTransform {
            viewport: rect,
            scale: 1.0,
            offset_x: 0.0,
            offset_y: -f64::from(*scroll),
        });
    }
    let clip = Rect::new(0, *scroll, rect.width, rect.height);
    for hit in body.hits {
        let visible = clipped_to(hit.rect, clip);
        if visible.width == 0 || visible.height == 0 {
            continue;
        }
        let content = clipped_to(hit.content, clip);
        let mut target = hit.target;
        if let Target::Input { first_row, .. } = &mut target {
            *first_row += (visible.y - hit.rect.y) as usize;
        }
        let translate = |r: Rect| {
            Rect::new(
                rect.x + r.x,
                rect.y + r.y.saturating_sub(*scroll),
                r.width,
                r.height,
            )
        };
        hits.push(Hit {
            rect: translate(visible),
            content: translate(content),
            target,
        });
    }
    if let Some((x, y)) = body.cursor {
        if y >= *scroll && y < scroll.saturating_add(rect.height) && !busy {
            frame.set_cursor_position((rect.x + x, rect.y + y - *scroll));
        }
    }
    maximum
}

/// Keep the counter clipped by the same width budget as `menu_label`.
pub(super) fn editor_label(buffer: &mut Buffer, row: Rect, label: &str, style: Style) {
    let (name, count) = label.split_once(": ").unwrap_or((label.trim_end_matches(':'), ""));
    Line::styled(name, style).render(row, buffer);
    if !count.is_empty() && count.width() < usize::from(row.width) {
        Line::styled(count, normal().fg(MAUVE)).right_aligned().render(row, buffer);
    }
}

fn label(form: &Form, field: Field, available_width: u16) -> String {
    let (title, requirement) = match field {
        Field::Mode => return String::new(),
        Field::WorkspaceGoals if form.goals.as_ref().is_some_and(|g| g.completion.goals_locked) => ("Workspace Goals", Some("Read-only")),
        Field::WorkspaceGoals => ("Workspace Goals", None),
        Field::Title => ("Title", Some("Required")),
        Field::Description => ("Description", Some("Optional")),
        Field::Prerequisite => {
            return menu_label(
                "Prerequisites",
                Some("Optional"),
                Some((form.prerequisite_ids.len(), 64, "")),
                available_width,
            );
        }
        Field::LoopPattern => ("Loop Pattern", None),
        Field::EndCondition => ("End Condition", Some("Required")),
        Field::TimeLimit => ("Time Limit", None),
        Field::MaxIterations => ("Iteration Limit", None),
        Field::PollInterval => ("Poll Interval", None),
        Field::VerificationCommand => ("Verification Command", Some("Required")),
        Field::VerificationTimeout => ("Verification Timeout", None),
        Field::FallbackAgent => ("Fallback Agent", None),
        Field::FallbackModel => ("Fallback Model", Some("Required")),
        Field::EscalateAfterIterations => ("Escalation Threshold", None),
        Field::NativePlan => ("Native Plan (Todo / Subagents)", Some("Optional")),
        Field::SubagentSelect => ("Selected Child", None),
        Field::SubagentName => ("Child Name", Some("Required")),
        Field::SubagentRole => ("Exact OMP Role", Some("Required")),
        Field::SubagentTask => ("Child Assignment", Some("Required")),
        Field::TodoPhase => ("Selected Phase", None),
        Field::TodoPhaseTitle => ("Phase Title", Some("Required")),
        Field::TodoItem => ("Selected Item", None),
        Field::TodoItemContent => ("Item Content", Some("Required")),
        Field::TodoAssignment => ("Item Executor", None),
        Field::TodoInstructions => ("Execution Instructions", Some("Required")),
        Field::TodoAgent => ("Configured Specialist Role", None),
        Field::TodoModel => ("Exact Execution Model", None),
        Field::Tab => ("Tab", None),
        Field::Agent => ("Target agent", None),
        Field::ManagedAgent => ("Assigned agent", None),
        Field::TriggerMode => ("Trigger Mode", None),
        Field::Model if form.is_list_maker() => ("Orchestrator Model", None),
        Field::Model if form.has_checklist() || form.has_subagents() => ("Owning OMP Model", None),
        Field::Model => ("Model", None),
        Field::Usage => ("Planning Subagent Usage", None),
        Field::TaskPreference(kind) => {
            return menu_label(
                &format!("{} Preference", kind.label()),
                None,
                None,
                available_width,
            );
        }
        _ => return String::new(),
    };
    let counter = form.input(field).map(|input| {
        let (used, maximum, unit) = match field {
            Field::TodoPhaseTitle => (
                input.text.len(),
                herdr_trackr::types::MAX_TODO_PHASE_BYTES,
                "bytes",
            ),
            Field::TodoItemContent => (
                input.text.len(),
                herdr_trackr::types::MAX_TODO_ITEM_BYTES,
                "bytes",
            ),
            Field::TodoInstructions => (input.text.chars().count(), 5_000, "chars"),
            Field::SubagentName => (input.text.chars().count(), 32, "chars"),
            Field::SubagentRole => (input.text.chars().count(), 64, "chars"),
            Field::SubagentTask => (input.text.trim().chars().count(), 5_000, "chars"),
            _ => (input.expanded_len(), Form::maximum(field), ""),
        };
        (used, maximum, unit)
    });
    menu_label(title, requirement, counter, available_width)
}
pub(super) fn input_line(
    full_text: &str,
    line: &VisualLine,
    selection: Option<(usize, usize)>,
    elapsed_ms: u128,
) -> Line<'static> {
    user_text_line_with_context(
        full_text,
        &line.text,
        line.start,
        normal(),
        selection,
        elapsed_ms,
    )
}

/// Only registered image occurrences acquire identity styling; literal chip-like
/// prose is rendered by the ordinary input pipeline unchanged.
pub(super) fn registered_input_line(
    input: &super::input::Input,
    line: &VisualLine,
    selection: Option<(usize, usize)>,
    elapsed_ms: u128,
) -> Line<'static> {
    if input.atoms().is_empty() {
        return input_line(&input.text, line, selection, elapsed_ms);
    }
    let mut result = Vec::new();
    let mut start = line.start;
    for atom in input
        .atoms()
        .iter()
        .filter(|atom| atom.end > line.start && atom.start < line.end)
    {
        if start < atom.start {
            let end = atom.start.min(line.end);
            let part = VisualLine {
                text: line
                    .text
                    .chars()
                    .skip(start - line.start)
                    .take(end - start)
                    .collect(),
                start,
                end,
            };
            result.extend(input_line(&input.text, &part, selection, elapsed_ms).spans);
        }
        let atom_start = atom.start.max(line.start);
        let end = atom.end.min(line.end);
        let part = VisualLine {
            text: line
                .text
                .chars()
                .skip(atom_start - line.start)
                .take(end - atom_start)
                .collect(),
            start: atom_start,
            end,
        };
        let mut rendered = input_line(&input.text, &part, selection, elapsed_ms);
        for span in &mut rendered.spans {
            span.style = span
                .style
                .fg(super::composer::color(atom.id))
                .add_modifier(Modifier::BOLD);
        }
        result.extend(rendered.spans);
        start = end;
    }
    if start < line.end {
        let part = VisualLine {
            text: line.text.chars().skip(start - line.start).collect(),
            start,
            end: line.end,
        };
        result.extend(input_line(&input.text, &part, selection, elapsed_ms).spans);
    }
    Line::from(result)
}

fn field_height(
    form: &Form,
    field: Field,
    width: u16,
    available: u16,
    models: &[super::models::Model],
    loading: bool,
) -> u16 {
    if Form::is_action(field) {
        return 3;
    }
    if field == Field::TriggerMode {
        return 11;
    }
    if matches!(
        field,
        Field::Model | Field::FallbackModel | Field::TodoModel
    ) {
        return 4;
    }
    if field == Field::Mode {
        let tabs_height = 2 + FORM_TASK_KINDS
            .iter()
            .zip(task_tab_widths(width))
            .map(|(kind, tab_width)| {
                Paragraph::new(kind.label())
                    .wrap(Wrap { trim: false })
                    .line_count(tab_width.saturating_sub(2).max(1))
            })
            .max()
            .unwrap_or(1) as u16;
        tabs_height
            .saturating_add(task_kind_explanation_height(form.task_kind, width))
            .saturating_add(1)
    } else if Form::multiline(field) {
        let band = if field == Field::Description {
            super::composer::description_band_height(
                width,
                form.images.len(),
                form.image_positions_notice,
                !form.is_list_maker(),
            )
        } else {
            0
        };
        1 + band
            + form.input(field).map_or(0, |input| {
                input.presentation_height(
                    if form.is_list_maker() { 6 } else { 5 },
                    available.saturating_sub(1),
                )
            })
    } else if form.input(field).is_none() {
        let canonical = form.selector(field, models, loading).1;
        let detail_rows = if canonical.is_empty() {
            0
        } else {
            Paragraph::new(canonical)
                .wrap(Wrap { trim: false })
                .line_count(width.max(1))
                .min(u16::MAX as usize - 4) as u16
        };
        4_u16
            .saturating_add(detail_rows)
            .saturating_add(u16::from(detail_rows > 0))
    } else {
        4
    }
}

fn task_tab_widths(width: u16) -> [u16; 4] {
    let available = width.saturating_sub(3);
    let mut widths = FORM_TASK_KINDS.map(|kind| kind.label().width() as u16 + 2);
    let minimum = widths.iter().sum::<u16>();
    let extra = if available >= minimum {
        available - minimum
    } else {
        widths.fill(0);
        available
    };
    for (i, width) in widths.iter_mut().enumerate() {
        *width += extra / 4 + u16::from(i < usize::from(extra % 4));
    }
    widths
}

fn form_section(form: &Form, field: Field) -> Option<&'static str> {
    match field {
        Field::TriggerMode => Some("Workflow"),
        Field::LoopPattern => Some("Loop settings"),
        Field::NativePlan => Some("Plan"),
        Field::Tab => Some("Ask User routing"),
        Field::ManagedAgent => Some("Execution"),
        Field::Model if form.is_list_maker() => Some("Planning"),
        _ => None,
    }
}

fn task_kind_explanation_height(kind: TaskKind, width: u16) -> u16 {
    Paragraph::new(task_kind_explanation(kind))
        .wrap(Wrap { trim: false })
        .line_count(width.max(1))
        .max(1)
        .min(u16::MAX as usize) as u16
}

fn body(
    form: &Form,
    models: &[super::models::Model],
    loading: bool,
    width: u16,
    available: u16,
    hovered: Option<&MenuHover>,
    elapsed_ms: u128,
    busy: bool,
    pixel_graphics: bool,
) -> Body {
    let paired = width >= 88;
    let tab_width = width / 3;
    let mut content_height = 2_u16;
    let mut target_y = 0;
    let order = form.fields();
    let mut fields = Vec::with_capacity(order.len());
    for field in order {
        if matches!(field, Field::Save | Field::Cancel) {
            continue;
        }
        if form_section(form, field).is_some() {
            content_height = content_height.saturating_add(1);
        }
        let (x, y, w) = match field {
            Field::Tab if paired => {
                target_y = content_height;
                (0, target_y, tab_width)
            }
            Field::Agent if paired => (tab_width + 2, target_y, width - tab_width - 2),
            _ => (0, content_height, width),
        };
        let height = field_height(form, field, w, available, models, loading);
        let rect = Rect::new(x, y, w, height);
        content_height = content_height.max(rect.bottom());
        fields.push((field, rect));
    }
    let mut body = Body {
        buffer: Buffer::empty(Rect::new(0, 0, width.max(1), content_height.max(1))),
        hits: vec![],
        fields,
        cursor: None,
        height: content_height,
        scene: super::graphics::Scene::default(),
    };
    body.scene.enabled = pixel_graphics;
    let field_animation = |hovered, target: &Target, enabled| {
        menu_animation(hovered, target, enabled).map(|animation| {
            if !form.is_list_maker() && form.task_kind == TaskKind::Standard {
                MenuTextAnimation::TaskKind(TaskKind::Standard)
            } else {
                animation
            }
        })
    };
    let accent = form_focus_color(form);
    let status = if form.project_ready { GREEN } else { YELLOW };
    Line::from(vec![
        Span::styled("● ", normal().fg(status)),
        Span::raw(ellipsis(&form.inherited_context, usize::from(width.saturating_sub(2)))),
    ]).render(Rect::new(0, 0, width, 1), &mut body.buffer);
    for i in 0..body.fields.len() {
        let (field, Rect { x, y, width, height }) = body.fields[i];
        if let Some(section) = form_section(form, field) {
            Block::default()
                .borders(Borders::TOP)
                .border_style(normal().fg(MENU_DIVIDER))
                .title(Line::from(vec![Span::styled(section, normal().fg(accent)), Span::raw(" ")]))
                .render(Rect::new(0, y - 1, body.buffer.area.width, 1), &mut body.buffer);
        }
        if field == Field::Mode {
            let explanation_height = task_kind_explanation_height(form.task_kind, width);
            let tabs_y = y;
            let tabs_height = height.saturating_sub(explanation_height.saturating_add(1));
            let mut left = 0;
            for (index, (kind, tab_width)) in FORM_TASK_KINDS.into_iter().zip(task_tab_widths(width)).enumerate() {
                let text = kind.label();
                let rect = Rect::new(left, tabs_y, tab_width, tabs_height);
                left = rect.right().saturating_add(1);
                let selected = form.task_kind == kind;
                let target = Target::TaskKind(kind);
                let focused = !form.header_close && form.focus == field && form.focus_component == index as i8;
                let tab_hovered = !busy && (menu_target_is_hovered(hovered, &target) || focused);
                let (line, _) = task_kind_tab(text, kind, selected, tab_hovered, elapsed_ms);
                super::menu::buffer_scene_button(
                    &mut body.buffer,
                    &mut body.scene,
                    line,
                    rect,
                    ButtonState::new(focused, selected),
                    !busy,
                    false,
                    normal().fg(MENU_BORDER),
                    true,
                );
                let mut hit = Hit::boxed(rect, target);
                hit.content.height = hit
                    .content
                    .height
                    .min(Paragraph::new(text).line_count(hit.content.width.max(1)) as u16);
                body.hits.push(hit);
            }
            Paragraph::new(task_kind_explanation(form.task_kind))
                .style(normal().fg(task_kind_base(form.task_kind)))
                .wrap(Wrap { trim: false })
                .render(
                    Rect::new(0, tabs_y + tabs_height, width, explanation_height),
                    &mut body.buffer,
                );
            continue;
        }
        let focused = !form.header_close && field == form.focus;
        let title = label(form, field, width);
        let label_height = u16::from(!title.is_empty());
        if label_height > 0 {
            let row = Rect::new(x, y, width, 1);
            let style = if focused { normal().fg(accent) } else { form_label_style() };
            editor_label(&mut body.buffer, row, &title, style);
        }
        let selector = (form.input(field).is_none() && !Form::is_action(field)).then(|| {
            let (choice, detail, index, total) = form.selector(field, models, loading);
            if matches!(
                field,
                Field::Model | Field::FallbackModel | Field::TodoModel
            ) && !detail.is_empty()
            {
                let value = if models.iter().any(|model| model.selector == detail) {
                    detail
                } else {
                    format!("{detail} (unavailable)")
                };
                (value, String::new(), index, total)
            } else {
                (choice, detail, index, total)
            }
        });
        let detail_height = selector.as_ref().map_or(0, |(_, detail, _, _)| {
            if field == Field::TriggerMode {
                1
            } else if detail.is_empty() {
                0
            } else {
                Paragraph::new(detail.as_str())
                    .wrap(Wrap { trim: false })
                    .line_count(width.max(1))
                    .min(usize::from(
                        height.saturating_sub(label_height + MENU_CONTROL_HEIGHT),
                    )) as u16
            }
        });
        let image_band = if field == Field::Description {
            super::composer::description_band_height(
                width,
                form.images.len(),
                form.image_positions_notice,
                !form.is_list_maker(),
            )
        } else {
            0
        };
        let control = Rect::new(
            x,
            y.saturating_add(label_height),
            width,
            if selector.is_some() || field == Field::Title {
                MENU_CONTROL_HEIGHT
            } else {
                height
                    .saturating_sub(label_height)
                    .saturating_sub(image_band)
            },
        );
        if let Some((_, detail, _, _)) = &selector {
            let detail_y = control.bottom() + if field == Field::TriggerMode { 5 } else { 0 };
            let detail = if field == Field::TriggerMode {
                "Solid: FIFO · Dashed: Connection"
            } else {
                detail.as_str()
            };
            Paragraph::new(detail)
                .style(normal().fg(MUTED))
                .wrap(Wrap { trim: false })
                .render(
                    Rect::new(x, detail_y, width, detail_height),
                    &mut body.buffer,
                );
        }
        if let Some(input) = form.input(field) {
            let multiline = Form::multiline(field);
            let placeholder = match field {
                Field::Title => "What needs to happen?",
                Field::WorkspaceGoals => "Describe your goals, or leave blank to use goals inferred from existing tasks.",
                Field::Description => {
                    "Describe the work, any useful context, and the result you expect."
                }
                Field::EndCondition => {
                    "How will you know the loop is finished?"
                }
                Field::VerificationCommand => {
                    "Enter the exact command to run after every model turn…"
                }
                Field::SubagentName => "Unique name: start with a letter; ASCII letters and digits only",
                Field::SubagentRole => "Exact OMP role ID: letters, digits, underscores and hyphens",
                Field::SubagentTask => "What should this subagent do?",
                Field::TodoPhaseTitle => "Give this phase a unique title",
                Field::TodoItemContent => "Describe this item. Use unique text for each item in the plan.",
                Field::TodoInstructions => {
                    "What should the specialist do, and how should it check the result?"
                }
                _ => "OMP agent name",
            };
            editor_input(
                &mut body,
                input,
                field,
                control,
                focused && !input.resize_focused(),
                multiline,
                placeholder,
                elapsed_ms,
                true,
            );
            if focused && !form.editing {
                body.cursor = None;
            }
            if field == Field::Description {
                super::composer::draw_band(
                    &mut body.buffer,
                    Rect::new(0, control.bottom(), width, image_band),
                    &form.image_dimensions,
                    form.image_positions_notice,
                    !form.is_list_maker(),
                );
            }
        } else if Form::is_action(field) {
            let text = match field {
                Field::TogglePrerequisite => "Toggle Selected Prerequisite",
                Field::TodoAddPhase => "Add Phase + First Item",
                Field::TodoRemovePhase => "Remove Selected Phase + Its Items",
                Field::TodoAddItem => "Add Item to Selected Phase",
                Field::TodoRemoveItem => "Remove Selected Item",
                Field::SubagentAdd => "Add Subagent",
                Field::SubagentRemove => "Remove Selected Subagent",
                _ => unreachable!(),
            };
            let target = Target::Field(field);
            let enabled = !busy;
            let animation = field_animation(hovered, &target, enabled);
            super::menu::buffer_scene_button(
                &mut body.buffer,
                &mut body.scene,
                menu_control_line(text, Color::Reset, animation, elapsed_ms),
                control,
                ButtonState::new(focused, form.pressed_component == Some((field, 0))
                    || field == Field::TogglePrerequisite && form.prerequisite_toggled()),
                enabled,
                false,
                normal().fg(MENU_BORDER),
                false,
            );
            body.hits.push(Hit::boxed(control, target));
        } else {
            let [left, middle, right] = editor_selector(Rect::new(
                control.x,
                control.y,
                control.width,
                MENU_CONTROL_HEIGHT,
            ));
            let selector_enabled = !busy && form.enabled(field);
            let middle_target = Target::Field(field);
            let left_target = Target::Arrow(field, false);
            let right_target = Target::Arrow(field, true);
            for (control, label, target) in [
                (left, "‹", left_target.clone()),
                (right, "›", right_target.clone()),
            ] {
                super::menu::buffer_scene_button(
                    &mut body.buffer,
                    &mut body.scene,
                    menu_control_line(
                        label,
                        Color::Reset,
                        field_animation(hovered, &target, selector_enabled),
                        elapsed_ms,
                    ),
                    control,
                    ButtonState::new(focused, form.pressed_component == Some((
                        field, if matches!(target, Target::Arrow(_, true)) { 1 } else { -1 },
                    ))),
                    selector_enabled,
                    false,
                    normal().fg(MENU_BORDER),
                    false,
                );
            }
            if selector_enabled {
                body.hits.push(Hit::boxed(middle, Target::Field(field)));
                body.hits.push(Hit::boxed(left, left_target));
                body.hits.push(Hit::boxed(right, right_target));
            }
            let (choice, _, index, total) = selector.expect("selector field has a value");
            let locked_model = field == Field::Model && form.assignment().is_some();
            let counter = if locked_model || index == 0 || total < 2 {
                String::new()
            } else {
                format!(" ({index}/{total})")
            };
            let choice = if matches!(field, Field::Usage | Field::TaskPreference(_)) {
                format!("{}  {choice}", usage_track(index, total))
            } else {
                choice
            };
            let available = middle.width.saturating_sub(2 + counter.width() as u16) as usize;
            let text = if locked_model {
                format!(
                    "{} (locked)",
                    ellipsis(
                        form.model.as_deref().unwrap_or_default(),
                        available.saturating_sub(" (locked)".width()),
                    )
                )
            } else {
                format!("{}{}", ellipsis(&choice, available), counter)
            };
            super::menu::buffer_scene_button(
                &mut body.buffer,
                &mut body.scene,
                menu_control_line(
                    &text,
                    Color::Reset,
                    field_animation(hovered, &middle_target, selector_enabled && !focused),
                    elapsed_ms,
                ),
                middle,
                focused && selector_enabled,
                selector_enabled,
                false,
                normal().fg(MENU_BORDER),
                false,
            );
        }
    }
    body
}

fn trigger_diagram(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    viewport: Rect,
    origin_y: i32,
    mode: herdr_trackr::types::TaskTriggerMode,
    color: Color,
) {
    use super::graphics::{Departure, GraphTransform};
    if viewport.is_empty() {
        return;
    }
    let width = viewport.width * 2;
    let world = Rect::new(0, 0, width, 9);
    scene.clip = world;
    scene.output_clip = Some(viewport);
    let left = i32::from(width / 2) - 6;
    let right = left + 11;
    let center = mode.visual_sublane() as i32 * 3 + 1;
    if !scene.enabled {
        use ratatui::widgets::canvas::{Canvas, Line as CanvasLine, Rectangle};
        let top = f64::from(viewport.y) - f64::from(origin_y);
        frame.render_widget(
            Canvas::default()
                .x_bounds([0.0, f64::from(width)])
                .y_bounds([
                    9.0 - (top + f64::from(viewport.height)) * 2.0,
                    9.0 - top * 2.0,
                ])
                .paint(|context| {
                    for lane in 0..3 {
                        let y = lane * 3 + 1;
                        for x in 0..i32::from(width) - 1 {
                            let active = y == center;
                            if active && (left - 1..=right).contains(&x) {
                                continue;
                            }
                            let fifo = if x < left {
                                mode.fifo_entry()
                            } else {
                                mode.fifo_exit()
                            };
                            if !active || fifo || x % 4 < 2 {
                                context.draw(&CanvasLine {
                                    x1: f64::from(x),
                                    x2: f64::from(x + 1),
                                    y1: 8.5 - f64::from(y),
                                    y2: 8.5 - f64::from(y),
                                    color: if active { color } else { MENU_DIVIDER },
                                });
                            }
                        }
                    }
                    context.draw(&Rectangle {
                        x: f64::from(left),
                        y: 7.5 - f64::from(center),
                        width: 11.0,
                        height: 2.0,
                        color,
                    });
                    for x in [left - 1, i32::from(width) - 1] {
                        for dy in [-0.5, 0.5] {
                            context.draw(&CanvasLine {
                                x1: f64::from(x - 1),
                                x2: f64::from(x),
                                y1: 8.5 - f64::from(center) + dy,
                                y2: 8.5 - f64::from(center),
                                color,
                            });
                        }
                    }
                }),
            viewport,
        );
        return;
    }
    for lane in 0..3 {
        let y = lane * 3 + 1;
        for x in 0..i32::from(width) {
            let active = y == center;
            if active && (left..=right).contains(&x) {
                continue;
            }
            let fifo = if x < left {
                mode.fifo_entry()
            } else {
                mode.fifo_exit()
            };
            if !active || fifo || x % 3 != 1 {
                scene.cell(
                    x,
                    y,
                    "─",
                    if active { color } else { MENU_DIVIDER },
                    false,
                    Departure::None,
                );
            }
        }
    }
    for x in left + 1..right {
        scene.cell(x, center - 1, "─", color, false, Departure::None);
        scene.cell(x, center + 1, "─", color, false, Departure::None);
    }
    for (x, y, glyph) in [
        (left, center - 1, "╭"),
        (right, center - 1, "╮"),
        (left, center + 1, "╰"),
        (right, center + 1, "╯"),
        (left, center, "│"),
        (right, center, "│"),
        (left - 1, center, "▶"),
        (i32::from(width) - 1, center, "▶"),
    ] {
        scene.cell(x, y, glyph, color, false, Departure::None);
    }
    let mut buffer = scene.take_graph_buffer();
    buffer.resize(world);
    scene.set_graph(
        buffer,
        GraphTransform {
            viewport,
            scale: 0.5,
            offset_x: 0.0,
            offset_y: f64::from(origin_y - i32::from(viewport.y)),
        },
    );
}

fn form_view(frame: &mut Frame, app: &mut App, geometry: &mut Geometry) {
    let elapsed_ms = app.started.elapsed().as_millis();
    let hovered = app.menu_hovered.as_ref();
    geometry.form_stops = std::mem::take(&mut app.geometry.form_stops);
    geometry.form_stops.clear();
    let form = app.form.as_mut().expect("form exists");
    let orchestrate = form.task_id.is_none() && form.is_list_maker();
    let blocked = form.uncertain || form.validation().is_some();
    if !app.busy && !form.header_close {
        if form.focus == Field::Save && blocked {
            form.enter_field(Field::Cancel);
        } else if form.focus == Field::Model && !form.enabled(Field::Model) {
            form.enter_field(Field::ManagedAgent);
        }
    }
    let title_text = if form.is_list_maker() {
        "Orchestrate"
    } else {
        if form.task_id.is_some() {
            "Edit Task"
        } else {
            "New Task"
        }
    };
    // Titles retain the artwork of their opening action, never button animation.
    let title_icon = if form.is_list_maker() {
        super::graphics::IconKind::Orchestrate
    } else if form.task_id.is_some() {
        super::graphics::IconKind::Edit
    } else {
        super::graphics::IconKind::New
    };
    let inner = super::menu::editor_header(
        frame,
        &mut app.header_scene,
        Line::raw(title_text),
        Some(title_icon),
        Some(!app.busy),
    );
    let close = editor_close(frame.area());
    if !app.busy && !close.is_empty() {
        geometry.form_stops.push((FormStop::Close, close));
        if inner.height < 5 || inner.width < 18 {
            form.focus_stop(FormStop::Close);
        }
    }
    if inner.height == 0 || inner.width == 0 {
        return;
    }
    if inner.height < 5 || inner.width < 18 {
        frame.render_widget(
            Paragraph::new("Ctrl+S Save · Esc Cancel\nEnlarge the terminal to edit.")
                .style(normal().fg(MAUVE))
                .wrap(Wrap { trim: false }),
            inner,
        );
        return;
    }
    let error = form.error.as_str();
    let pending = if app.busy && form.is_list_maker() {
        "Planning and checking tasks…"
    } else if app.busy && form.uses_model() {
        "Saving the task and assigning its agent and model…"
    } else if app.busy {
        "Saving…"
    } else {
        ""
    };
    let focus = form.stop();
    let hint = if app.busy {
        "Esc Cancel"
    } else if matches!(focus, FormStop::Resize(_)) && form.editing {
        "↑/↓ Resize · Enter Finish · Ctrl+E Expand · Esc Cancel"
    } else if inner.width < 54 {
        "Ctrl+S Save · Esc Cancel"
    } else if Form::multiline(form.focus) && inner.width >= 80 {
        if form.input(form.focus).is_some_and(|input| input.expanded) {
            "Tab Focus · Ctrl+E Retract · Alt+↑/↓ Resize · Ctrl+S Save · Esc Cancel"
        } else {
            "Tab Focus · Ctrl+E Expand · Alt+↑/↓ Resize · Ctrl+S Save · Esc Cancel"
        }
    } else if inner.width < 86 {
        "Tab Focus · Enter Select · Ctrl+S Save · Esc Cancel"
    } else {
        "Arrows Focus · Shift←/→ Adjust · Enter Select · Ctrl+S Save · Esc Cancel"
    };
    let (feedback, color) = if !error.is_empty() {
        (error, RED)
    } else if !pending.is_empty() {
        (pending, MUTED)
    } else if form.uses_model() && !app.model_error.is_empty() {
        ("Models unavailable. Check OMP sign-in and run `omp models` in this workspace.", YELLOW)
    } else {
        ("", MUTED)
    };
    let footer_text = Paragraph::new(feedback).style(normal().fg(color)).wrap(Wrap { trim: false });
    let save_label = if form.task_id.is_some() {
        "Save Changes"
    } else if orchestrate {
        "Orchestrate"
    } else {
        match form.task_kind {
            TaskKind::AgenticLoop => "Create Agentic Loop",
            TaskKind::PromptUserToCompleteTask => "Create Prompt User to Complete Task",
            TaskKind::AskUser => "Create Ask User",
            TaskKind::Standard => "Create Task",
        }
    };
    let footer_layout = super::menu::editor_footer(inner, save_label, feedback, hint);
    let compact = footer_layout.compact;
    let body_rect = if let Some(goals) = &form.goals {
        completion_entry(frame, &mut geometry.hits, footer_layout.body, &goals.completion)
    } else { footer_layout.body };
    geometry.body = body_rect;
    geometry.description_width = body_rect.width.saturating_sub(2) as usize;
    let body = body(
        form,
        &app.models,
        app.models_loading,
        body_rect.width,
        body_rect.height,
        hovered,
        elapsed_ms,
        app.busy,
        app.form_scene.enabled,
    );
    // Use the same uncut control boxes that feed the mouse hit map. Put the
    // fixed footer below the full sheet so arrows can reveal offscreen rows.
    if !app.busy {
        if !body_rect.is_empty() {
            for hit in &body.hits {
                let mut rect = hit.rect;
                let stop = match hit.target {
                    Target::TaskKind(kind) => FormStop::Kind(kind),
                    Target::Field(field) => {
                        // Arrow/value/arrow is a single keyboard stop within its column.
                        if matches!(field, Field::Tab | Field::Agent) {
                            let (_, column) = body.fields.iter().find(|(f, _)| *f == field).unwrap();
                            rect.x = column.x;
                            rect.width = column.width;
                        } else {
                            rect.x = 0;
                            rect.width = body_rect.width;
                        }
                        FormStop::Field(field)
                    }
                    Target::ResizeInput(field) => {
                        if form.follow_focus && focus == FormStop::Resize(field) {
                            form.scroll = form.scroll.min(rect.y)
                                .max(rect.bottom().saturating_sub(body_rect.height));
                            form.follow_focus = false;
                        }
                        FormStop::Resize(field)
                    }
                    _ => continue,
                };
                rect.x = rect.x.saturating_add(body_rect.x);
                rect.y = rect.y.saturating_add(body_rect.y);
                if !rect.is_empty() {
                    geometry.form_stops.push((stop, rect));
                }
            }
        }
        for (field, mut rect) in [(Field::Save, footer_layout.save), (Field::Cancel, footer_layout.cancel)] {
            if !rect.is_empty() && !(field == Field::Save && blocked) {
                rect.y = rect.y.saturating_add(body.height.saturating_sub(body_rect.height));
                geometry.form_stops.push((FormStop::Field(field), rect));
            }
        }
    }
    let trigger_y = body
        .fields
        .iter()
        .find(|(field, _)| *field == Field::TriggerMode)
        .map(|(_, rect)| i32::from(rect.y) + 1 + i32::from(MENU_CONTROL_HEIGHT));
    geometry.body_height = body.height;
    let maximum = editor_mount_scene(
        frame,
        body,
        body_rect,
        &mut form.scroll,
        &mut form.follow_focus,
        form.focus,
        app.busy,
        &mut geometry.hits,
        &mut app.form_scene,
    );
    if let Some(trigger_y) = trigger_y {
        let y = i32::from(body_rect.y) + trigger_y - i32::from(form.scroll);
        let top = y.max(i32::from(body_rect.y));
        let bottom = (y + 5).min(i32::from(body_rect.bottom()));
        if bottom > top {
            trigger_diagram(
                frame,
                &mut app.connections.scene,
                Rect::new(
                    body_rect.x,
                    top as u16,
                    body_rect.width.min(30),
                    (bottom - top) as u16,
                ),
                y,
                form.trigger_mode,
                form_focus_color(form),
            );
        }
    }
    geometry.dynamic_text_visible = geometry.hits.iter().any(|hit| {
        let Target::Input {
            field,
            lines,
            first_row,
            left,
        } = &hit.target
        else {
            return false;
        };
        form.input(*field).is_some_and(|input| {
            visible_input_lines_have_orchestrate(
                &input.text,
                lines,
                *first_row,
                hit.content.height as usize,
                *left,
                hit.content.width as usize,
                (form.focus == *field).then(|| input.selection()).flatten(),
            )
        })
    });
    let scrollbar_rect = Rect::new(
        body_rect.right() + 1,
        body_rect.y,
        1,
        body_rect.height,
    );
    if maximum > 0 {
        editor_scrollbar(frame, scrollbar_rect, maximum, form.scroll);
    }
    if !footer_layout.divider.is_empty() {
        frame.render_widget(
            Block::default()
                .borders(Borders::TOP)
                .border_style(normal().fg(MENU_DIVIDER)),
            footer_layout.divider,
        );
    }
    frame.render_widget(footer_text, footer_layout.text);
    if app.header_scene.enabled {
        super::keycaps::draw_scene_hint(frame, &mut app.header_scene, footer_layout.hint, hint);
    } else {
        super::keycaps::draw_hint(frame, footer_layout.hint, hint);
    }
    let save = footer_layout.save;
    let cancel = footer_layout.cancel;
    let save_target = Target::Save;
    let save_focused = !form.header_close && form.focus == Field::Save;
    let orchestrate_base = orchestrate_accent();
    let task_action_kind = (!orchestrate
        && (form.task_id.is_none() || form.task_kind == TaskKind::Standard))
        .then_some(form.task_kind);
    if app.busy && orchestrate && !blocked {
        super::menu::scene_button(
            frame,
            &mut app.header_scene,
            busy_orchestrate_line(save_label, elapsed_ms, compact),
            save,
            save_focused,
            false,
            compact,
        );
    } else {
        let color = if blocked {
            PLACEHOLDER
        } else if orchestrate {
            orchestrate_base
        } else if let Some(kind) = task_action_kind {
            task_kind_base(kind)
        } else {
            GREEN
        };
        let animation = form_save_animation(hovered, app.busy, blocked, compact, orchestrate)
            .map(|animation| task_action_kind.map_or(animation, MenuTextAnimation::TaskKind));
        task_footer_button(frame, &mut app.header_scene, save, save_label, color, animation,
            elapsed_ms, save_focused, !app.busy && !blocked, compact);
    }
    let cancel_target = Target::Cancel;
    let cancel_focused = !form.header_close && form.focus == Field::Cancel;
    task_footer_button(frame, &mut app.header_scene, cancel, "Cancel", cancel_colors(false).0,
        form_menu_animation(hovered, &cancel_target, app.busy, false, compact),
        elapsed_ms, cancel_focused, !app.busy, compact);
    geometry.hits.push(Hit::boxed(save, save_target));
    geometry.hits.push(Hit::boxed(cancel, cancel_target));
}

fn task_footer_button(frame: &mut Frame, scene: &mut super::graphics::Scene, rect: Rect,
    label: &str, color: Color, animation: Option<MenuTextAnimation>, elapsed_ms: u128,
    focused: bool, enabled: bool, compact: bool) {
    super::menu::scene_button(frame, scene, menu_control_line(label, color, animation, elapsed_ms),
        rect, focused, enabled, compact);
}

fn busy_orchestrate_line(text: &str, elapsed_ms: u128, compact: bool) -> Line<'_> {
    if compact {
        Line::from(Span::styled(text, normal().fg(orchestrate_accent())))
    } else {
        orchestrate_line(text, elapsed_ms)
    }
}

fn deletion(frame: &mut Frame, app: &mut App, geometry: &mut Geometry) {
    let elapsed_ms = app.started.elapsed().as_millis();
    let inner = super::menu::editor_header(
        frame,
        &mut app.header_scene,
        Line::raw("Delete Task"),
        Some(super::graphics::IconKind::Delete),
        None,
    );
    let task = app
        .deleting
        .as_ref()
        .and_then(|id| app.tasks.iter().find(|task| task.id.to_string() == *id));
    let title = task
        .map(|task| task.title.as_str())
        .unwrap_or("Selected task");
    let mut question = vec![Span::raw("Delete “")];
    if task.is_some() {
        question.extend(user_text_line(title, normal(), elapsed_ms).spans);
    } else {
        question.push(Span::raw(title));
    }
    question.push(Span::raw("”?"));
    let hint = "←→ focus · Enter activates · Y deletes · Esc / N cancels";
    let hint_rows = super::keycaps::hint_rows(hint, inner.width);
    let layout = super::menu_layout::action_bar(inner, 0, hint_rows, 2);
    let message = layout.body;
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(question),
            Line::from("This cannot be undone. If this task is running and shares an agent, finish or stop the run first. Otherwise, Trackr cancels this task's run before deleting it. Shared agents and unrelated work are unaffected. Trackr cancels pending routing decisions for this task without answering, choosing or following a route. History is kept. Cancelling routing pauses playback until you press Play. Deletion waits for Trackr to confirm routing cleanup."),
        ])
        .wrap(Wrap { trim: false }),
        message,
    );
    if !layout.divider.is_empty() {
        frame.render_widget(
            Block::default()
                .borders(Borders::TOP)
                .border_style(normal().fg(MENU_DIVIDER)),
            layout.divider,
        );
    }
    if app.header_scene.enabled {
        super::keycaps::draw_scene_hint(frame, &mut app.header_scene, layout.hints, hint);
    } else {
        super::keycaps::draw_hint(frame, layout.hints, hint);
    }
    let delete = Rect::new(
        layout.actions.x,
        layout.actions.y,
        layout.actions.width / 2,
        layout.actions.height,
    );
    let cancel = Rect::new(
        delete.right(),
        layout.actions.y,
        layout.actions.width.saturating_sub(delete.width),
        layout.actions.height,
    );
    if delete.is_empty() && !cancel.is_empty() { app.menu_focus = 1; }
    let delete_target = Target::ConfirmDelete;
    let delete_label = if app.busy { "Deleting…" } else { "Delete" };
    super::menu::scene_button(
        frame,
        &mut app.header_scene,
        menu_control_line(
            delete_label,
            RED,
            menu_animation(app.menu_hovered.as_ref(), &delete_target, !app.busy),
            elapsed_ms,
        ),
        delete,
        app.menu_focus == 0,
        !app.busy,
        false,
    );
    let cancel_target = Target::CancelDelete;
    super::menu::scene_button(
        frame,
        &mut app.header_scene,
        menu_control_line(
            "Cancel",
            cancel_colors(false).0,
            menu_animation(app.menu_hovered.as_ref(), &cancel_target, !app.busy),
            elapsed_ms,
        ),
        cancel,
        app.menu_focus == 1,
        !app.busy,
        false,
    );
    if !app.busy {
        geometry.hits.push(Hit::boxed(delete, delete_target));
        geometry.hits.push(Hit::boxed(cancel, cancel_target));
    }
    geometry.dynamic_text_visible = buffer_rect_contains_magic(frame.buffer_mut(), message);
}

fn task_row_height(task: &herdr_trackr::types::Task) -> usize {
    1 + usize::from(loop_card_limits(task).is_some()) * 2
        + usize::from(subagent_count(task).is_some())
        + if task.task_kind == TaskKind::Standard {
            task.subtasks.len()
        } else {
            0
        }
}

pub(super) fn checklist_has_phases(checklist: super::todos::Checklist<'_>) -> bool {
    checklist.len() > 0
}

fn checklist_chevron(expanded: bool) -> &'static str {
    if expanded { "⌄" } else { "›" }
}

/// The disclosure occupies the existing leading title cell, never a separate row.
fn paint_checklist_chevron(
    target: &mut Buffer,
    header: Rect,
    expanded: bool,
    color: Color,
    hovered: bool,
) -> Rect {
    let rect = Rect::new(
        header.x,
        header.y,
        header.width.min(1),
        header.height.min(1),
    );
    if !rect.is_empty() {
        let style = normal().fg(color).bg(target[(rect.x, rect.y)].bg);
        target[(rect.x, rect.y)]
            .set_symbol(checklist_chevron(expanded))
            .set_style(if hovered {
                style.add_modifier(Modifier::BOLD)
            } else {
                style
            });
    }
    rect
}

#[derive(Clone, Copy)]
enum ChecklistBranch {
    Phase {
        continues: bool,
    },
    Item {
        phase_continues: bool,
        item_continues: bool,
        completed: bool,
    },
    Content {
        phase_continues: bool,
        item_continues: bool,
    },
}

impl ChecklistBranch {
    fn indent(self) -> u16 {
        match self {
            Self::Phase { .. } => 2,
            Self::Item { .. } | Self::Content { .. } => 6,
        }
    }
}

fn checklist_blocks(
    checklist: super::todos::Checklist<'_>,
    mut block: impl FnMut(&str, Color, ChecklistBranch),
) {
    for phase_index in 0..checklist.len() {
        let phase = checklist.phase(phase_index);
        let phase_continues = phase_index + 1 < checklist.len();
        block(
            &todo_phase_heading(phase_index, phase),
            DAG_NATIVE,
            ChecklistBranch::Phase {
                continues: phase_continues,
            },
        );
        for index in 0..phase.len() {
            let item = phase.item(index);
            let item_continues = index + 1 < phase.len();
            block(
                &format!("{} · {}", todo_item_number(phase_index, index), item.status),
                todo_status_color(item.status),
                ChecklistBranch::Item {
                    phase_continues,
                    item_continues,
                    completed: item.status == "completed",
                },
            );
            let content_branch = ChecklistBranch::Content {
                phase_continues,
                item_continues,
            };
            block(item.content, DAG_NEUTRAL, content_branch);
            if let Some(blocker) = item.blocker {
                block("Blocker:", RED, content_branch);
                block(blocker, RED, content_branch);
            }
        }
    }
}

fn checklist_height(checklist: super::todos::Checklist<'_>, width: u16) -> usize {
    let mut rows = 0usize;
    checklist_blocks(checklist, |text, _, branch| {
        rows = rows.saturating_add(
            Paragraph::new(text)
                .wrap(Wrap { trim: false })
                .line_count(width.saturating_sub(2 + branch.indent()).max(1))
                .max(1),
        );
    });
    rows
}

fn paint_kanban_checklist(
    target: &mut Buffer,
    area: Rect,
    checklist: super::todos::Checklist<'_>,
    scroll: usize,
) {
    // The parent label starts two cells after its disclosure/selection position.
    let inset = 2.min(area.width.saturating_sub(1));
    let area = Rect::new(area.x + inset, area.y, area.width - inset, area.height);
    let mut row = 0usize;
    let end = scroll.saturating_add(usize::from(area.height));
    checklist_blocks(checklist, |text, color, branch| {
        let indent = branch.indent().min(area.width.saturating_sub(1));
        let width = area.width.saturating_sub(indent).max(1);
        let paragraph = Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .style(normal().fg(color));
        let height = paragraph.line_count(width).max(1);
        let start = row.max(scroll);
        let bottom = row.saturating_add(height).min(end);
        if bottom > start {
            for y in area.y + (start - scroll) as u16..area.y + (bottom - scroll) as u16 {
                let first = row >= scroll && y == area.y + (row - scroll) as u16;
                let (phase_continues, item_continues) = match branch {
                    ChecklistBranch::Phase { continues } => (continues, false),
                    ChecklistBranch::Item {
                        phase_continues,
                        item_continues,
                        ..
                    }
                    | ChecklistBranch::Content {
                        phase_continues,
                        item_continues,
                    } => (phase_continues, item_continues),
                };
                let guide_style = normal().fg(MUTED).add_modifier(Modifier::DIM);
                for (x, continues) in [(0, phase_continues), (2, item_continues)] {
                    if continues && x < indent {
                        target[(area.x + x, y)]
                            .set_symbol("│")
                            .set_style(guide_style);
                    }
                }
                if first {
                    let junction = match branch {
                        ChecklistBranch::Phase { continues } => Some((0, continues)),
                        ChecklistBranch::Item {
                            item_continues,
                            completed,
                            ..
                        } => {
                            if area.width > 4 {
                                target[(area.x + 4, y)]
                                    .set_symbol(if completed { "☑" } else { "☐" })
                                    .set_style(normal().fg(color));
                            }
                            Some((2, item_continues))
                        }
                        ChecklistBranch::Content { .. } => None,
                    };
                    if let Some((x, continues)) = junction {
                        if x < indent {
                            target[(area.x + x, y)]
                                .set_symbol(if continues { "├" } else { "└" })
                                .set_style(guide_style);
                        }
                        if x + 1 < indent {
                            target[(area.x + x + 1, y)]
                                .set_symbol("─")
                                .set_style(guide_style);
                        }
                    }
                }
            }
            paragraph.scroll(((start - row) as u16, 0)).render(
                Rect::new(
                    area.x + indent,
                    area.y + (start - scroll) as u16,
                    width,
                    (bottom - start) as u16,
                ),
                target,
            );
        }
        row = row.saturating_add(height);
    });
}

pub(super) fn kanban_row_height(
    task: &Task,
    projection: &super::todos::Projection,
    area: Rect,
) -> usize {
    let base = task_row_height(task);
    let Some(checklist) = projection
        .checklist(task)
        .filter(|checklist| checklist_has_phases(*checklist))
    else {
        return base;
    };
    (base
        + if projection.expanded(task) {
            checklist_height(checklist, area.width)
        } else {
            0
        })
    .min(usize::from(area.height))
    .max(1)
}

fn subtask_suffix(mut index: usize) -> String {
    let mut suffix = String::new();
    loop {
        suffix.insert(0, (b'a' + (index % 26) as u8) as char);
        if index < 26 {
            return suffix;
        }
        index = index / 26 - 1;
    }
}

fn usage_track(index: usize, total: usize) -> String {
    (1..=total)
        .map(|position| if position == index { "●" } else { "○" })
        .collect::<Vec<_>>()
        .join("─")
}

pub(super) fn clipped_text(text: &str, width: usize) -> String {
    text_prefix(text, width).to_owned()
}

pub(super) fn text_prefix(text: &str, width: usize) -> &str {
    if text.len() <= width { return text; }
    let mut used = 0_usize;
    for (start, grapheme) in UnicodeSegmentation::grapheme_indices(text, true) {
        let size = grapheme.width();
        if used.saturating_add(size) > width {
            return &text[..start];
        }
        used = used.saturating_add(size);
    }
    text
}

pub(super) fn ellipsis(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut result = String::new();
    let mut used = 0;
    for grapheme in UnicodeSegmentation::graphemes(text, true) {
        let size = grapheme.width();
        if used + size >= width {
            break;
        }
        result.push_str(grapheme);
        used += size;
    }
    result.push('…');
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use herdr_trackr::types::ExecutionState;

    #[test]
    fn hover_box_ansi_keeps_corner_backgrounds_but_replaces_the_interior() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut terminal = Terminal::new(TestBackend::new(15, 6)).unwrap();
        let mut scene = super::super::graphics::Scene::default();
        let mut rect = Rect::default();
        terminal.draw(|frame| {
            for cell in &mut frame.buffer_mut().content {
                cell.set_symbol("X").set_bg(Color::Blue).set_fg(Color::Green);
            }
            frame.buffer_mut()[(3, 2)].modifier.insert(Modifier::REVERSED);
            rect = hover_box(frame, Rect::new(2, 1, 1, 1), "abc", &mut 0, &mut scene).0;
        }).unwrap();
        assert_eq!(rect, Rect::new(3, 2, 5, 3));
        let buffer = terminal.backend().buffer();
        for (pos, glyph) in [((3, 2), "╭"), ((7, 2), "╮"), ((3, 4), "╰"), ((7, 4), "╯")] {
            let cell = &buffer[pos];
            assert_eq!(cell.symbol(), glyph);
            if pos == (3, 2) {
                assert!(cell.modifier.contains(Modifier::REVERSED));
                assert_eq!((cell.fg, cell.bg), (Color::Green, Color::DarkGray));
            } else {
                assert_eq!((cell.fg, cell.bg), (Color::DarkGray, Color::Blue));
            }
        }
        assert_eq!(buffer[(4, 3)].symbol(), "a");
        assert_eq!(buffer[(4, 3)].bg, Color::Reset);
        assert!(scene.buttons.is_empty());
    }

    #[test]
    fn hover_box_on_either_board_does_not_exclude_its_bounding_rectangle() {
        for board in [DashboardView::Kanban, DashboardView::Dag] {
            let mut app = animation_app();
            app.dashboard_view = board;
            app.connections.scene.enabled = true;
            app.menu_hovered = Some(MenuHover::UserPresence(UserMode::Afk));
            app.toolbar_selected = Some(ToolbarHover::Edit);
            let buffer = render_app(&mut app, 160, 50);
            let [tip] = app.usage_display.scene.buttons.as_slice() else {
                panic!("expected one hover perimeter");
            };
            assert_eq!(buffer[(tip.label.x, tip.label.y)].symbol(), "D");
            assert_eq!(app.toolbar_selected, Some(ToolbarHover::Edit));
            assert_eq!(app.connections.scene.native_text, tip.label);
            for scene in [&app.project_tabs_scene, &app.header_scene, &app.inspector.scene,
                &app.dag_labels_scene, &app.connections.scene] {
                assert!(scene.tab_exclusion.is_empty(), "would erase the graphic beneath the arc");
            }
            for (mode, description) in [
                (UserMode::Afk, "Deletes Ask User and Prompt User to Complete Task tasks when they reach execution."),
                (UserMode::Active, "Allows Ask prompts and task-completion requests."),
            ] {
                app.menu_hovered = Some(MenuHover::UserPresence(mode));
                let surface = render_app(&mut app, 160, 50);
                let area = app.usage_display.scene.buttons[0].label;
                let text = (area.y..area.bottom()).map(|y| {
                    (area.x..area.right()).map(|x| surface[(x, y)].symbol()).collect::<String>()
                }).collect::<Vec<_>>().join(" ");
                assert_eq!(text.split_whitespace().collect::<Vec<_>>().join(" "), description);
            }
            app.menu_hovered = Some(MenuHover::Toolbar(ToolbarHover::Delete));
            render_app(&mut app, 160, 50);
            assert!(app.usage_display.scene.buttons.is_empty());
        }
    }

    #[test]
    fn menu_label_clips_title_before_required_unit_counter() {
        let suffix = " (Required): 12/100 bytes";
        let width = (suffix.width() + "界…".width()) as u16;
        let label = menu_label("界界界", Some("Required"), Some((12, 100, "bytes")), width);

        assert_eq!(label, format!("界…{suffix}"));
        assert!(label.width() <= usize::from(width));
    }

    fn rendered_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn foregrounds(line: &Line<'_>) -> Vec<Color> {
        line.spans
            .iter()
            .map(|span| span.style.fg.expect("animated character foreground"))
            .collect()
    }
    fn channel_luminance(color: Color) -> u16 {
        match color {
            Color::DarkGray => 128,
            Color::Gray => 192,
            Color::White => 255,
            Color::Rgb(red, green, blue) => {
                (u16::from(red) + u16::from(green) + u16::from(blue)) / 3
            }
            _ => panic!("palette stop must have a defined RGB luminance"),
        }
    }
    fn luminance_span(colors: &[Color]) -> u16 {
        let luminances = colors
            .iter()
            .copied()
            .map(channel_luminance)
            .collect::<Vec<_>>();
        *luminances.iter().max().unwrap() - *luminances.iter().min().unwrap()
    }

    fn animation_app() -> App {
        let (work, _requests) = std::sync::mpsc::channel();
        let (update_sender, updates) = std::sync::mpsc::channel();
        let mut project = ready_project();
        project.id = herdr_trackr::types::DEFAULT_PROJECT_ID;
        let project_id = Some(project.id);
        App {
            tasks: Vec::new(),
            task_numbers: Default::default(),
            managed_agents: Vec::new(),
            roster: Default::default(),
            afk_deletions: Vec::new(),
            seen_afk_deletions: std::collections::HashMap::new(),
            ordering_version: 0,
            duplicate_selection: None,
            drop_selection: None,
            drag_snapshot_stale: false,
            task_drag: None,
            task_drag_scene: super::super::graphics::Scene::default(),
            dag_labels_scene: super::super::graphics::Scene::default(),
            project_tabs_scene: super::super::graphics::Scene::default(),
            project_tab_scroll: Default::default(),
            header_scene: super::super::graphics::Scene::default(),
            kanban_control_scene: super::super::graphics::Scene::default(),
            cell_metrics: None,
            form_scene: super::super::graphics::Scene::default(),
            popup_scene: super::super::graphics::Scene::default(),
            suppress_task_release: false,
            default_model: None,
            hierarchy: Default::default(),
            orchestrate_usage_policy: Default::default(),
            orchestrate_preferences: Default::default(),
            models: Vec::new(),
            models_loading: false,
            model_error: String::new(),
            todos: super::super::todos::State::default(),
            native_todos: super::super::todos::Projection::default(),
            task_graph: TaskGraphCache::default(),
            graph_lanes: Default::default(),
            connections: super::super::connection::State::default(),
            selected: [0; 3],
            offsets: [0; 3],
            column: 0,
            dashboard_view: DashboardView::Kanban,
            kanban_agent: None,
            dag_selected: 0,
            selection_hidden: false,
            hovered_task_id: None,
            dag_zoom: DAG_DEFAULT_ZOOM,
            dag_horizontal: false,
            dag_pan_x: 0,
            dag_pan_y: 0,
            dag_camera_request: DagCameraRequest::None,
            dag_zoom_wheel: None,
            dag_drag: None,
            detail_scroll: 0,
            inspector: super::super::inspector::State::default(),
            form: None,
            deleting: None,
            menu_focus: 0,
            dragging_input: None,
            queue: Default::default(),
            projects: vec![project],
            project_id,
            project_request: 0,
            project_loading: false,
            project_activity: std::collections::HashMap::new(),
            project_navigation: std::collections::HashMap::new(),
            project_connections: std::collections::HashMap::new(),
            project_action: None,
            project_context_origin: None,
            project_draft: Default::default(),
            project_goals: Default::default(),
            project_drafts: std::collections::HashMap::new(),
            project_creation: None,
            project_source: None,
            catalog_request: 0,
            project_watch_revision: None,
            project_watch_selection: None,
            project_watch_error: None,
            project_forms: std::collections::HashMap::new(),
            project_files: super::super::project_files::State::default(),
            project_activity_pending: false,
            project_membership_pending: false,
            interventions: Default::default(),
            usage_display: Default::default(),
            busy: false,
            cleanup_pending: None,
            screenshot_busy: false,
            forward_screenshot: |_| Ok(false),
            playback_ready: true,
            refresh_pending: false,
            hierarchy_pending: false,
            focus_sync: Default::default(),
            message: String::new(),
            geometry: Geometry::default(),
            started: std::time::Instant::now(),
            menu_hovered: None,
            hover_pointer: None,
            pressed_button: None,
            toolbar_selected: None,
            menu_repaint: std::time::Instant::now(),
            transition_started: [None; 3],
            last_poll: std::time::Instant::now(),
            work,
            updates,
            update_sender,
            clipboard: super::super::Clipboard::Memory(String::new()),
        }
    }

    #[test]
    fn inspector_wrapped_metadata_keeps_copy_and_scrolling_inside_fixed_controls() {
        use super::super::{
            Clipboard,
            inspector::{self, Action},
        };
        use crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::{Terminal, backend::TestBackend};

        for (width, height) in [(96, 24), (30, 40)] {
            let mut app = animation_app();
            let mut task = dag_task(0, TaskKind::Standard, Status::Todo, "Metadata wrapping");
            task.description = Some("Short description.".into());
            task.model =
                Some("provider/a-long-model-selector-that-wraps-in-the-metadata-column".into());
            task.space_name = Some("Workspace with a deliberately long visible name".into());
            let id = task.id.to_string();
            app.tasks = vec![task];
            let render = |app: &mut App| {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                let mut geometry = Geometry::default();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        inspector::draw(frame, app, area, &mut geometry);
                    })
                    .unwrap();
                app.geometry = geometry;
                terminal.backend().buffer().clone()
            };
            render(&mut app);
            let copy = app
                .geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::Dock(Action::CopyId)))
                .expect("wrapped metadata retains its copy control")
                .rect;
            inspector::mouse(
                &mut app,
                MouseEvent {
                    column: copy.x,
                    row: copy.y,
                    kind: MouseEventKind::Down(MouseButton::Left),
                    modifiers: KeyModifiers::NONE,
                },
            );
            assert!(matches!(&app.clipboard, Clipboard::Memory(value) if value == &id));
            let fixed = |app: &App| {
                app.geometry
                    .hits
                    .iter()
                    .filter_map(|hit| match &hit.target {
                        Target::Dock(action @ (Action::Tab(_) | Action::Edit)) => {
                            Some((action.clone(), hit.rect))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let before = fixed(&app);
            app.tasks[0].description = Some(format!(
                "{}LAST_DESCRIPTION_LINE",
                "Description line\n".repeat(40)
            ));
            render(&mut app);
            app.inspector.focused = true;
            assert!(inspector::key(
                &mut app,
                KeyEvent::new(KeyCode::End, KeyModifiers::NONE)
            ));
            let buffer = render(&mut app);
            assert!(app.detail_scroll > 0);
            assert_eq!(fixed(&app), before);
            let rendered = buffer
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(rendered.contains("LAST_DESCRIPTION_LINE"));
            for hit in &app.geometry.hits {
                if matches!(hit.target, Target::Dock(Action::CopyId | Action::Details)) {
                    assert!(app.inspector.body.contains((hit.rect.x, hit.rect.y).into()));
                    assert!(hit.rect.bottom() <= app.inspector.body.bottom());
                }
            }
        }
    }

    #[test]
    fn inspector_edit_stays_aligned_and_activity_keeps_its_filter() {
        use super::super::inspector::{self, Action, Tab};
        use crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::{Terminal, backend::TestBackend};

        for (width, height) in [(100, 10), (45, 9), (30, 5)] {
            for pixels in [false, true] {
                for tab in [Tab::Details, Tab::Connections, Tab::Activity] {
                    let mut app = animation_app();
                    app.tasks = vec![dag_task(
                        0,
                        TaskKind::Standard,
                        Status::Todo,
                        "Editable task",
                    )];
                    app.inspector.tab = tab;
                    app.inspector.scene.reset(pixels);
                    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                    let mut geometry = Geometry::default();
                    terminal
                        .draw(|frame| {
                            let area = frame.area();
                            inspector::draw(frame, &mut app, area, &mut geometry);
                        })
                        .unwrap();
                    app.geometry = geometry;
                    let rect_for = |action: Action| {
                        app.geometry
                            .hits
                            .iter()
                            .find_map(|hit| {
                                matches!(&hit.target, Target::Dock(value) if value == &action)
                                    .then_some(hit.rect)
                            })
                            .unwrap()
                    };
                    let edit = rect_for(Action::Edit);
                    let details = rect_for(Action::Tab(Tab::Details));
                    assert_eq!((edit.y, edit.height), (details.y, details.height));
                    assert_eq!(width - edit.right(), details.x);
                    let label: String = (edit.y..edit.bottom())
                        .flat_map(|y| (edit.x..edit.right()).map(move |x| (x, y)))
                        .map(|point| terminal.backend().buffer()[point].symbol())
                        .collect();
                    assert!(label.contains("Edit"));
                    for hit in &app.geometry.hits {
                        if matches!(hit.target, Target::Dock(Action::Tab(_))) {
                            assert!(hit.rect.intersection(edit).is_empty());
                        }
                    }
                    let click = |rect: Rect| MouseEvent {
                        column: rect.x + rect.width / 2,
                        row: rect.y + rect.height / 2,
                        kind: MouseEventKind::Down(MouseButton::Left),
                        modifiers: KeyModifiers::NONE,
                    };
                    if tab == Tab::Activity {
                        let filter = rect_for(Action::Filter);
                        assert!(filter.intersection(edit).is_empty());
                        assert!(inspector::mouse(&mut app, click(filter)));
                        assert!(app.inspector.modal());
                        assert!(app.form.is_none());
                        inspector::key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                    }
                    assert!(inspector::mouse(&mut app, click(edit)));
                    assert_eq!(app.form.as_ref().unwrap().title.text, "Editable task");
                    app.form = None;
                    app.tasks[0].execution_state = herdr_trackr::types::ExecutionState::Running;
                    let mut geometry = Geometry::default();
                    terminal
                        .draw(|frame| {
                            let area = frame.area();
                            inspector::draw(frame, &mut app, area, &mut geometry);
                        })
                        .unwrap();
                    assert!(
                        !geometry
                            .hits
                            .iter()
                            .any(|hit| { matches!(hit.target, Target::Dock(Action::Edit)) })
                    );
                }
            }
        }
    }

    #[test]
    fn inspector_tabs_select_in_compact_layouts_without_activating_context_or_separators() {
        use super::super::inspector::{self, Action, Tab};
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{Terminal, backend::TestBackend};

        // Full labels, abbreviated boxes, minimum boxes, one-row controls,
        // and the minimum width/height that can show all four icons.
        for (width, height) in [(100, 10), (45, 9), (17, 9), (15, 5), (9, 3)] {
            for pixels in [false, true] {
                let mut app = animation_app();
                app.inspector.scene.reset(pixels);
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                let mut geometry = Geometry::default();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        inspector::draw(frame, &mut app, area, &mut geometry);
                    })
                    .unwrap();
                app.geometry = geometry;
                let tab_rect = |tab| {
                    app.geometry
                        .hits
                        .iter()
                        .find_map(|hit| {
                            matches!(hit.target, Target::Dock(Action::Tab(value)) if value == tab)
                                .then_some(hit.rect)
                        })
                        .expect("enabled inspector tab remains selectable")
                };
                let details = tab_rect(Tab::Details);
                let connections = tab_rect(Tab::Connections);
                let activity = tab_rect(Tab::Activity);
                let row = details.y + details.height / 2;
                let gap = connections.x - details.right();
                let buffer = terminal.backend().buffer();
                for column in [
                    details.right() + gap / 2,
                    connections.right() + gap / 2,
                    activity.x - gap + gap / 2,
                ] {
                    assert_eq!(buffer[(column, row)].symbol(), "|");
                }
                let context = (connections.right()..activity.x)
                    .find(|column| buffer[(*column, row)].symbol() == "▤")
                    .expect("disabled Context remains visible");
                assert_eq!(buffer[(context, row)].fg, PLACEHOLDER);
                let mouse = |column, row, kind| MouseEvent {
                    column,
                    row,
                    kind,
                    modifiers: KeyModifiers::NONE,
                };
                for (tab, rect) in [
                    (Tab::Connections, connections),
                    (Tab::Activity, activity),
                    (Tab::Details, details),
                ] {
                    let column = rect.x + rect.width / 2;
                    inspector::mouse(&mut app, mouse(column, row, MouseEventKind::Moved));
                    assert_eq!(app.inspector.hovered_tab, Some(tab));
                    app.detail_scroll = 7;
                    assert!(inspector::mouse(
                        &mut app,
                        mouse(column, row, MouseEventKind::Down(MouseButton::Left)),
                    ));
                    assert_eq!(app.inspector.tab, tab);
                    assert!(app.inspector.focused);
                    assert_eq!(app.detail_scroll, 0);
                }
                // Include spacing and disabled borders, not just label cells.
                for column in
                    (details.right()..connections.x).chain(connections.right()..activity.x)
                {
                    for row in details.y..details.bottom() {
                        assert!(app.geometry.target(column, row).is_none());
                        inspector::mouse(&mut app, mouse(column, row, MouseEventKind::Moved));
                        assert_eq!(app.inspector.hovered_tab, None);
                        assert!(!inspector::mouse(
                            &mut app,
                            mouse(column, row, MouseEventKind::Down(MouseButton::Left)),
                        ));
                        assert_eq!(app.inspector.tab, Tab::Details);
                    }
                }
                inspector::action(&mut app, Action::Tab(Tab::Context));
                assert_eq!(app.inspector.tab, Tab::Details);
            }
        }
    }

    fn ready_project() -> herdr_trackr::types::Project {
        herdr_trackr::types::Project {
            id: uuid::Uuid::from_u128(1),
            name: "Project".into(),
            max_parallel_tasks: 1,
            max_agents: 16,
            workspace_binding: herdr_trackr::types::WorkspaceBinding {
                status: herdr_trackr::types::WorkspaceBindingStatus::Ready,
                workspace_id: Some("space".into()),
                cwd: Some("/tmp/project".into()),
                ..Default::default()
            },
        }
    }

    fn make_orchestrate_valid(form: &mut Form) {
        let goals = form.goals.as_mut().unwrap();
        goals.base = super::super::form::GoalsBase::Ready(4);
        goals.input = super::super::input::Input::new("Coordinate the work using the available agents.");
        form.model = Some("orchestrator-model".into());
        form.inherit_project(Some(&ready_project()));
        form.task_type_preferences.ask_user = 1;
    }

    fn set_elapsed(app: &mut App, elapsed_ms: u128) {
        app.started = std::time::Instant::now()
            - std::time::Duration::from_millis(
                u64::try_from(elapsed_ms).expect("test elapsed time fits in u64"),
            );
    }

    fn valid_new_form(kind: TaskKind) -> Form {
        let hierarchy = herdr_trackr::types::HerdrHierarchy {
            focused_agent_id: None,
            workspaces: vec![herdr_trackr::types::AvailableSpace {
                id: "space".into(),
                name: "Space".into(),
                endpoint: "http://127.0.0.1:7777".into(),
                server_incarnation: "test-incarnation".into(),
                native_durable_id: None,
            }],
            tabs: vec![herdr_trackr::types::AvailableTab {
                id: "tab".into(),
                workspace_id: "space".into(),
                name: "Tab".into(),
            }],
            panes: vec![herdr_trackr::types::AvailablePane {
                id: "pane".into(),
                workspace_id: "space".into(),
                tab_id: "tab".into(),
                name: "Pane".into(),
            }],
            agents: vec![herdr_trackr::types::AvailableAgent {
                id: "agent".into(),
                workspace_id: "space".into(),
                tab_id: "tab".into(),
                pane_id: "pane".into(),
                name: "Agent".into(),
                managed_agent_id: None,
                native_mutable: false,
                context_eligible: false,
                occupancy_id: None,
                native_session_file: None,
            }],
        };
        let mut form = Form::new(kind, None, None, hierarchy, &[]);
        form.title.text = "Ready".into();
        form.inherit_project(Some(&ready_project()));
        form.tabs.insert("space".into(), Some("tab".into()));
        form.agents.insert("tab".into(), Some("agent".into()));
        form.model = Some("model".into());
        form.end_condition.text = "Done".into();
        super::super::tests::assign_form_owner(&mut form);
        assert_eq!(form.validation(), None, "{kind:?}");
        form
    }

    fn boxed_hit(target: Target) -> Hit {
        Hit::boxed(Rect::new(0, 0, 20, 3), target)
    }

    fn centered_label_cells<'a>(
        buffer: &'a Buffer,
        area: Rect,
        label: &str,
    ) -> Vec<&'a ratatui::buffer::Cell> {
        let label_width = label.width() as u16;
        assert!(label_width <= area.width);
        let mut starts = (area.x..=area.right() - label_width).filter(|&start| {
            (start..start + label_width)
                .map(|x| buffer[(x, area.y)].symbol())
                .collect::<String>()
                == label
        });
        let start = starts
            .next()
            .expect("rendered row contains the exact label");
        assert!(
            starts.next().is_none(),
            "rendered row contains the exact label only once"
        );
        (start..start + label_width)
            .map(|x| &buffer[(x, area.y)])
            .collect()
    }

    fn label_cells_in_area<'a>(
        buffer: &'a Buffer,
        area: Rect,
        label: &str,
    ) -> Vec<&'a ratatui::buffer::Cell> {
        let width = label.width() as u16;
        for y in area.y..area.bottom() {
            for x in area.x..=area.right().saturating_sub(width) {
                let rendered = (x..x + width)
                    .map(|column| buffer[(column, y)].symbol())
                    .collect::<String>();
                if rendered == label {
                    return (x..x + width).map(|column| &buffer[(column, y)]).collect();
                }
            }
        }
        panic!("rendered area does not contain {label:?}");
    }

    fn render_app(app: &mut App, width: u16, height: u16) -> Buffer {
        use ratatui::{Terminal, backend::TestBackend};

        // Fixtures mutate the task list directly rather than receiving snapshots.
        app.task_numbers.take();
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn owner_header_filters_progress_counts_distinct_active_owners_and_keeps_plain_arrows() {
        let mut app = animation_app();
        app.connections.scene.enabled = true;
        app.tasks = [
            (41, Status::Todo),
            (41, Status::Doing),
            (41, Status::Done),
            (42, Status::Doing),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (owner, status))| {
            let mut task = dag_task(index, TaskKind::Standard, status, format!("Task {index}"));
            let agent = herdr_trackr::types::ManagedAgent {
                id: uuid::Uuid::from_u128(owner),
                project_id: task.project_id,
                name: format!("Owner {owner}"),
                model: "provider/model".into(),
                color: "#a6e3a1".into(),
                paused: false,
            };
            task.agent_id = Some(agent.id);
            task.assigned_agent = Some(agent);
            task
        })
        .collect();
        app.managed_agents = [41, 42, 43]
            .map(|owner| herdr_trackr::types::ManagedAgent {
                id: uuid::Uuid::from_u128(owner),
                project_id: app.project_id.unwrap(),
                name: format!("Owner {owner}"),
                model: "provider/model".into(),
                color: "#a6e3a1".into(),
                paused: false,
            })
            .to_vec();
        app.queue.active_task_ids = vec![app.tasks[0].id, app.tasks[1].id, app.tasks[3].id];
        app.set_kanban_agent(Some(super::super::KanbanAgent::Managed(
            uuid::Uuid::from_u128(41),
        )));
        let buffer = render_app(&mut app, 180, 60);
        let summary = buffer_row(&buffer, 3, 180);
        assert!(summary.contains("2 Active Agents"));
        assert!(summary.find("2 Active Agents").unwrap() < summary.find("33% complete").unwrap());
        assert!(summary.contains("To do 1 · Doing 1 · Done 1"));
        assert!(
            label_cells_in_area(&buffer, Rect::new(0, 3, 20, 1), "Owner 41")
                .iter()
                .all(|cell| cell.fg == Color::Rgb(166, 227, 161))
        );
        for target in [Target::KanbanAgentPrev, Target::KanbanAgent] {
            let hit = matching_hit(&app, |candidate| {
                std::mem::discriminant(candidate) == std::mem::discriminant(&target)
            });
            for x in hit.rect.x..hit.rect.right() {
                assert_eq!(buffer[(x, hit.rect.y)].bg, Color::Reset);
            }
            assert!(
                !app.header_scene
                    .buttons
                    .iter()
                    .any(|button| button.rect.intersects(hit.rect))
            );
        }
        app.focus_toolbar(ToolbarHover::Owner(0));
        for raster in [false, true] {
            app.connections.scene.enabled = raster;
            let surface = render_app(&mut app, 180, 60);
            let area = matching_hit(&app, |t| matches!(t, Target::KanbanAgentFocus)).rect;
            assert!(label_cells_in_area(&surface, area, "Owner 41 (provider/model)").iter().all(|c|
                c.fg == Color::Rgb(166, 227, 161) && c.bg == super::super::menu::FOCUSED_FILL
            ), "focused owner label loses identity (raster={raster})");
        }
        let agents = matching_hit(&app, |target| matches!(target, Target::Agents));
        let orchestrate = matching_hit(&app, |target| matches!(target, Target::ListMaker));
        assert_eq!(agents.rect.right(), orchestrate.rect.x);
        app.queue.usage.policy.enabled = true;
        app.queue.usage.windows = vec![herdr_trackr::usage::UsageWindow {
            provider: "provider".into(),
            account: "account".into(),
            scope: "scope".into(),
            window: herdr_trackr::usage::UsageWindowKind::Weekly,
            used_percent: 20.0,
            reset_at_ms: None,
            duration_ms: None,
            window_label: None,
            limit_label: None,
            reset_label: None,
            observed_at_ms: 0,
            blocking: false,
        }];
        let compact = render_app(&mut app, 80, 30);
        let summary = buffer_row(&compact, 3, 80);
        assert!(summary.contains("2 Active Agents"));
        assert!(summary.contains("33%"));
        assert!(summary.contains("To do 1 · Doing 1 · Done 1"));
        assert!(summary.contains("Usage +1"), "{summary}");
        app.set_kanban_agent(Some(super::super::KanbanAgent::Managed(
            uuid::Uuid::from_u128(43),
        )));
        let buffer = render_app(&mut app, 180, 60);
        let summary = buffer_row(&buffer, 3, 180);
        assert!(summary.contains("2 Active Agents"));
        assert!(summary.contains("0% complete"));
        assert!(summary.contains("To do 0 · Doing 0 · Done 0"));
        assert!(app.selected_task().is_none());
    }

    #[test]
    fn connection_only_omits_incoming_fifo_head_and_drop_but_keeps_outgoing_continuation() {
        for horizontal in [false, true] {
            let mut app = animation_app();
            app.dashboard_view = DashboardView::Dag;
            app.dag_horizontal = horizontal;
            app.tasks = (0..3)
                .map(|index| {
                    dag_task(
                        index,
                        TaskKind::Standard,
                        Status::Todo,
                        format!("Task {index}"),
                    )
                })
                .collect();
            app.tasks[1].trigger_mode = herdr_trackr::types::TaskTriggerMode::ConnectionOnly;
            let surface = render_app(&mut app, 240, 80);
            let layout = &app.task_graph.layout;
            let transform = DagTransform::new(
                dag_viewport(app.geometry.dag),
                layout,
                app.dag_pan_x,
                app.dag_pan_y,
                dag_scale(app.dag_zoom),
            );
            for (from, to) in [(0, 1), (1, 2)] {
                let route = dag_route_cells(
                    &dag_task_continuation(layout, layout.nodes[from], layout.nodes[to]).points,
                );
                let head = route.last().unwrap();
                let (x, y) = transform.screen_point(head.x, head.y);
                assert!(transform.contains_screen_point(x, y));
                assert_eq!(
                    surface[(x as u16, y as u16)].symbol() == head.symbol,
                    to == 2
                );
                assert_eq!(
                    app.geometry
                        .fifo_drop_hits
                        .iter()
                        .any(|(_, index)| *index == to),
                    to == 2
                );
            }
        }
    }

    #[test]
    fn native_observations_remain_selectable_without_fifo_edges_or_drop_targets() {
        let (mut app, _) = super::super::tests::app(false);
        app.form = None;
        let mut second = app.tasks[0].clone();
        second.id = uuid::Uuid::from_u128(2);
        app.tasks.extend([
            second,
            super::super::tests::observed_task(3),
            super::super::tests::observed_task(4),
        ]);
        app.dashboard_view = DashboardView::Dag;
        render_app(&mut app, 180, 60);
        assert!(
            app.geometry
                .fifo_drop_hits
                .iter()
                .any(|(_, index)| *index == 1)
        );
        assert!(
            app.geometry
                .fifo_drop_hits
                .iter()
                .all(|(_, index)| *index == 1)
        );
        for index in [2, 3] {
            assert!(
                app.geometry
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.target, Target::DagTask(i) if i == index))
            );
        }
        assert!(app.queue.active_task_ids.is_empty());
        assert_eq!(
            app.tasks
                .iter()
                .filter(|task| task.status == Status::Doing)
                .count(),
            2
        );
    }

    fn matching_hit(app: &App, matches: impl Fn(&Target) -> bool) -> Hit {
        app.geometry
            .hits
            .iter()
            .find(|hit| matches(&hit.target))
            .expect("rendered surface contains the target")
            .clone()
    }

    fn hit_label_cells<'a>(
        buffer: &'a Buffer,
        hit: &Hit,
        label: &str,
    ) -> Vec<&'a ratatui::buffer::Cell> {
        let area = if hit.content.width > 0 && hit.content.height > 0 {
            hit.content
        } else {
            hit.rect
        };
        centered_label_cells(
            buffer,
            Rect::new(
                area.x,
                area.y + area.height.saturating_sub(1) / 2,
                area.width,
                1,
            ),
            label,
        )
    }

    fn buffer_row(buffer: &Buffer, y: u16, width: u16) -> String {
        (0..width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    fn body_field(body: &Body, field: Field) -> Rect {
        body.fields
            .iter()
            .find_map(|(candidate, rect)| (*candidate == field).then_some(*rect))
            .expect("body contains requested field")
    }

    fn selector_component_colors(body: &Body, target: &Target) -> Vec<Color> {
        let hit = body
            .hits
            .iter()
            .find(|hit| {
                matches!(
                    (target, &hit.target),
                    (Target::Field(expected), Target::Field(actual)) if expected == actual
                ) || matches!(
                    (target, &hit.target),
                    (
                        Target::Arrow(expected_field, expected_next),
                        Target::Arrow(actual_field, actual_next),
                    ) if expected_field == actual_field && expected_next == actual_next
                )
            })
            .expect("body contains requested selector component");
        let y = hit.content.y + hit.content.height.saturating_sub(1) / 2;
        let colors = (hit.content.x..hit.content.right())
            .filter_map(|x| {
                let cell = &body.buffer[(x, y)];
                (!cell.symbol().trim().is_empty()).then_some(cell.fg)
            })
            .collect::<Vec<_>>();
        assert!(!colors.is_empty(), "selector component has visible glyphs");
        colors
    }

    fn interaction_task(
        kind: TaskKind,
        task_config: Option<TaskConfig>,
    ) -> herdr_trackr::types::Task {
        herdr_trackr::types::Task {
            agent_id: None,
            trigger_mode: herdr_trackr::types::TaskTriggerMode::Fifo,
            assigned_agent: None,
            execution_attempt: None,
            isolated_agent: false,
            id: uuid::Uuid::from_u128(7),
            project_id: herdr_trackr::types::DEFAULT_PROJECT_ID,
            title: "Human".into(),
            description: None,
            images: Vec::new(),
            prerequisite_ids: Vec::new(),
            blocked_by: Vec::new(),
            model: None,
            agent_binding: None,
            native_source: None,
            space_id: None,
            space_name: None,
            task_kind: kind,
            task_config,
            subtasks: Vec::new(),
            subagents: Vec::new(),
            loop_progress: None,
            elapsed_ms: None,
            status: Status::Doing,
            execution_state: ExecutionState::Idle,
            execution_activity: None,
            execution_error: None,
            execution_output: None,
            context_spaces: Vec::new(),
        }
    }

    fn dag_task(
        index: usize,
        kind: TaskKind,
        status: Status,
        title: impl Into<String>,
    ) -> herdr_trackr::types::Task {
        let mut task = interaction_task(kind, None);
        task.id = uuid::Uuid::from_u128(index as u128 + 1);
        task.title = title.into();
        task.status = status;
        task
    }

    #[test]
    fn blocked_kanban_caption_keeps_task_name_at_narrow_width() {
        let mut task = dag_task(0, TaskKind::Standard, Status::Todo, "Consumer");
        task.prerequisite_ids = vec![uuid::Uuid::from_u128(2)];
        task.blocked_by = task.prerequisite_ids.clone();
        let (_, caption) = kanban_parent_text(" ", 1, &task_card_text(&task), 26);
        assert!(
            caption.contains("Consumer"),
            "task identity must remain visible"
        );
        assert!(caption.contains("Blocked"), "readiness must remain visible");
    }

    #[test]
    fn afk_deletion_is_visible_but_never_actionable_and_expires_in_both_views() {
        use ratatui::{Terminal, backend::TestBackend};
        for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
            let mut app = animation_app();
            app.dashboard_view = dashboard;
            app.project_id = Some(herdr_trackr::types::DEFAULT_PROJECT_ID);
            let receipt = herdr_trackr::types::AfkTaskDeletion {
                task: dag_task(
                    0,
                    TaskKind::PromptUserToCompleteTask,
                    Status::Todo,
                    "Deletion receipt",
                ),
                position: 0,
                deleted_at_ms: 0,
            };
            app.accept_afk_deletions(vec![receipt.clone()]);
            let mut terminal = Terminal::new(TestBackend::new(140, 45)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let rendered = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(rendered.contains(&receipt.task.title));
            assert!(app.tasks.is_empty());
            assert!(
                !app.geometry
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.target, Target::Task(..) | Target::DagTask(..)))
            );
            app.afk_deletions[0].started -= std::time::Duration::from_secs(2);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let rendered = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(!rendered.contains(&receipt.task.title));
            app.accept_afk_deletions(vec![receipt]);
            assert!(
                app.afk_deletions.is_empty(),
                "polling an observed receipt must not replay deletion"
            );
        }
    }

    #[test]
    fn expanded_checklist_saved_first_to_tenth_link_remains_selectable_offscreen() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = ordered_todo_app(&[26]);
        app.tasks.extend((2..10).map(|index| {
            dag_task(
                index,
                TaskKind::Standard,
                Status::Todo,
                format!("Task {index}"),
            )
        }));
        app.dag_zoom = 0;
        app.dag_camera_request = DagCameraRequest::None;
        app.dag_pan_x = 0;
        app.dag_pan_y = 0;
        app.connections.connections.push(serde_json::json!({
            "id":"offscreen",
            "configuration":{
                "source":super::super::connection::task_ref(app.tasks[0].id),
                "options":[{"target":super::super::connection::task_ref(app.tasks[9].id)}]
            }
        }));
        // Locate a real route shaft first, rather than pinning a former
        // multi-column gutter coordinate. Then pan so only that shaft is visible.
        let mut overview = Terminal::new(TestBackend::new(80, 80)).unwrap();
        let mut overview_geometry = Geometry::default();
        overview
            .draw(|frame| {
                let area = frame.area();
                render_dag(frame, &mut app, &mut overview_geometry, area, 0);
            })
            .unwrap();
        let right = overview_geometry
            .routing
            .anchors
            .iter()
            .map(|anchor| anchor.rect.right())
            .max()
            .unwrap();
        let shaft = app
            .connections
            .arrow_hits
            .iter()
            .find_map(|(rect, _)| {
                let x = i32::from(rect.x) - overview_geometry.routing.viewport.offset_x;
                let y = i32::from(rect.y) - overview_geometry.routing.viewport.offset_y;
                (x >= right && overview.backend().buffer()[(rect.x, rect.y)].symbol() == "│")
                    .then_some((x, y))
            })
            .expect("authored route has an external vertical shaft");
        app.dag_pan_x = shaft.0;
        app.dag_pan_y = shaft.1;
        let mut geometry = Geometry::default();
        let mut terminal = Terminal::new(TestBackend::new(6, 10)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                render_dag(frame, &mut app, &mut geometry, area, 0);
                app.connections
                    .draw_arrows(frame.buffer_mut(), &geometry.routing, true, 0);
            })
            .unwrap();
        assert!(
            geometry
                .hits
                .iter()
                .all(|hit| !matches!(hit.target, Target::DagTask(_)))
        );
        assert!(!app.connections.arrow_hits.is_empty());
        let buffer = terminal.backend().buffer();
        for (rect, id) in &app.connections.arrow_hits {
            assert_eq!(id, "offscreen");
            assert!(contains(geometry.routing.viewport.area, rect.x, rect.y));
            assert_ne!(buffer[(rect.x, rect.y)].symbol(), "▶");
        }
    }

    fn actionable_toolbar_app() -> App {
        let mut app = animation_app();
        let mut task = interaction_task(TaskKind::Standard, None);
        task.status = Status::Done;
        task.execution_state = ExecutionState::Succeeded;
        app.project_id = Some(task.project_id);
        app.tasks.push(task);
        app.column = 2;
        app
    }

    #[test]
    fn toolbar_selection_fill_stays_inside_button_borders() {
        for graphics in [false, true] {
            for (focus, pressed) in [(true, false), (false, true)] {
                let mut app = actionable_toolbar_app();
                app.header_scene.enabled = graphics;
                app.toolbar_selected = focus.then_some(ToolbarHover::Duplicate);
                app.pressed_button = pressed.then_some(MenuHover::Toolbar(ToolbarHover::Duplicate));
                let buffer = render_app(&mut app, 146, 21);
                let hit = matching_hit(&app, |target| matches!(target, Target::Duplicate));
                let inner = rounded().inner(hit.rect);
                let fill = ButtonState::new(focus, pressed).style(true).bg.unwrap();
                for y in hit.rect.y..hit.rect.bottom() {
                    for x in hit.rect.x..hit.rect.right() {
                        assert_eq!(buffer[(x, y)].bg,
                            if contains(inner, x, y) { fill } else { Color::Reset },
                            "selection must not paint the outer half of a border cell");
                    }
                }
            }
        }
    }

    #[test]
    fn magic_gradient_has_fourteen_green_to_purple_hsl_stops() {
        let stops: [Color; MAGIC_STOPS] = std::array::from_fn(magic_stop);

        assert_eq!(stops.len(), 14);
        assert_eq!(stops[0], Color::Rgb(71, 245, 158));
        assert_eq!(stops[MAGIC_STOPS - 1], Color::Rgb(187, 71, 245));
        assert_eq!(orchestrate_accent(), stops[0]);
        assert_ne!(orchestrate_accent(), GREEN);
        assert!(stops.windows(2).all(|pair| pair[0] != pair[1]));
    }

    #[test]
    fn typed_orchestrate_matches_only_standalone_ascii_tokens_and_preserves_text_width() {
        for text in [
            "orchestrate",
            "ORCHESTRATE",
            "OrChEsTrAtE",
            "(orchestrate),",
            "é orchestrate 好",
        ] {
            assert!(has_standalone_orchestrate(text), "{text:?}");
            let line = user_text_line(text, normal().fg(MAUVE), 317);
            assert_eq!(rendered_text(&line), text);
            assert_eq!(line.width(), text.width());
            assert!(
                line.spans
                    .iter()
                    .any(|span| { span.style.fg.is_some_and(is_magic_palette_color) })
            );
        }
        for text in [
            "orchestrated",
            "preorchestrate",
            "orchestrate2",
            "orchestrate_name",
            "x_orchestrate",
            "orchestrate\u{0301}",
            "\u{0301}orchestrate",
            "orchestrate\u{3099}",
            "\u{0903}orchestrate",
            "orchestrate\u{20dd}",
        ] {
            assert!(!has_standalone_orchestrate(text), "{text:?}");
            let line = user_text_line(text, normal().fg(MAUVE), 317);
            assert_eq!(rendered_text(&line), text);
            assert!(line.spans.iter().all(|span| span.style.fg == Some(MAUVE)));
        }
        let initial = user_text_line("orchestrate", normal(), 317);
        let shifted = user_text_line("orchestrate", normal(), 317 + GRADIENT_PERIOD_MS / 2);
        let cycled = user_text_line("orchestrate", normal(), 317 + GRADIENT_PERIOD_MS);
        assert_ne!(foregrounds(&initial), foregrounds(&shifted));
        assert_eq!(foregrounds(&initial), foregrounds(&cycled));
    }

    #[test]
    fn typed_orchestrate_keeps_soft_wrap_context_and_selection_precedence() {
        let full_text = "x orchestrate y";
        let first = VisualLine {
            text: "x orche".into(),
            start: 0,
            end: 7,
        };
        let second = VisualLine {
            text: "strate y".into(),
            start: 7,
            end: 15,
        };
        let wrapped = vec![first.clone(), second.clone()];
        assert!(visible_input_lines_have_orchestrate(
            full_text,
            &wrapped,
            0,
            2,
            0,
            full_text.width(),
            None,
        ));
        assert!(!visible_input_lines_have_orchestrate(
            full_text, &wrapped, 0, 1, 0, 2, None,
        ));
        assert!(!visible_input_lines_have_orchestrate(
            full_text,
            &wrapped,
            0,
            2,
            0,
            full_text.width(),
            Some((2, 13)),
        ));
        assert!(!visible_input_lines_have_orchestrate(
            full_text,
            &wrapped,
            0,
            2,
            0,
            full_text.width(),
            Some((13, 2)),
        ));
        assert!(visible_input_lines_have_orchestrate(
            full_text,
            &wrapped,
            0,
            2,
            0,
            full_text.width(),
            Some((2, 12)),
        ));
        let first = input_line(full_text, &first, Some((4, 9)), 317);
        let second = input_line(full_text, &second, Some((4, 9)), 317);
        assert_eq!(
            format!("{}{}", rendered_text(&first), rendered_text(&second)),
            full_text
        );
        assert_eq!(first.width() + second.width(), full_text.width());

        let mut rendered = Vec::new();
        for span in first.spans.iter().chain(&second.spans) {
            rendered.extend(
                span.content
                    .chars()
                    .map(|character| (character, span.style)),
            );
        }
        for (index, (_, style)) in rendered.iter().enumerate() {
            if (4..9).contains(&index) {
                assert!(style.add_modifier.contains(Modifier::REVERSED));
                assert_eq!(style.fg, Some(Color::Reset));
            } else if (2..13).contains(&index) {
                assert!(!style.add_modifier.contains(Modifier::REVERSED));
                assert!(style.fg.is_some_and(is_magic_palette_color));
            } else {
                assert_eq!(style.fg, Some(Color::Reset));
            }
        }

        let blocked = "xorchestrate";
        let blocked_line = VisualLine {
            text: "orchestrate".into(),
            start: 1,
            end: 12,
        };
        assert!(
            input_line(blocked, &blocked_line, None, 317)
                .spans
                .iter()
                .all(|span| span.style.fg == Some(Color::Reset))
        );
    }

    #[test]
    fn magic_keyword_keeps_visible_text_and_width_for_both_board_labels() {
        for label in ["Orchestrate", "Orch"] {
            let line = orchestrate_line(label, 731);

            assert_eq!(rendered_text(&line), label);
            assert_eq!(line.width(), label.width());
        }
    }

    #[test]
    fn magic_keyword_phase_changes_character_colors_and_cycles() {
        let initial = orchestrate_line("Orchestrate", 0);
        let shifted = orchestrate_line("Orchestrate", GRADIENT_PERIOD_MS / 2);
        let cycled = orchestrate_line("Orchestrate", GRADIENT_PERIOD_MS);

        assert_ne!(foregrounds(&initial), foregrounds(&shifted));
        assert_eq!(foregrounds(&initial), foregrounds(&cycled));
        assert_eq!(rendered_text(&initial), rendered_text(&shifted));
    }

    #[test]
    fn doing_gradient_has_fourteen_high_contrast_yellow_family_stops() {
        let stops: [Color; DOING_STOPS] = std::array::from_fn(doing_stop);

        assert_eq!(stops.len(), 14);
        assert!(stops.windows(2).all(|pair| pair[0] != pair[1]));
        assert!(stops.iter().all(|color| matches!(
            color,
            Color::Rgb(red, green, blue) if red >= green && green > blue
        )));
        assert!(luminance_span(&stops) >= 100);
    }

    #[test]
    fn doing_labels_keep_exact_text_width_and_cycle_at_1800ms() {
        assert_eq!(GRADIENT_PERIOD_MS, 1_800);
        for label in ["· Doing 3 ", " Doing [3] "] {
            let initial = doing_line(label, 731);
            let shifted = doing_line(label, 731 + GRADIENT_PERIOD_MS / 2);
            let cycled = doing_line(label, 731 + GRADIENT_PERIOD_MS);

            assert_eq!(rendered_text(&initial), label);
            assert_eq!(initial.width(), label.width());
            assert_ne!(foregrounds(&initial), foregrounds(&shifted));
            assert_eq!(foregrounds(&initial), foregrounds(&cycled));
        }
    }

    #[test]
    fn doing_gradient_advances_one_stop_to_the_right() {
        let label = "Doing Gradient";
        assert_eq!(label.chars().count(), DOING_STOPS);
        let one_stop_ms = GRADIENT_PERIOD_MS / DOING_STOPS as u128;
        let initial_elapsed_ms = one_stop_ms / 2;
        let initial = foregrounds(&doing_line(label, initial_elapsed_ms));
        let one_stop_later = foregrounds(&doing_line(label, initial_elapsed_ms + one_stop_ms));
        let identifiable_color = doing_stop(7);

        assert_eq!(
            initial
                .iter()
                .position(|color| *color == identifiable_color),
            Some(8)
        );
        assert_eq!(
            one_stop_later
                .iter()
                .position(|color| *color == identifiable_color),
            Some(9)
        );
    }

    #[test]
    fn standard_hover_keeps_toolbar_labels_visible_without_dim_styling() {
        for label in [
            "New Task",
            "Edit Task",
            "Delete Task",
            "Refresh",
            "New",
            "Edit",
            "Delete",
        ] {
            let line = standard_hover_line(label, 731);

            assert_eq!(rendered_text(&line), label);
            assert_eq!(line.width(), label.width());
            assert!(
                line.spans
                    .iter()
                    .all(|span| !span.style.add_modifier.contains(Modifier::DIM))
            );
        }
    }

    #[test]
    fn standard_hover_uses_multiple_grays_changes_phase_and_cycles_at_1800ms() {
        assert_eq!(GRADIENT_PERIOD_MS, 1_800);
        let initial = standard_hover_line("Delete Task", 0);
        let shifted = standard_hover_line("Delete Task", GRADIENT_PERIOD_MS / 2);
        let cycled = standard_hover_line("Delete Task", GRADIENT_PERIOD_MS);
        let initial_colors = foregrounds(&initial);
        let distinct_colors =
            initial_colors
                .iter()
                .fold(Vec::new(), |mut distinct: Vec<Color>, color| {
                    if !distinct.contains(color) {
                        distinct.push(*color);
                    }
                    distinct
                });

        assert!(distinct_colors.len() > 2);
        assert_ne!(initial_colors, foregrounds(&shifted));
        assert_eq!(initial_colors, foregrounds(&cycled));
    }

    #[test]
    fn standard_hover_gradient_advances_one_stop_to_the_left() {
        let label = "Standard Label";
        let one_stop_ms = GRADIENT_PERIOD_MS / STANDARD_HOVER_PALETTE.len() as u128;
        let initial_elapsed_ms = one_stop_ms / 2;
        let initial = foregrounds(&standard_hover_line(label, initial_elapsed_ms));
        let one_stop_later = foregrounds(&standard_hover_line(
            label,
            initial_elapsed_ms + one_stop_ms,
        ));
        let identifiable_color = STANDARD_HOVER_PALETTE[7];

        assert_eq!(
            initial
                .iter()
                .position(|color| *color == identifiable_color),
            Some(7)
        );
        assert_eq!(
            one_stop_later
                .iter()
                .position(|color| *color == identifiable_color),
            Some(6)
        );
    }

    #[test]
    fn compact_task_kind_selector_preserves_every_complete_name() {
        let form = Form::new(
            TaskKind::PromptUserToCompleteTask,
            None,
            None,
            Default::default(),
            &[],
        );
        let rendered = body(&form, &[], false, 70, 24, None, 0, false, false);
        for hit in &rendered.hits {
            if let Target::TaskKind(kind) = &hit.target {
                let inner = rounded().inner(hit.rect);
                let text = (inner.y..inner.bottom())
                    .map(|y| {
                        (inner.x..inner.right())
                            .map(|x| rendered.buffer[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                assert_eq!(
                    text.split_whitespace().collect::<Vec<_>>().join(" "),
                    kind.label(),
                    "{kind:?} must remain readable in a compact form"
                );
            }
        }
    }

    #[test]
    fn task_kind_gradient_and_clipping_keep_extended_graphemes_atomic() {
        let graphemes = [
            ("Indic conjunct", "क्ष"),
            ("Hangul syllable", "한"),
            ("decomposed accent", "e\u{301}"),
            ("ZWJ sequence", "👨‍👩‍👧‍👦"),
            ("regional-indicator pair", "🇺🇳"),
        ];
        let text = graphemes
            .iter()
            .map(|(_, grapheme)| *grapheme)
            .chain(std::iter::once("x"))
            .collect::<String>();
        let cell_count = text.width();
        let accent = Color::Rgb(245, 194, 231);
        let spans = task_kind_gradient_spans(&text, TaskKind::Standard, accent, 0, 0, cell_count);

        assert_eq!(
            spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<Vec<_>>(),
            graphemes
                .iter()
                .map(|(_, grapheme)| *grapheme)
                .chain(std::iter::once("x"))
                .collect::<Vec<_>>()
        );
        let mut cell = 0;
        for (span, (_, grapheme)) in spans.iter().zip(
            graphemes
                .iter()
                .copied()
                .chain(std::iter::once(("ASCII", "x"))),
        ) {
            let phase = cyclic_phase_position(cell, cell_count, 0);
            let stop = (phase * STANDARD_HOVER_PALETTE.len() as f64).floor() as usize;
            assert_eq!(
                span.style.fg,
                Some(owner_accent_stop(
                    accent,
                    stop.min(STANDARD_HOVER_PALETTE.len() - 1)
                )),
                "{grapheme:?}"
            );
            cell += grapheme.width();
        }

        for (label, grapheme) in graphemes {
            let width = grapheme.width();
            assert!(width > 0, "{label}");
            assert_eq!(
                clipped_text(grapheme, width.saturating_sub(1)),
                "",
                "{label}"
            );
            assert_eq!(clipped_text(grapheme, width), grapheme, "{label}");
            assert_eq!(
                ellipsis(&format!("{grapheme}xy"), width + 1),
                format!("{grapheme}…"),
                "{label}"
            );
        }
    }

    #[test]
    fn every_task_kind_hover_gradient_moves_right_to_left() {
        let label = "Gradient Label";
        let one_stop_ms = GRADIENT_PERIOD_MS / STANDARD_HOVER_PALETTE.len() as u128;
        let initial_elapsed_ms = one_stop_ms / 2;

        for kind in [
            TaskKind::Standard,
            TaskKind::AgenticLoop,
            TaskKind::PromptUserToCompleteTask,
            TaskKind::AskUser,
        ] {
            let initial = foregrounds(&task_kind_hover_line(label, kind, initial_elapsed_ms));
            let one_stop_later = foregrounds(&task_kind_hover_line(
                label,
                kind,
                initial_elapsed_ms + one_stop_ms,
            ));
            let identifiable_color = task_kind_stop(kind, 7);
            assert_eq!(
                initial
                    .iter()
                    .position(|color| *color == identifiable_color),
                Some(7)
            );
            assert_eq!(
                one_stop_later
                    .iter()
                    .position(|color| *color == identifiable_color),
                Some(6)
            );
        }
    }

    #[test]
    fn pause_palette_has_fourteen_high_contrast_red_family_pulse_stops() {
        let stops: [Color; PAUSE_STOPS] = std::array::from_fn(pause_stop);

        assert_eq!(stops.len(), 14);
        assert_ne!(stops[0], stops[PAUSE_STOPS / 2]);
        assert_eq!(stops[0], stops[PAUSE_STOPS - 1]);
        assert!(stops.iter().all(|color| matches!(
            color,
            Color::Rgb(red, green, blue) if red > green && green == blue
        )));
        assert!(luminance_span(&stops) >= 100);
    }

    #[test]
    fn pause_pulse_is_synchronous_changes_color_and_cycles_at_1800ms() {
        let label = "Ⅱ Pause";
        let sampled_times = [
            0,
            GRADIENT_PERIOD_MS / 4,
            GRADIENT_PERIOD_MS / 2,
            GRADIENT_PERIOD_MS * 3 / 4,
            GRADIENT_PERIOD_MS,
        ];
        let sampled = sampled_times.map(|elapsed_ms| pause_line(label, elapsed_ms));

        for line in &sampled {
            assert_eq!(rendered_text(line), label);
            assert_eq!(line.width(), label.width());
            assert_eq!(
                line.spans.len(),
                1,
                "the whole Pause label must share one foreground"
            );
            assert!(matches!(
                line.spans[0]
                    .style
                    .fg
                    .expect("animated Pause foreground"),
                Color::Rgb(red, green, blue) if red > green && green == blue
            ));
        }
        assert_ne!(foregrounds(&sampled[0]), foregrounds(&sampled[2]));
        assert_eq!(foregrounds(&sampled[0]), foregrounds(&sampled[4]));
    }

    #[test]
    fn looping_line_helpers_share_one_epoch_and_cycle_exactly_at_1800ms() {
        assert_eq!(GRADIENT_PERIOD_MS, 1_800);
        for elapsed_ms in [317, 317 + GRADIENT_PERIOD_MS / 2] {
            assert_eq!(
                foregrounds(&menu_control_line(
                    "Orchestrate",
                    orchestrate_accent(),
                    Some(MenuTextAnimation::Orchestrate),
                    elapsed_ms,
                )),
                foregrounds(&orchestrate_line("Orchestrate", elapsed_ms)),
            );
            assert_eq!(
                foregrounds(&busy_orchestrate_line("Orchestrate", elapsed_ms, false,)),
                foregrounds(&orchestrate_line("Orchestrate", elapsed_ms)),
            );
        }
        for elapsed_ms in [317, 317 + GRADIENT_PERIOD_MS / 2] {
            let cycled = elapsed_ms + GRADIENT_PERIOD_MS;
            assert_eq!(
                foregrounds(&play_hover_line("▶ Play", elapsed_ms)),
                foregrounds(&play_hover_line("▶ Play", cycled)),
            );
            assert_eq!(
                foregrounds(&orchestrate_line("Orchestrate", elapsed_ms)),
                foregrounds(&orchestrate_line("Orchestrate", cycled)),
            );
            assert_eq!(
                foregrounds(&standard_hover_line("Neutral", elapsed_ms)),
                foregrounds(&standard_hover_line("Neutral", cycled)),
            );
            assert_eq!(
                foregrounds(&pause_line("Pause", elapsed_ms)),
                foregrounds(&pause_line("Pause", cycled)),
            );
        }
        assert_ne!(
            foregrounds(&play_hover_line("▶ Play", 317)),
            foregrounds(&play_hover_line("▶ Play", 317 + GRADIENT_PERIOD_MS / 2)),
        );
    }

    #[test]
    fn status_animation_timing_remains_independent_from_gradients() {
        assert_eq!(DOING_STEP_MS * ANIMATION_STEPS as u128, 1_200);
        assert_eq!(TRANSITION_STEP_MS, DOING_STEP_MS / 3);
    }

    #[test]
    fn play_hover_highlight_still_moves_right() {
        let step_ms = GRADIENT_PERIOD_MS / ANIMATION_STEPS as u128;
        let play_before = play_hover_line("▶ Play", step_ms);
        let play_after = play_hover_line("▶ Play", step_ms * 2);
        let before_colors = foregrounds(&play_before);
        let after_colors = foregrounds(&play_after);

        assert_eq!(rendered_text(&play_before), "▶ Play");
        assert_eq!(play_before.width(), "▶ Play".width());
        assert_eq!(before_colors[1], Color::LightGreen);
        assert_eq!(after_colors[1], GREEN);
        assert_eq!(before_colors[4], GREEN);
        assert_eq!(after_colors[4], Color::LightGreen);
    }

    #[test]
    fn only_matching_hover_or_keyboard_selection_animates_a_toolbar_target() {
        let cases = [
            (ToolbarHover::New, Target::New),
            (ToolbarHover::Connect, Target::Connect),
            (ToolbarHover::Edit, Target::Edit),
            (ToolbarHover::Duplicate, Target::Duplicate),
            (ToolbarHover::Delete, Target::Delete),
            (ToolbarHover::ListMaker, Target::ListMaker),
            (ToolbarHover::Refresh, Target::Refresh),
            (ToolbarHover::Play, Target::Play),
        ];

        for (control_index, (control, _)) in cases.iter().enumerate() {
            let hover = MenuHover::Toolbar(*control);
            for (target_index, (_, target)) in cases.iter().enumerate() {
                assert_eq!(
                    toolbar_animation_enabled(Some(&hover), None, target, true),
                    control_index == target_index
                );
                assert_eq!(
                    toolbar_animation_enabled(None, Some(*control), target, true),
                    control_index == target_index
                );
                assert!(!toolbar_animation_enabled(
                    Some(&hover),
                    Some(*control),
                    target,
                    false
                ));
            }
        }
        for (_, target) in &cases {
            assert!(!toolbar_animation_enabled(None, None, target, true));
        }
    }

    #[test]
    fn toolbar_focus_mutes_every_column_border_until_focus_returns_to_columns() {
        let mut app = actionable_toolbar_app();
        app.column = 2;
        let assert_borders = |buffer: &Buffer, columns: [Rect; 3], selected: Option<usize>| {
            for (index, column) in columns.into_iter().enumerate() {
                let expected = if selected == Some(index) { button_border(true) } else { MUTED };
                let top = column.y;
                assert_eq!(buffer[(column.x, top)].symbol(), "╭");
                let bottom = column.bottom() - 1;
                assert_eq!(buffer[(column.x, top)].fg, expected);
                assert_eq!(buffer[(column.x, bottom)].symbol(), "╰");
                assert_eq!(buffer[(column.x, bottom)].fg, expected);
            }
        };
        let columns_focused = render_app(&mut app, 98, 24);
        assert_borders(&columns_focused, app.geometry.columns, Some(2));

        app.toolbar_selected = Some(ToolbarHover::Play);
        let toolbar_focused = render_app(&mut app, 98, 24);
        assert_borders(&toolbar_focused, app.geometry.columns, None);

        app.toolbar_selected = None;
        let columns_refocused = render_app(&mut app, 98, 24);
        assert_borders(&columns_refocused, app.geometry.columns, Some(2));
    }

    #[test]
    fn kanban_column_outlines_align_with_cleanup_inside_done_footer() {
        for (width, height) in [(40, 24), (98, 24), (160, 60), (210, 54)] {
            let mut app = actionable_toolbar_app();
            app.cell_metrics = Some(super::super::graphics::Metrics { width: 9, height: 20 });
            let buffer = render_app(&mut app, width, height);
            let columns = app.geometry.columns;
            for column in columns {
                assert_eq!((column.y, column.height, column.bottom()),
                    (columns[0].y, columns[0].height, columns[0].bottom()));
                assert_eq!(buffer[(column.x, column.y)].symbol(), "╭");
                assert_eq!(buffer[(column.x, column.bottom() - 1)].symbol(), "╰");
            }
            let cleanup = app.geometry.hits.iter()
                .find(|hit| matches!(hit.target, Target::CleanCompleted)).unwrap().rect;
            let inner = rounded().inner(columns[2]);
            let play = app.geometry.hits.iter()
                .find(|hit| matches!(hit.target, Target::Play)).unwrap().rect;
            let old_x = (play.x + play.width / 2).saturating_sub(cleanup.width / 2)
                .clamp(inner.x, inner.right() - cleanup.width);
            assert_eq!(cleanup.x, old_x);
            let gap_px = (inner.right() - cleanup.right()) * 9;
            assert!(((inner.bottom() - cleanup.bottom()) * 20).abs_diff(gap_px) <= 10);
            assert_eq!(app.geometry.kanban_tasks[2].y, app.geometry.kanban_tasks[0].y);
            assert!(app.geometry.kanban_tasks[2].bottom() <= cleanup.y);
            assert_eq!(app.geometry.routing.column_viewports[2].area.bottom(), cleanup.y);
        }
    }

    #[test]
    fn menu_controls_reuse_exact_text_width_palette_and_period() {
        for (animation, label, base) in [
            (
                MenuTextAnimation::Neutral,
                "●─○─○  High (2/5)",
                Color::Reset,
            ),
            (MenuTextAnimation::Neutral, "‹", Color::Reset),
            (MenuTextAnimation::Neutral, "›", Color::Reset),
            (MenuTextAnimation::Green, "Save Changes", GREEN),
            (
                MenuTextAnimation::Orchestrate,
                "Orchestrate",
                orchestrate_accent(),
            ),
            (MenuTextAnimation::Neutral, "Cancel", Color::Gray),
            (MenuTextAnimation::Green, "Finished", GREEN),
            (MenuTextAnimation::Green, "Send Answer", GREEN),
            (MenuTextAnimation::Red, "Task cannot be completed", RED),
            (MenuTextAnimation::Red, "Delete", RED),
        ] {
            let initial = menu_control_line(label, base, Some(animation), 317);
            let shifted =
                menu_control_line(label, base, Some(animation), 317 + GRADIENT_PERIOD_MS / 2);
            let cycled = menu_control_line(label, base, Some(animation), 317 + GRADIENT_PERIOD_MS);

            assert_eq!(rendered_text(&initial), label);
            assert_eq!(initial.width(), label.width());
            assert_ne!(foregrounds(&initial), foregrounds(&shifted));
            assert_eq!(foregrounds(&initial), foregrounds(&cycled));
        }
        assert_eq!(
            foregrounds(&menu_control_line(
                "Selector",
                MAUVE,
                Some(MenuTextAnimation::Neutral),
                0,
            )),
            foregrounds(&standard_hover_line("Selector", 0))
        );
        assert_eq!(
            foregrounds(&menu_control_line(
                "Send",
                GREEN,
                Some(MenuTextAnimation::Green),
                0,
            )),
            foregrounds(&play_hover_line("Send", 0))
        );
        assert_eq!(
            foregrounds(&menu_control_line(
                "Delete",
                RED,
                Some(MenuTextAnimation::Red),
                0,
            )),
            foregrounds(&pause_line("Delete", 0))
        );
        assert_eq!(
            foregrounds(&menu_control_line(
                "Orchestrate",
                orchestrate_accent(),
                Some(MenuTextAnimation::Orchestrate),
                0,
            )),
            foregrounds(&orchestrate_line("Orchestrate", 0))
        );
    }

    #[test]
    fn each_menu_hover_matches_only_its_own_control_and_animation() {
        let cases = vec![
            (
                MenuHover::TaskKind(TaskKind::PromptUserToCompleteTask),
                Target::TaskKind(TaskKind::PromptUserToCompleteTask),
                MenuTextAnimation::Neutral,
            ),
            (
                MenuHover::Selector(Field::Model),
                Target::Field(Field::Model),
                MenuTextAnimation::Neutral,
            ),
            (
                MenuHover::Arrow(Field::Usage, false),
                Target::Arrow(Field::Usage, false),
                MenuTextAnimation::Neutral,
            ),
            (
                MenuHover::Arrow(Field::Usage, true),
                Target::Arrow(Field::Usage, true),
                MenuTextAnimation::Neutral,
            ),
            (MenuHover::Save, Target::Save, MenuTextAnimation::Green),
            (
                MenuHover::Cancel,
                Target::Cancel,
                MenuTextAnimation::Neutral,
            ),
            (
                MenuHover::ConfirmDelete,
                Target::ConfirmDelete,
                MenuTextAnimation::Red,
            ),
            (
                MenuHover::CancelDelete,
                Target::CancelDelete,
                MenuTextAnimation::Neutral,
            ),
        ];

        for (hover_index, (hovered, _, expected)) in cases.iter().enumerate() {
            for (target_index, (_, target, _)) in cases.iter().enumerate() {
                assert_eq!(
                    menu_animation(Some(hovered), target, true),
                    (hover_index == target_index).then_some(*expected),
                );
            }
        }
    }

    #[test]
    fn new_and_edit_share_type_tabs_and_field_navigation() {
        for kind in [
            TaskKind::Standard,
            TaskKind::AgenticLoop,
            TaskKind::PromptUserToCompleteTask,
            TaskKind::AskUser,
        ] {
            let task = interaction_task(kind, None);
            let new = Form::new(kind, None, None, Default::default(), &[]);
            let edit = Form::new(kind, Some(&task), None, Default::default(), &[]);
            let new_body = body(&new, &[], false, 80, 24, None, 0, false, false);
            let edit_body = body(&edit, &[], false, 80, 24, None, 0, false, false);
            assert_eq!(new_body.fields, edit_body.fields);
            let selectable_kinds = |body: &Body| {
                body.hits
                    .iter()
                    .filter_map(|hit| {
                        if let Target::TaskKind(kind) = hit.target {
                            (!hit.rect.is_empty()).then_some(kind)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                selectable_kinds(&edit_body),
                vec![
                    TaskKind::Standard,
                    TaskKind::AgenticLoop,
                    TaskKind::PromptUserToCompleteTask,
                    TaskKind::AskUser,
                ]
            );
            assert_eq!(selectable_kinds(&new_body), selectable_kinds(&edit_body));
        }
    }

    #[test]
    fn form_routes_share_a_row_only_when_both_targets_fit() {
        let form = valid_new_form(TaskKind::AskUser);
        for width in [44, 80, 88, 112] {
            let rendered = body(&form, &[], false, width, 32, None, 0, false, false);
            let tab = body_field(&rendered, Field::Tab);
            let agent = body_field(&rendered, Field::Agent);
            assert!(tab.intersection(agent).is_empty());
            assert_eq!(tab.y == agent.y, width >= 88);
            for (field, area) in [(Field::Tab, tab), (Field::Agent, agent)] {
                for hit in &rendered.hits {
                    if matches!(hit.target, Target::Field(f) | Target::Arrow(f, _) if f == field) {
                        assert_eq!(hit.rect.intersection(area), hit.rect);
                    }
                }
            }
        }
    }

    #[test]
    fn form_feedback_distinguishes_discovery_from_submitted_errors() {
        let mut app = animation_app();
        app.model_error = "Oh My Pi rejected the command. Executable: /private/runtime/omp".into();
        app.form = Some(Form::new(TaskKind::Standard, None, None, Default::default(), &[]));
        let screen = |app: &mut App| {
            let buffer = render_app(app, 144, 36);
            buffer.content.iter().map(|c| c.symbol()).collect::<String>()
        };
        let new = screen(&mut app);
        assert!(new.contains("Models unavailable"));
        assert!(!new.contains("/private/runtime") && !new.contains("Select a named agent"));
        app.form.as_mut().unwrap().select_kind(TaskKind::PromptUserToCompleteTask);
        let human = screen(&mut app);
        assert!(!human.contains("Models unavailable") && !human.contains("A title is required"));
        app.save();
        assert!(screen(&mut app).contains("A title is required"));
    }

    #[test]
    fn wrapped_form_keeps_the_focused_target_visible() {
        let mut form = Form::new(TaskKind::AskUser, None, None, Default::default(), &[]);
        form.focus = Field::Agent;
        form.follow_focus = true;
        let mut app = animation_app();
        app.form = Some(form);

        let _surface = render_app(&mut app, 30, 12);
        assert!(app.geometry.body_height > app.geometry.body.height);
        assert!(app.form.as_ref().unwrap().scroll > 0);
        let agent = matching_hit(&app, |target| matches!(target, Target::Field(Field::Agent)));
        assert!(agent.rect.y < app.geometry.body.bottom());
        assert!(agent.rect.bottom() > app.geometry.body.y);
    }

    #[test]
    fn prerequisite_picker_wraps_full_identity_and_clips_controls_when_scrolled() {
        let mut form = valid_new_form(TaskKind::Standard);
        let prerequisite = dag_task(
            1,
            TaskKind::Standard,
            Status::Todo,
            "A long prerequisite title",
        );
        form.merge_prerequisites(&[prerequisite.clone()]);
        form.action(Field::TogglePrerequisite);
        for width in [18, 26, 40] {
            let rendered = body(&form, &[], false, width, 24, None, 0, false, false);
            let rect = body_field(&rendered, Field::Prerequisite);
            let toggle = body_field(&rendered, Field::TogglePrerequisite);
            assert!(toggle.y >= rect.bottom());
            for hit in rendered.hits.iter().filter(|hit| {
                matches!(
                    hit.target,
                    Target::Arrow(Field::Prerequisite, _)
                        | Target::Field(Field::Prerequisite)
                        | Target::Field(Field::TogglePrerequisite)
                )
            }) {
                assert!(hit.rect.right() <= width);
                assert!(hit.rect.bottom() <= rendered.height);
            }
        }
        let mut app = animation_app();
        form.focus = Field::Prerequisite;
        form.follow_focus = true;
        app.form = Some(form);
        render_app(&mut app, 40, 24);
        let arrow = matching_hit(&app, |target| {
            matches!(target, Target::Arrow(Field::Prerequisite, true))
        });
        assert!(arrow.rect.y >= app.geometry.body.y);
        assert!(arrow.rect.bottom() <= app.geometry.body.bottom());
        app.form.as_mut().unwrap().focus = Field::TogglePrerequisite;
        app.form.as_mut().unwrap().follow_focus = true;
        render_app(&mut app, 40, 16);
        let toggle = matching_hit(&app, |target| {
            matches!(target, Target::Field(Field::TogglePrerequisite))
        });
        assert!(toggle.rect.y >= app.geometry.body.y);
        assert!(toggle.rect.bottom() <= app.geometry.body.bottom());
        for hit in app.geometry.hits.iter().filter(|hit| {
            matches!(
                hit.target,
                Target::Arrow(Field::Prerequisite, _)
                    | Target::Field(Field::Prerequisite)
                    | Target::Field(Field::TogglePrerequisite)
            )
        }) {
            assert_eq!(hit.rect.intersection(app.geometry.body), hit.rect);
        }
    }

    #[test]
    fn arrow_hover_animates_even_when_its_selector_has_keyboard_focus() {
        for (hover, target) in [
            (
                MenuHover::Selector(Field::Model),
                Target::Field(Field::Model),
            ),
            (
                MenuHover::Arrow(Field::Model, false),
                Target::Arrow(Field::Model, false),
            ),
            (
                MenuHover::Arrow(Field::Model, true),
                Target::Arrow(Field::Model, true),
            ),
        ] {
            let mut form = Form::new(TaskKind::Standard, None, None, Default::default(), &[]);
            form.focus = Field::Title;
            let hovered_first = body(&form, &[], false, 70, 24, Some(&hover), 317, false, false);
            let hovered_later = body(
                &form,
                &[],
                false,
                70,
                24,
                Some(&hover),
                317 + GRADIENT_PERIOD_MS / 2,
                false,
                false,
            );
            let hovered_first_colors = selector_component_colors(&hovered_first, &target);
            let hovered_later_colors = selector_component_colors(&hovered_later, &target);
            assert_ne!(hovered_first_colors, hovered_later_colors, "{hover:?}");

            form.focus = Field::Model;
            let focused_first = body(&form, &[], false, 70, 24, None, 317, false, false);
            let focused_later = body(
                &form,
                &[],
                false,
                70,
                24,
                None,
                317 + GRADIENT_PERIOD_MS / 2,
                false,
                false,
            );
            let focused_first_colors = selector_component_colors(&focused_first, &target);
            let focused_later_colors = selector_component_colors(&focused_later, &target);
            assert!(
                focused_first_colors
                    .iter()
                    .all(|color| *color == Color::Reset)
            );
            assert_eq!(focused_first_colors, focused_later_colors);

            let focused_hover_first =
                body(&form, &[], false, 70, 24, Some(&hover), 317, false, false);
            let focused_hover_later = body(
                &form,
                &[],
                false,
                70,
                24,
                Some(&hover),
                317 + GRADIENT_PERIOD_MS / 2,
                false,
                false,
            );
            let focused_hover_first_colors =
                selector_component_colors(&focused_hover_first, &target);
            let focused_hover_later_colors =
                selector_component_colors(&focused_hover_later, &target);
            if matches!(target, Target::Arrow(_, _)) {
                assert_ne!(focused_hover_first_colors, focused_hover_later_colors);
            } else {
                assert_eq!(focused_hover_first_colors, focused_hover_later_colors);
            }
        }
    }

    #[test]
    fn held_selector_matches_kanban_and_releases_to_focus() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        for graphical in [false, true] {
            let mut app = animation_app();
            app.connections.scene.enabled = graphical;
            let board = render_app(&mut app, 120, 50);
            let tab = matching_hit(&app, |target| matches!(target, Target::KanbanTab));
            let active = board[(tab.content.x, tab.content.y)].bg;
            assert_eq!(active, PROJECT_TAB_ACTIVE_BACKGROUND);
            if graphical {
                assert_eq!(app.header_scene.buttons.iter().find(|b| b.rect == tab.rect).unwrap().background, active);
            }

            let mut form = Form::new(TaskKind::Standard, None, None, Default::default(), &[]);
            form.focus = Field::Model;
            form.follow_focus = true;
            app.form = Some(form);
            let sample = |app: &mut App, expected| {
                let surface = render_app(app, 120, 50);
                let arrow = matching_hit(app, |target| matches!(target, Target::Arrow(Field::Model, true)));
                let x = arrow.content.x + arrow.content.width / 2;
                let y = arrow.content.y;
                assert_eq!(surface[(x, y)].bg, expected);
                if graphical {
                    let body = app.geometry.body;
                    let local = (x - body.x, y - body.y + app.form.as_ref().unwrap().scroll);
                    let shape = app.form_scene.buttons.iter().find(|b| contains(b.rect, local.0, local.1)).unwrap();
                    assert_eq!((shape.background, shape.border), (expected, MENU_SELECTED_BORDER));
                } else {
                    assert_eq!(surface[(arrow.rect.x, arrow.rect.y)].fg, MENU_SELECTED_BORDER);
                }
                (x, y)
            };
            let (column, row) = sample(&mut app, super::super::menu::FOCUSED_FILL);
            let mouse = |kind| MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
            app.mouse(mouse(MouseEventKind::Down(MouseButton::Left)));
            sample(&mut app, active);
            app.mouse(mouse(MouseEventKind::Up(MouseButton::Left)));
            sample(&mut app, super::super::menu::FOCUSED_FILL);
        }
    }

    #[test]
    fn focused_action_buttons_render_plain_labels() {
        let mut app = animation_app();
        let mut form = valid_new_form(TaskKind::Standard);
        for (focus, label) in [(Field::Save, "Create Task"), (Field::Cancel, "Cancel")] {
            form.focus = focus;
            app.form = Some(form);
            let surface = render_app(&mut app, 120, 50);
            let hit = matching_hit(&app, |target| {
                matches!(
                    (focus, target),
                    (Field::Save, Target::Save) | (Field::Cancel, Target::Cancel)
                )
            });
            assert!(
                hit_label_cells(&surface, &hit, label)
                    .iter()
                    .all(|cell| !cell.modifier.contains(Modifier::UNDERLINED))
            );
            form = app.form.take().unwrap();
        }
        form = Form::new_orchestrate(
            ready_project().id,
            uuid::Uuid::new_v4(),
            None,
            Default::default(),
            &[],
            Default::default(),
            Default::default(),
        );
        make_orchestrate_valid(&mut form);
        form.focus = Field::Save;
        app.form = Some(form);
        let surface = render_app(&mut app, 120, 50);
        let hit = matching_hit(&app, |target| matches!(target, Target::Save));
        assert!(
            hit_label_cells(&surface, &hit, "Orchestrate")
                .iter()
                .all(|cell| !cell.modifier.contains(Modifier::UNDERLINED))
        );
    }

    #[test]
    fn stale_hover_is_suppressed_for_busy_and_invalid_actions() {
        let save_hover = MenuHover::Save;
        assert_eq!(
            form_menu_animation(Some(&save_hover), &Target::Save, false, false, false,),
            Some(MenuTextAnimation::Green)
        );
        assert_eq!(
            form_menu_animation(Some(&save_hover), &Target::Save, true, false, false),
            None,
        );
        assert_eq!(
            form_menu_animation(Some(&save_hover), &Target::Save, false, true, false),
            None,
        );

        for (hovered, target) in [
            (MenuHover::Cancel, Target::Cancel),
            (MenuHover::ConfirmDelete, Target::ConfirmDelete),
            (MenuHover::CancelDelete, Target::CancelDelete),
        ] {
            assert_eq!(menu_animation(Some(&hovered), &target, false), None);
        }

        let invalid_create = menu_control_line(
            "Create Task",
            RED,
            form_menu_animation(Some(&save_hover), &Target::Save, false, true, false),
            731,
        );
        assert_eq!(rendered_text(&invalid_create), "Create Task");
        assert_eq!(invalid_create.width(), "Create Task".width());
        assert_eq!(invalid_create.spans[0].style.fg, Some(RED));
        let later = menu_control_line(
            "Create Task",
            RED,
            form_menu_animation(Some(&save_hover), &Target::Save, false, true, false),
            1_631,
        );
        assert_eq!(invalid_create, later);
    }
    #[test]
    fn typed_orchestrate_renders_in_form_and_delete_user_text() {
        let mut form = valid_new_form(TaskKind::PromptUserToCompleteTask);
        form.title.text = "Please orchestrate now".into();
        form.follow_focus = false;
        let mut form_app = animation_app();
        form_app.form = Some(form);
        set_elapsed(&mut form_app, 317);
        let form_surface = render_app(&mut form_app, 100, 30);
        let title = matching_hit(&form_app, |target| {
            matches!(
                target,
                Target::Input {
                    field: Field::Title,
                    ..
                }
            )
        });
        assert!(
            label_cells_in_area(&form_surface, title.content, "orchestrate")
                .iter()
                .all(|cell| is_magic_palette_color(cell.fg))
        );
        assert!(continuous_animation_active(&form_app));

        let mut task = interaction_task(TaskKind::PromptUserToCompleteTask, None);
        task.title = "ORCHESTRATE".into();
        let mut delete_app = animation_app();
        delete_app.deleting = Some(task.id.to_string());
        delete_app.tasks = vec![task];
        set_elapsed(&mut delete_app, 317);
        let delete_surface = render_app(&mut delete_app, 80, 14);
        assert!(
            label_cells_in_area(&delete_surface, Rect::new(0, 0, 80, 14), "ORCHESTRATE")
                .iter()
                .all(|cell| is_magic_palette_color(cell.fg))
        );
        assert!(continuous_animation_active(&delete_app));
    }

    #[test]
    fn selected_visible_orchestrate_repaints_only_for_unselected_cells() {
        let mut form = valid_new_form(TaskKind::PromptUserToCompleteTask);
        form.title.text = "orchestrate".into();
        form.title.cursor = 0;
        form.title.begin_selection();
        form.title.cursor = "orchestrate".chars().count();
        form.focus = Field::Title;
        form.follow_focus = false;
        let mut form_app = animation_app();
        form_app.form = Some(form);
        let fully_selected_form = render_app(&mut form_app, 100, 30);
        let title = matching_hit(&form_app, |target| {
            matches!(
                target,
                Target::Input {
                    field: Field::Title,
                    ..
                }
            )
        });
        let selected_cells =
            label_cells_in_area(&fully_selected_form, title.content, "orchestrate");
        assert!(
            selected_cells
                .iter()
                .all(|cell| cell.modifier.contains(Modifier::REVERSED))
        );
        assert!(
            selected_cells
                .iter()
                .all(|cell| !is_magic_palette_color(cell.fg))
        );
        assert!(!continuous_animation_active(&form_app));

        form_app.form.as_mut().unwrap().title.cursor = 10;
        let partially_selected_form = render_app(&mut form_app, 100, 30);
        let title = matching_hit(&form_app, |target| {
            matches!(
                target,
                Target::Input {
                    field: Field::Title,
                    ..
                }
            )
        });
        assert!(
            label_cells_in_area(&partially_selected_form, title.content, "orchestrate")
                .iter()
                .any(|cell| is_magic_palette_color(cell.fg))
        );
        assert!(continuous_animation_active(&form_app));
    }

    #[test]
    fn selected_task_workspace_displays_and_animates_current_owner() {
        let mut named_task = interaction_task(TaskKind::Standard, None);
        named_task.title = "Plain task".into();
        named_task.space_id = Some("raw-space-id".into());
        named_task.space_name = Some("stale workspace".into());
        named_task.execution_error = Some("plain failure".into());
        let mut named_app = animation_app();
        named_app.projects[0].name = "orchestrate".into();
        named_app.tasks = vec![named_task];
        named_app.column = 1;
        let named_surface = render_app(&mut named_app, 100, 40);
        assert!(
            label_cells_in_area(&named_surface, named_app.geometry.details, "orchestrate",)
                .iter()
                .all(|cell| is_magic_palette_color(cell.fg))
        );
        assert!(continuous_animation_active(&named_app));

        let details = named_app.geometry.details;
        let visible: String = (details.y..details.bottom())
            .flat_map(|y| (details.x..details.right()).map(move |x| (x, y)))
            .map(|point| named_surface[point].symbol())
            .collect();
        assert!(!visible.contains("stale workspace"));
    }

    #[test]
    fn typed_orchestrate_repaint_requires_visible_dynamic_cells() {
        let mut form = valid_new_form(TaskKind::PromptUserToCompleteTask);
        form.title.text = "orchestrate".into();
        form.follow_focus = false;
        form.scroll = u16::MAX;
        let mut form_app = animation_app();
        form_app.form = Some(form);
        let form_surface = render_app(&mut form_app, 70, 12);
        assert!(
            !form_surface
                .content
                .iter()
                .any(|cell| is_magic_palette_color(cell.fg))
        );
        assert!(!continuous_animation_active(&form_app));

        let mut visible = interaction_task(TaskKind::Standard, None);
        visible.title = "Plain title".into();
        visible.status = Status::Todo;
        let mut hidden = interaction_task(TaskKind::Standard, None);
        hidden.id = uuid::Uuid::from_u128(8);
        hidden.title = "orchestrate".into();
        hidden.status = Status::Todo;
        let mut board_app = animation_app();
        board_app.tasks = vec![visible, hidden];
        let board_surface = render_app(&mut board_app, 80, 14);
        assert!(
            !board_surface
                .content
                .iter()
                .any(|cell| is_magic_palette_color(cell.fg))
        );
    }

    #[test]
    fn continuous_animation_uses_visible_text_geometry_after_clipping_and_resize() {
        let mut toolbar = animation_app();
        toolbar.menu_hovered = Some(MenuHover::Toolbar(ToolbarHover::New));
        let wide = render_app(&mut toolbar, 98, 24);
        let wide_new = matching_hit(&toolbar, |target| matches!(target, Target::New));
        assert!(wide_new.content.width > 0 && wide_new.content.height > 0);
        assert!(!hit_label_cells(&wide, &wide_new, "New Task").is_empty());
        assert!(continuous_animation_active(&toolbar));

        toolbar.menu_hovered = None;
        toolbar.toolbar_selected = Some(ToolbarHover::New);
        assert!(continuous_animation_active(&toolbar));

        let _narrow = render_app(&mut toolbar, 14, 24);
        let narrow_new = matching_hit(&toolbar, |target| matches!(target, Target::New));
        assert!(narrow_new.rect.width > 0);
        assert_eq!(narrow_new.content.width, 0);
        assert!(!continuous_animation_active(&toolbar));

        toolbar.geometry.hits = vec![Hit::boxed(Rect::new(0, 2, 0, 3), Target::New)];
        assert_eq!(toolbar.geometry.hits[0].rect.width, 0);
        assert!(!continuous_animation_active(&toolbar));

        let mut form_app = animation_app();
        let mut form = Form::new(TaskKind::Standard, None, None, Default::default(), &[]);
        form.follow_focus = false;
        form_app.form = Some(form);
        form_app.menu_hovered = Some(MenuHover::TaskKind(TaskKind::Standard));

        render_app(&mut form_app, 70, 24);
        assert!(
            form_app
                .geometry
                .hits
                .iter()
                .any(|hit| matches!(hit.target, Target::TaskKind(TaskKind::Standard)))
        );
        assert!(continuous_animation_active(&form_app));

        // Scrolling the hovered label out of a tiny viewport must stop repainting.
        // Derive visibility from the real rendered geometry, not fixed form row offsets.
        form_app.form.as_mut().unwrap().scroll = u16::MAX;
        render_app(&mut form_app, 70, 8);
        assert!(
            !form_app
                .geometry
                .hits
                .iter()
                .any(|hit| matches!(hit.target, Target::TaskKind(TaskKind::Standard)))
        );
        assert!(!continuous_animation_active(&form_app));

        form_app.form.as_mut().unwrap().scroll = 0;
        render_app(&mut form_app, 70, 24);
        assert!(
            form_app
                .geometry
                .hits
                .iter()
                .any(|hit| matches!(hit.target, Target::TaskKind(TaskKind::Standard)))
        );
        assert!(continuous_animation_active(&form_app));

        let narrow_form = Form::new(TaskKind::Standard, None, None, Default::default(), &[]);
        let narrow_body = body(
            &narrow_form,
            &[],
            false,
            10,
            24,
            Some(&MenuHover::TaskKind(TaskKind::Standard)),
            317,
            false,
            false,
        );
        let zero_inner = narrow_body
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::TaskKind(TaskKind::Standard)))
            .unwrap()
            .clone();
        assert_eq!(zero_inner.content.width, 0);
        form_app.form = Some(narrow_form);
        form_app.geometry.hits = vec![zero_inner];
        assert!(!continuous_animation_active(&form_app));
    }

    #[test]
    fn continuous_animation_tracks_enabled_controls_and_non_hover_surface_motion() {
        let mut app = animation_app();
        assert!(!continuous_animation_active(&app));

        for mode in [UserMode::Afk, UserMode::Active] {
            app.menu_hovered = Some(MenuHover::UserPresence(mode));
            assert!(continuous_animation_active(&app));
            app.busy = true;
            assert!(!continuous_animation_active(&app));
            app.busy = false;
        }
        app.menu_hovered = None;

        app.menu_hovered = Some(MenuHover::Toolbar(ToolbarHover::New));
        let _surface = render_app(&mut app, 98, 24);
        assert!(continuous_animation_active(&app));
        app.busy = true;
        assert!(continuous_animation_active(&app));
        app.busy = false;
        app.menu_hovered = None;
        app.toolbar_selected = Some(ToolbarHover::New);
        assert!(continuous_animation_active(&app));
        app.busy = true;
        assert!(continuous_animation_active(&app));
        app.busy = false;
        app.toolbar_selected = None;
        app.busy = false;
        app.menu_hovered = Some(MenuHover::Toolbar(ToolbarHover::Edit));
        assert!(!continuous_animation_active(&app));
        app.menu_hovered = None;
        app.queue.playing = true;
        assert!(continuous_animation_active(&app));
        app.queue.playing = false;
        app.transition_started[0] = Some(std::time::Instant::now());
        assert!(continuous_animation_active(&app));
        app.transition_started = [None; 3];

        app.form = Some(Form::new(
            TaskKind::Standard,
            None,
            None,
            Default::default(),
            &[],
        ));
        app.menu_hovered = Some(MenuHover::Cancel);
        app.geometry.hits = vec![boxed_hit(Target::Cancel)];
        assert!(continuous_animation_active(&app));
        app.busy = true;
        assert!(!continuous_animation_active(&app));
        app.busy = false;
        app.menu_hovered = Some(MenuHover::Selector(Field::Title));
        app.geometry.hits = vec![boxed_hit(Target::Field(Field::Title))];
        assert!(!continuous_animation_active(&app));
        app.menu_hovered = Some(MenuHover::Selector(Field::Model));
        app.geometry.hits = vec![boxed_hit(Target::Field(Field::Model))];
        assert!(continuous_animation_active(&app));
        app.form.as_mut().unwrap().focus = Field::Model;
        assert!(!continuous_animation_active(&app));

        let mut orchestrate = Form::new_orchestrate(
            ready_project().id, uuid::Uuid::new_v4(), None, Default::default(), &[],
            Default::default(), Default::default(),
        );
        make_orchestrate_valid(&mut orchestrate);
        app.form = Some(orchestrate);
        app.busy = true;
        app.menu_hovered = None;
        app.geometry.hits = vec![boxed_hit(Target::Save)];
        assert!(continuous_animation_active(&app));
        app.geometry.hits[0].content = Rect::new(1, 1, 0, 1);
        assert!(!continuous_animation_active(&app));

        app.form = None;
        app.deleting = Some("task".into());
        app.busy = false;
        app.menu_hovered = Some(MenuHover::CancelDelete);
        app.geometry.hits = vec![boxed_hit(Target::CancelDelete)];
        assert!(continuous_animation_active(&app));
        app.busy = true;
        assert!(!continuous_animation_active(&app));
    }

    #[test]
    fn hidden_kanban_transition_schedules_one_cleanup_draw_when_revealed() {
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.transition_started[0] = Some(std::time::Instant::now());
        let _fresh = render_app(&mut app, 98, 24);
        assert!(app.transition_started[0].is_some());
        assert!(!continuous_animation_active(&app));

        app.transition_started[0] = Some(
            std::time::Instant::now()
                - std::time::Duration::from_millis(
                    u64::try_from(TRANSITION_STEP_MS * ANIMATION_STEPS as u128 + 1).unwrap(),
                ),
        );
        let _expired = render_app(&mut app, 98, 24);
        assert!(app.transition_started[0].is_some());
        assert!(!continuous_animation_active(&app));

        app.dashboard_view = DashboardView::Kanban;
        assert!(continuous_animation_active(&app));

        let _cleanup = render_app(&mut app, 98, 24);
        assert!(app.transition_started[0].is_none());
        assert!(!continuous_animation_active(&app));
    }

    #[test]
    fn fully_clipped_kanban_label_keeps_row_hit_without_hover_repaint() {
        let mut task = interaction_task(TaskKind::Standard, None);
        task.id = uuid::Uuid::from_u128(100);
        task.status = Status::Todo;
        task.title = "Visible".into();
        let mut app = animation_app();
        app.tasks = vec![task];
        app.column = 1;
        app.hovered_task_id = Some(uuid::Uuid::from_u128(100));

        let wide = render_app(&mut app, 60, 24);
        let wide_hit = matching_hit(
            &app,
            |target| matches!(target, Target::Task(0, actual) if *actual == 0),
        );
        let shown = (wide_hit.content.x..wide_hit.content.right())
            .map(|x| wide[(x, wide_hit.content.y)].symbol())
            .collect::<String>();
        assert!(shown.contains(&app.tasks[0].title));
        assert!(continuous_animation_active(&app));

        let narrow = render_app(&mut app, 9, 24);
        let narrow_hit = matching_hit(
            &app,
            |target| matches!(target, Target::Task(0, actual) if *actual == 0),
        );
        assert_eq!(narrow_hit.rect.width, 1);
        assert_eq!(narrow_hit.rect.height, 1);
        assert_eq!(narrow_hit.content.width, 0);
        assert_eq!(narrow_hit.content.height, 0);
        assert_eq!(narrow[(narrow_hit.rect.x, narrow_hit.rect.y)].symbol(), " ");
        assert!(matches!(
            app.geometry.target(narrow_hit.rect.x, narrow_hit.rect.y),
            Some((Target::Task(0, 0), _))
        ));
        assert!(!continuous_animation_active(&app));
    }

    #[test]
    fn ordinary_graph_stays_vertical_across_viewports_and_zoom() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = ordered_todo_app(&[26]);
        app.tasks
            .extend((2..60).map(|index| dag_task(index, TaskKind::Standard, Status::Todo, "Task")));
        let expected = TaskGraphCache::default()
            .prepare(
                &DisplayTasks::new(&app.tasks, &[], None, app.task_numbers()),
                &app.native_todos,
                0,
                &kanban_agent_choices(&app),
                &[],
            )
            .clone();
        let center = expected.nodes[0].rect.x;
        assert!(expected.nodes.iter().all(|node| node.rect.x == center));
        assert!(expected.children.iter().all(|child| child.rect.x == center));
        assert!(
            expected
                .children
                .windows(2)
                .all(|pair| pair[0].rect.bottom() < pair[1].rect.y)
        );
        assert!(
            expected
                .nodes
                .windows(2)
                .all(|pair| pair[0].exit_y < pair[1].rect.y)
        );
        assert!(expected.children.last().unwrap().rect.bottom() < expected.nodes[1].rect.y);
        for height in [18, 38, 64] {
            let mut terminal = Terminal::new(TestBackend::new(120, height)).unwrap();
            for zoom in 0..DAG_ZOOM_LEVELS {
                app.connections.scene.reset(true);
                app.dag_zoom = zoom;
                let mut geometry = Geometry::default();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        render_dag(frame, &mut app, &mut geometry, area, 0);
                    })
                    .unwrap();
                assert_eq!(app.task_graph.layout.nodes, expected.nodes);
                assert_eq!(app.task_graph.layout.children, expected.children);
                assert!(geometry.dag_max_pan_y > 0);
            }
        }
    }

    #[test]
    fn graph_selection_and_hover_use_distinct_border_and_global_text_animation() {
        let task = dag_task(0, TaskKind::Standard, Status::Todo, "Animated graph title");
        let metrics = task_dag_metrics(0);
        let idle = dag_node_buffer(
            &task,
            dag_task_color(&task),
            0,
            false,
            false,
            metrics,
            0,
            false,
            None,
        );
        let selected = dag_node_buffer(
            &task,
            dag_task_color(&task),
            0,
            true,
            false,
            metrics,
            0,
            false,
            None,
        );
        let hovered = dag_node_buffer(
            &task,
            dag_task_color(&task),
            0,
            false,
            true,
            metrics,
            0,
            false,
            None,
        );
        let later = dag_node_buffer(
            &task,
            dag_task_color(&task),
            0,
            false,
            true,
            metrics,
            450,
            false,
            None,
        );
        for buffer in [&idle, &selected, &hovered, &later] {
            assert!(
                !buffer
                    .content
                    .iter()
                    .any(|cell| matches!(cell.symbol(), "›" | "⌄")),
                "an ordinary task must not imply an expandable checklist"
            );
        }
        assert_ne!(idle[(0, 0)].fg, selected[(0, 0)].fg);
        assert_eq!(selected[(0, 0)].fg, button_border(true));
        let title = hovered
            .content
            .iter()
            .position(|cell| cell.symbol() == "A")
            .unwrap();
        assert_ne!(hovered.content[title].fg, later.content[title].fg);
        assert_eq!(
            idle.content[title].symbol(),
            hovered.content[title].symbol()
        );
    }

    #[test]
    fn observed_journal_checklist_expands_only_its_prompt_and_refreshes_cached_layout() {
        use herdr_trackr::{
            todos::{NativeTodoItem, NativeTodoPhase, TodoStatus},
            types::NativeTaskTodo,
        };
        let mut app = animation_app();
        app.tasks = vec![
            super::super::tests::observed_task(1),
            super::super::tests::observed_task(2),
        ];
        app.tasks[0].native_source.as_mut().unwrap().todo = Some(NativeTaskTodo {
            generation_id: "init-entry".into(),
            source_entry_id: "result-entry".into(),
            phases: vec![NativeTodoPhase {
                name: "Implementation".into(),
                tasks: (0..26)
                    .map(|index| NativeTodoItem {
                        content: format!("Observed item {index}"),
                        status: TodoStatus::InProgress,
                        blocker: None,
                    })
                    .collect(),
            }],
        });
        let mut cache = TaskGraphCache::default();
        let layout = cache
            .prepare(
                &DisplayTasks::new(&app.tasks, &[], None, app.task_numbers()),
                &app.native_todos,
                0,
                &[],
                &[],
            )
            .clone();
        assert_eq!(
            layout
                .children
                .iter()
                .filter(|child| child.item.is_some())
                .count(),
            26
        );
        assert!(layout.children.iter().all(|child| child.owner == 0));
        assert!(app.native_todos.checklist(&app.tasks[1]).is_none());
        assert!(layout.children.last().unwrap().rect.bottom() < layout.nodes[1].rect.y);
        assert_todo_routes_clear(&layout);
        app.tasks[0]
            .native_source
            .as_mut()
            .unwrap()
            .todo
            .as_mut()
            .unwrap()
            .phases[0]
            .tasks
            .push(NativeTodoItem {
                content: "Verification".into(),
                status: TodoStatus::Pending,
                blocker: None,
            });
        let refreshed = cache.prepare(
            &DisplayTasks::new(&app.tasks, &[], None, app.task_numbers()),
            &app.native_todos,
            0,
            &[],
            &[],
        );
        assert_eq!(
            refreshed
                .children
                .iter()
                .filter(|child| child.item.is_some())
                .count(),
            27
        );
    }

    #[test]
    fn oversized_checklist_card_keeps_all_text_in_one_vertical_item() {
        let mut app = ordered_todo_app(&[2]);
        let Some(TaskConfig::TodoList { phases }) = &mut app.tasks[0].task_config else {
            unreachable!()
        };
        phases[0].items[0].content = "A complete content row\n".repeat(300);
        phases[0].title = "A complete phase heading\n".repeat(300);
        let heading_height = todo_text_height(
            &todo_phase_heading(0, super::super::todos::Checklist::Preview(phases).phase(0)),
            39,
        );
        let item_height = 2
            + todo_text_height("  ☐  I.1 · preview · not started", 35)
            + todo_text_height(&phases[0].items[0].content, 32);
        let layout = dag_task_layout(
            &DisplayTasks::new(&app.tasks, &[], None, app.task_numbers()),
            &app.native_todos,
            0,
        );
        let item = layout
            .children
            .iter()
            .find(|child| child.item == Some(0))
            .unwrap();
        let heading = layout
            .children
            .iter()
            .find(|child| child.item.is_none())
            .unwrap();
        assert_eq!(
            layout
                .children
                .iter()
                .filter(|child| child.item.is_some())
                .count(),
            2
        );
        assert_eq!(heading.rect.height, heading_height);
        assert_eq!(item.rect.height, item_height);
        assert!(heading.rect.bottom() < item.rect.y);
        for child in &layout.children {
            let phase = layout
                .phases
                .iter()
                .find(|phase| phase.owner == child.owner && phase.phase == child.phase)
                .unwrap();
            assert!(child.rect.x > phase.rect.x && child.rect.right() < phase.rect.right());
            assert!(child.rect.y > phase.rect.y && child.rect.bottom() < phase.rect.bottom());
        }
        assert!(layout.children.last().unwrap().rect.bottom() < layout.nodes[1].rect.y);
        assert_todo_routes_clear(&layout);
    }

    #[test]
    fn checklist_phase_headings_show_roman_ordinals_and_completed_progress() {
        use herdr_trackr::{
            todos::{NativeTodoItem, NativeTodoPhase, TodoStatus},
            types::NativeTaskTodo,
        };
        assert_eq!(roman_numeral(4), "IV");
        assert_eq!(roman_numeral(9), "IX");
        assert_eq!(roman_numeral(40), "XL");
        assert_eq!(roman_numeral(256), "CCLVI");
        let mut app = animation_app();
        app.tasks = vec![super::super::tests::observed_task(1)];
        app.tasks[0].native_source.as_mut().unwrap().todo = Some(NativeTaskTodo {
            generation_id: "generation".into(),
            source_entry_id: "entry".into(),
            phases: vec![
                NativeTodoPhase {
                    name: "Preparation".into(),
                    tasks: Vec::new(),
                },
                NativeTodoPhase {
                    name: "Build".into(),
                    tasks: [
                        TodoStatus::Completed,
                        TodoStatus::InProgress,
                        TodoStatus::Blocked,
                        TodoStatus::Abandoned,
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(index, status)| NativeTodoItem {
                        content: format!("Work item {index}"),
                        status,
                        blocker: None,
                    })
                    .collect(),
                },
            ],
        });
        for dashboard in [DashboardView::Dag, DashboardView::Kanban] {
            app.dashboard_view = dashboard;
            app.select_task_in_view(app.tasks[0].id, dashboard);
            let buffer = render_app(&mut app, 240, 80);
            let rendered = (0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                rendered.contains("I. Preparation · no items"),
                "missing empty phase heading in {dashboard:?}:\n{rendered}"
            );
            assert!(rendered.contains("II. Build · 1/4 complete"));
            assert!(rendered.contains("II.1 · completed"));
            if dashboard == DashboardView::Dag {
                assert!(rendered.contains("TODO ·"));
            }
        }
    }

    #[test]
    fn empty_phase_only_and_phase_less_checklists_keep_visible_roots() {
        use herdr_trackr::{todos::NativeTodoPhase, types::NativeTaskTodo};

        let mut app = animation_app();
        app.tasks = vec![super::super::tests::observed_task(1)];
        app.tasks[0].native_source.as_mut().unwrap().todo = Some(NativeTaskTodo {
            generation_id: "empty-phases".into(),
            source_entry_id: "entry".into(),
            phases: vec![NativeTodoPhase {
                name: "Preparation".into(),
                tasks: Vec::new(),
            }],
        });
        for dashboard in [DashboardView::Dag, DashboardView::Kanban] {
            app.dashboard_view = dashboard;
            app.select_task_in_view(app.tasks[0].id, dashboard);
            let buffer = render_app(&mut app, 240, 80);
            let rendered = (0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(rendered.contains("I. Preparation · no items"));
            if dashboard == DashboardView::Dag {
                assert!(rendered.contains("TODO ·"));
            }
        }

        app.tasks[0]
            .native_source
            .as_mut()
            .unwrap()
            .todo
            .as_mut()
            .unwrap()
            .phases
            .clear();
        app.dashboard_view = DashboardView::Dag;
        let buffer = render_app(&mut app, 240, 80);
        let rendered = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("TODO ·"));
    }

    #[test]
    fn failed_native_observation_shows_failure_in_both_boards_and_inspector() {
        let mut app = animation_app();
        let mut task = super::super::tests::observed_task(1);
        task.status = Status::Done;
        task.execution_state = ExecutionState::Failed;
        task.execution_error = Some("steering aborted".into());
        task.description = Some("Correction".into());
        let source = task.native_source.as_mut().unwrap();
        source.activity = herdr_trackr::types::NativeTaskActivity::Offline;
        source.steering = true;
        let details = super::super::inspector::native_details(&task).unwrap();
        assert!(details.contains("Activity: offline\n"));
        assert!(details.contains("Outcome: Done · Failed\nError: steering aborted"));
        let mut managed=task.clone();
        managed.native_source=None;
        managed.title="Unachieved goal".into();
        assert_eq!(task_title_style(&managed,DAG_NEUTRAL,normal()).fg,Some(RED));
        for terminal in [task,managed] {
        app.tasks = vec![terminal];
        for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
            app.set_dashboard_view(dashboard);
            app.select_task_in_view(app.tasks[0].id, dashboard);
            let buffer = render_app(&mut app, 180, 60);
            let hit = matching_hit(&app, |target| matches!(target, Target::Task(2, 0) | Target::DagTask(0)));
            let text: String = (hit.rect.y..hit.rect.bottom())
                .flat_map(|y| (hit.rect.x..hit.rect.right()).map(move |x| (x, y)))
                .map(|pos| buffer[pos].symbol())
                .collect();
            assert!(text.contains("Failed"), "{dashboard:?}: {text}");
            assert!(!text.contains(['☑', '✓']), "{dashboard:?}: {text}");
        }
        }
    }

    #[test]
    fn graph_completion_requires_done_and_keeps_kind_identity() {
        for kind in [
            TaskKind::Standard,
            TaskKind::AgenticLoop,
            TaskKind::PromptUserToCompleteTask,
            TaskKind::AskUser,
        ] {
            let mut task = dag_task(0, kind, Status::Doing, "Task");
            task.execution_state = herdr_trackr::types::ExecutionState::Succeeded;
            let pending = dag_node_buffer(
                &task,
                dag_task_color(&task),
                0,
                true,
                false,
                task_dag_metrics(0),
                0,
                false,
                None,
            );
            assert!(pending.content.iter().any(|cell| cell.symbol() == "☐"));
            assert!(!pending.content.iter().any(|cell| cell.symbol() == "☑"));
            task.status = Status::Done;
            let mut completed = dag_node_buffer(
                &task,
                dag_task_color(&task),
                0,
                false,
                true,
                task_dag_metrics(0),
                0,
                false,
                None,
            );
            assert!(completed.content.iter().any(|cell| cell.symbol() == "☑"));
            if let Some(icon) = task_kind_symbol(kind) {
                assert!(completed.content.iter().any(|cell| cell.symbol() == icon));
            }
            paint_text_checkboxes(&mut completed);
            let index = completed
                .content
                .iter()
                .position(|cell| cell.symbol() == "✓")
                .unwrap();
            assert_eq!(completed.content[index].fg, DAG_COMPLETE);
            assert_eq!(completed.content[index - 1].symbol(), "[");
            assert_eq!(completed.content[index + 1].symbol(), "]");
            assert_eq!(completed.content[index - 1].fg, DAG_NEUTRAL);
            assert_eq!(completed.content[index + 1].fg, DAG_NEUTRAL);
        }
    }

    #[test]
    fn loop_group_hover_animates_condition_and_both_branches_without_changing_text() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.dag_camera_request = DagCameraRequest::None;
        app.tasks = vec![dag_task(0, TaskKind::AgenticLoop, Status::Todo, "Loop")];
        app.tasks[0].task_config = Some(
            serde_json::from_value(serde_json::json!({
                "type": "agentic_loop", "end_condition": "verified",
                "time_limit_minutes": 60
            }))
            .unwrap(),
        );
        let render = |app: &mut App, elapsed_ms| {
            let mut terminal = Terminal::new(TestBackend::new(174, 80)).unwrap();
            let mut geometry = Geometry::default();
            terminal
                .draw(|frame| {
                    render_dag(
                        frame,
                        app,
                        &mut geometry,
                        Rect::new(0, 0, 174, 80),
                        elapsed_ms,
                    );
                })
                .unwrap();
            app.geometry = geometry;
            terminal.backend().buffer().clone()
        };
        let colors = |buffer: &Buffer, label: &str| {
            for y in 0..buffer.area.height {
                let row: String = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect();
                if let Some(start) = row.find(label) {
                    let x = row[..start].width() as u16;
                    return (x..x + label.width() as u16)
                        .map(|x| buffer[(x, y)].fg)
                        .collect::<Vec<_>>();
                }
            }
            panic!("missing visible label: {label}");
        };
        let idle = render(&mut app, 0);
        assert!(
            colors(&idle, "While:")
                .iter()
                .all(|color| *color == DAG_LOOP)
        );
        assert!(
            colors(&idle, "not (verified)")
                .iter()
                .all(|color| *color == Color::Reset)
        );
        let condition = app
            .geometry
            .hits
            .iter()
            .filter(|hit| matches!(hit.target, Target::DagCondition(0)))
            .max_by_key(|hit| hit.rect.width)
            .unwrap()
            .rect;
        for x in [condition.x + 1, condition.right() - 2] {
            for y in [condition.y + 1, condition.bottom() - 2] {
                assert_eq!(
                    idle[(x, y)].bg,
                    DAG_CARD,
                    "rectangle fills former diamond corners"
                );
            }
        }
        app.hovered_task_id = Some(app.tasks[0].id);
        let first = render(&mut app, 50);
        let later = render(&mut app, 700);
        for label in ["Loop", "While:", "not (verified)", "True", "False"] {
            assert_ne!(
                colors(&first, label),
                colors(&later, label),
                "{label} must use the shared clock"
            );
        }
        app.geometry
            .hits
            .retain(|hit| matches!(hit.target, Target::DagCondition(_)));
        assert!(
            continuous_animation_active(&app),
            "visible condition keeps animating without its parent card"
        );
        app.hovered_task_id = None;
        assert!(!continuous_animation_active(&app));
    }

    #[test]
    fn horizontal_fifo_enters_variable_height_loop_without_a_dogleg() {
        let mut app = animation_app();
        app.tasks = vec![
            dag_task(0, TaskKind::Standard, Status::Todo, "Before"),
            dag_task(1, TaskKind::AgenticLoop, Status::Todo, "Loop"),
        ];
        app.tasks[1].task_config = Some(
            serde_json::from_value(serde_json::json!({
                "type": "agentic_loop",
                "end_condition": "verified",
                "time_limit_minutes": 60
            }))
            .unwrap(),
        );
        let mut cache = TaskGraphCache {
            horizontal: true,
            ..Default::default()
        };
        let layout = cache.prepare(
            &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
            &app.native_todos,
            0,
            &kanban_agent_choices(&app),
            &[],
        );
        let route = dag_task_continuation(layout, layout.nodes[0], layout.nodes[1]);
        let center = layout.nodes[0].rect.y + layout.nodes[0].rect.height / 2;
        assert!(route.points.iter().all(|point| point.1 == center));
        assert_eq!(route.points.last().unwrap().0, layout.nodes[1].rect.x - 1);
    }

    #[test]
    fn loop_false_badge_has_no_tail_until_a_fifo_route_is_drawn() {
        let mut app = animation_app();
        app.tasks = vec![
            dag_task(0, TaskKind::AgenticLoop, Status::Todo, "Loop"),
            dag_task(1, TaskKind::Standard, Status::Todo, "After"),
        ];
        for horizontal in [false, true] {
            let mut cache = TaskGraphCache {
                horizontal,
                ..Default::default()
            };
            let layout = cache.prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &kanban_agent_choices(&app),
                &[],
            );
            let group = &layout.loops[0];
            let area = Rect::new(
                0,
                0,
                layout.world_width as u16 + 2,
                layout.world_height as u16 + 2,
            );
            let mut buffer = Buffer::empty(area);
            paint_dag_loop(
                &mut buffer,
                &mut super::super::graphics::Scene::default(),
                DagTransform::new(area, layout, 0, 0, 1.0),
                group,
                &app.tasks[0],
                false,
                DAG_CARD,
                0,
            );
            let x = group.false_badge.x + group.false_badge.width / 2;
            let y = group.false_badge.bottom();
            let (screen_x, screen_y) =
                DagTransform::new(area, layout, 0, 0, 1.0).screen_point(x, y);
            assert_eq!(buffer[(screen_x as u16, screen_y as u16)].symbol(), " ");
            let exit = dag_task_continuation(layout, layout.nodes[0], layout.nodes[1]);
            assert_eq!(exit.points.first(), Some(&(x, y)));
        }
    }

    #[test]
    fn loop_group_reserves_continuation_and_tracks_zoomed_inspection_hits() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.dag_camera_request = DagCameraRequest::None;
        app.tasks = vec![
            dag_task(0, TaskKind::Standard, Status::Done, "Before"),
            dag_task(1, TaskKind::AgenticLoop, Status::Todo, "Owner"),
            dag_task(2, TaskKind::AskUser, Status::Todo, "After"),
        ];
        let condition = format!(
            "done marker exists and {}",
            "界e\u{301} verification ".repeat(80)
        );
        app.tasks[1].task_config = Some(
            serde_json::from_value(serde_json::json!({
                "type":"agentic_loop",
                "end_condition":condition,
                "time_limit_minutes":60
            }))
            .unwrap(),
        );
        let config = app.tasks[1].task_config.clone();
        let layout = TaskGraphCache::default()
            .prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &kanban_agent_choices(&app),
                &[],
            )
            .clone();
        let group = &layout.loops[0];
        assert!(layout.nodes[1].rect.bottom() < group.condition.y);
        assert!(group.condition.bottom() < group.false_badge.y);
        assert!(group.false_badge.bottom() < layout.nodes[2].rect.y);
        assert!(
            group.routes[2]
                .iter()
                .all(|point| point.1 < group.condition.bottom())
        );
        let owner = layout.nodes[1].rect;
        let return_segment = &group.routes[2][group.routes[2].len() - 2..];
        assert_eq!(
            return_segment[1],
            (owner.right(), owner.y + owner.height / 2)
        );
        assert!(return_segment[0].0 > return_segment[1].0);
        assert_eq!(return_segment[0].1, return_segment[1].1);
        for &(x, y) in group.routes.iter().flatten() {
            assert!(x >= 0 && x < layout.world_width);
            assert!(y >= 0 && y < layout.world_height);
        }
        for width in [40, 174] {
            let mut terminal = Terminal::new(TestBackend::new(width, 43)).unwrap();
            for zoom in 0..DAG_ZOOM_LEVELS {
                app.connections.scene.reset(true);
                app.dag_zoom = zoom;
                let scale = dag_scale(zoom);
                app.dag_pan_x = ((group.condition.x + group.condition.width / 2) as f64 * scale
                    - f64::from(width) / 2.0)
                    .round() as i32;
                app.dag_pan_y = ((group.condition.y + group.condition.height / 2) as f64 * scale
                    - 21.0)
                    .round() as i32;
                let mut geometry = Geometry::default();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        render_dag(frame, &mut app, &mut geometry, area, 0);
                    })
                    .unwrap();
                let transform = DagTransform::new(
                    dag_viewport(Rect::new(0, 0, width, 43)),
                    &layout,
                    app.dag_pan_x,
                    app.dag_pan_y,
                    scale,
                );
                let expected = transform.clipped_rect(group.condition).unwrap();
                assert!(geometry.hits.iter().any(|hit| {
                    matches!(hit.target, Target::DagCondition(1)) && hit.rect == expected
                }));
                assert!(geometry.fifo_drop_hits.iter().all(|(rect, destination)| {
                    *destination != 2 || rect.y >= expected.bottom()
                }));
                assert_eq!(app.tasks[1].task_config, config);
            }
        }
    }

    #[test]
    fn saved_connection_from_loop_remains_selectable_at_destination() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.dag_camera_request = DagCameraRequest::None;
        app.tasks = vec![
            dag_task(0, TaskKind::AgenticLoop, Status::Todo, "Loop"),
            dag_task(1, TaskKind::Standard, Status::Todo, "Destination"),
        ];
        app.tasks[0].task_config = Some(
            serde_json::from_value(serde_json::json!({
                "type": "agentic_loop", "end_condition": "verified",
                "time_limit_minutes": 60
            }))
            .unwrap(),
        );
        app.connections.connections.push(serde_json::json!({
            "id": "saved", "configuration": {
                "source": super::super::connection::task_ref(app.tasks[0].id),
                "options": [{
                    "id": "next",
                    "target": super::super::connection::task_ref(app.tasks[1].id)
                }]
            }
        }));
        let mut terminal = Terminal::new(TestBackend::new(174, 80)).unwrap();
        let mut geometry = Geometry::default();
        terminal
            .draw(|frame| render_dag(frame, &mut app, &mut geometry, Rect::new(0, 0, 174, 80), 0))
            .unwrap();
        let destination = geometry
            .hits
            .iter()
            .find(|hit| matches!(hit.target, Target::DagTask(1)))
            .unwrap()
            .rect;
        let tip = (destination.right(), destination.y + destination.height / 2);
        assert_eq!(
            app.connections
                .arrow_hits
                .iter()
                .find_map(|(rect, id)| { contains(*rect, tip.0, tip.1).then_some(id.as_str()) }),
            Some("saved")
        );
    }

    #[test]
    fn selected_or_hovered_plain_kanban_task_has_no_disclosure_chevron() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Kanban;
        app.tasks = vec![dag_task(0, TaskKind::Standard, Status::Todo, "asdf")];
        app.column = 0;
        app.selected[0] = 0;
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        for selection_hidden in [false, true] {
            app.selection_hidden = selection_hidden;
            app.hovered_task_id = selection_hidden.then_some(app.tasks[0].id);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let buffer = terminal.backend().buffer();
            let title_row = (0..buffer.area.height)
                .find(|&y| {
                    (0..40)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                        .contains("asdf")
                })
                .expect("ordinary task title remains visible");
            assert!(
                (0..40).all(|x| !matches!(buffer[(x, title_row)].symbol(), "›" | "⌄")),
                "selection and hover must not look like checklist disclosure"
            );
            assert!(
                !app.geometry
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.target, Target::ChecklistToggle(_)))
            );
        }
    }

    #[test]
    fn kanban_oversized_checklist_scrolls_every_row_and_graph_collapse_rebuilds_routes() {
        use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = ordered_todo_app(&[2]);
        app.tasks[0].status = Status::Todo;
        let Some(TaskConfig::TodoList { phases }) = &mut app.tasks[0].task_config else {
            unreachable!()
        };
        phases[0].title =
            "A complete phase title that wraps across several lines without truncation".into();
        phases[0].items[0].content = (0..300)
            .map(|index| format!("detail {index:03} complete\n"))
            .collect();
        phases[0].items[1].content = "FINAL CHECKLIST CONTENT".into();
        assert!(app.native_todos.expanded(&app.tasks[0]));
        let mut cache = TaskGraphCache::default();
        let expanded = cache
            .prepare(
                &DisplayTasks::new(&app.tasks, &[], None, app.task_numbers()),
                &app.native_todos,
                0,
                &[],
                &[],
            )
            .clone();
        assert!(!expanded.todo_routes.is_empty());
        app.set_dashboard_view(DashboardView::Kanban);
        let mut terminal = Terminal::new(TestBackend::new(174, 40)).unwrap();
        let mut seen = String::new();
        for _ in 0..120 {
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let buffer = terminal.backend().buffer();
            for y in 0..buffer.area.height {
                for x in 0..buffer.area.width {
                    seen.push_str(buffer[(x, y)].symbol());
                }
                seen.push('\n');
            }
            let body = app
                .geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::ChecklistBody(0)))
                .unwrap()
                .rect;
            assert!(
                app.geometry
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.target, Target::ChecklistToggle(0)))
            );
            app.mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: body.x,
                row: body.y,
                modifiers: KeyModifiers::NONE,
            });
        }
        for index in 0..300 {
            assert!(
                seen.contains(&format!("detail {index:03} complete")),
                "missing row {index}"
            );
        }
        assert!(seen.contains("FINAL CHECKLIST CONTENT"));
        assert!(seen.contains("without truncation"));
        app.set_dashboard_view(DashboardView::Dag);
        assert!(app.native_todos.expanded(&app.tasks[0]));
        app.native_todos.toggle(&app.tasks[0]);
        let collapsed = cache.prepare(
            &DisplayTasks::new(&app.tasks, &[], None, app.task_numbers()),
            &app.native_todos,
            0,
            &[],
            &[],
        );
        assert!(collapsed.children.is_empty());
        assert!(collapsed.todo_routes.is_empty());
        assert!(collapsed.world_height < expanded.world_height);
    }

    #[test]
    fn loop_checklist_is_repeated_before_condition_and_false_only_reaches_successor() {
        use herdr_trackr::todos::{TodoList, TodoLists};
        use serde_json::json;
        let mut app = animation_app();
        app.tasks = vec![
            dag_task(0, TaskKind::AgenticLoop, Status::Doing, "Repeated body"),
            dag_task(1, TaskKind::Standard, Status::Todo, "Outside loop"),
        ];
        let list: TodoList = serde_json::from_value(json!({
            "present":true,"id":uuid::Uuid::from_u128(50),"project_id":app.tasks[0].project_id,
            "source_id":uuid::Uuid::from_u128(51),"binding_id":uuid::Uuid::from_u128(52),
            "task_id":app.tasks[0].id,"session_id":"session","source_instance_id":uuid::Uuid::from_u128(53),
            "branch_id":"branch","generation_id":"generation","native_revision":"r1",
            "source_sequence":1,"current":true,"synchronization":"live","identity_ambiguous":false,
            "phases":([0,2,0,1,0].iter().enumerate().map(|(phase, &count)| json!({
                "id":uuid::Uuid::from_u128(100 + phase as u128),"title":format!("Phase {phase}"),
                "closed":0,"completed":0,"abandoned":0,"total":count,
                "items":(0..count).map(|item| json!({
                    "id":uuid::Uuid::from_u128(1000 + phase as u128 * 10 + item as u128),
                    "content":format!("Repeated item {phase}.{item}"),
                    "status":"pending","blocker":null,"execution":null
                })).collect::<Vec<_>>()
            })).collect::<Vec<_>>())
        })).unwrap();
        app.native_todos
            .receive(Ok(TodoLists { lists: vec![list] }));
        for count in [1, 2] {
            let display = DisplayTasks::new(&app.tasks[..count], &[], app.project_id, app.task_numbers());
            let layout = dag_task_layout(&display, &app.native_todos, 0);
            let group = &layout.loops[0];
            let owner = layout.nodes[0];
            assert_eq!(
                layout
                    .children
                    .iter()
                    .filter(|child| child.item.is_some())
                    .count(),
                3
            );
            for rect in layout
                .children
                .iter()
                .map(|child| child.rect)
                .chain(layout.phases.iter().map(|phase| phase.rect))
            {
                assert!(rect.y > owner.rect.bottom());
                assert!(
                    rect.bottom() < group.condition.y,
                    "loop body must precede its condition"
                );
                assert!(
                    rect.right() < group.routes[2][1].0,
                    "True return must enclose the full body"
                );
            }
            assert_eq!(
                layout.todo_routes[0].points[0],
                (owner.exit_x, owner.rect.bottom())
            );
            let last = layout
                .children
                .iter()
                .rfind(|child| child.item.is_some())
                .unwrap()
                .rect;
            assert_eq!(group.routes[0][0], (last.x + last.width / 2, last.bottom()));
            assert_eq!(
                group.routes[0].last(),
                Some(&(owner.exit_x, group.condition.y - 1))
            );
            let mut routed = layout.clone();
            routed
                .todo_routes
                .push(DagTodoRoute::new(0, group.routes[0].clone(), true));
            if count == 2 {
                let successor = layout.nodes[1];
                let exit = dag_task_continuation(&layout, owner, successor);
                assert!(successor.rect.y > group.false_badge.bottom());
                assert!(
                    exit.points
                        .iter()
                        .all(|point| point.1 >= group.false_badge.bottom())
                );
                assert_eq!(
                    exit.points.last(),
                    Some(&(successor.exit_x, successor.rect.y - 1))
                );
                routed.todo_routes.push(exit);
            }
            assert_todo_routes_clear(&routed);
        }
        app.dashboard_view = DashboardView::Dag;
        app.connections.scene.enabled = true;
        let original = app.tasks.clone();
        for zoom in 0..DAG_ZOOM_LEVELS {
            app.dag_zoom = zoom;
            app.dag_selected = 0;
            app.dag_camera_request = DagCameraRequest::CenterSelected;
            render_app(&mut app, 174, 80);
            let control = app
                .geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::ChecklistToggle(0)))
                .expect("loop checklist disclosure")
                .rect;
            app.dag_selected = 1;
            for expanded in [false, true] {
                app.mouse(crossterm::event::MouseEvent {
                    kind: crossterm::event::MouseEventKind::Down(
                        crossterm::event::MouseButton::Left,
                    ),
                    column: control.x,
                    row: control.y,
                    modifiers: crossterm::event::KeyModifiers::NONE,
                });
                assert_eq!(
                    app.native_todos.expanded(&app.tasks[0]),
                    expanded,
                    "zoom {zoom}"
                );
                render_app(&mut app, 174, 80);
                assert_eq!(
                    app.geometry
                        .hits
                        .iter()
                        .any(|hit| matches!(hit.target, Target::TodoChild { .. })),
                    expanded,
                    "loop checklist visibility at zoom {zoom}"
                );
                assert!(app.task_drag.is_none());
                assert_eq!(app.dag_selected, 1, "disclosure must not select its owner");
                assert_eq!(app.tasks, original);
            }
        }
        app.native_todos.toggle(&app.tasks[0]);
        let collapsed = dag_task_layout(
            &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
            &app.native_todos,
            0,
        );
        assert!(collapsed.children.is_empty());
        assert_eq!(
            collapsed.loops[0].routes[0][0],
            (collapsed.nodes[0].exit_x, collapsed.nodes[0].rect.bottom(),)
        );
        assert!(collapsed.loops[0].condition.y < collapsed.nodes[1].rect.y);
    }

    fn ordered_todo_app(counts: &[usize]) -> App {
        use herdr_trackr::types::{TodoItemDefinition, TodoPhaseDefinition};
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.dag_camera_request = DagCameraRequest::None;
        app.tasks = vec![
            dag_task(0, TaskKind::Standard, Status::Doing, "Ordered plan"),
            dag_task(1, TaskKind::Standard, Status::Todo, "Continuation"),
        ];
        app.tasks[0].task_config = Some(TaskConfig::TodoList {
            phases: counts
                .iter()
                .enumerate()
                .map(|(phase, &count)| TodoPhaseDefinition {
                    id: uuid::Uuid::from_u128(100 + phase as u128),
                    title: format!("Phase {phase}"),
                    items: (0..count)
                        .map(|item| TodoItemDefinition {
                            id: uuid::Uuid::from_u128(1000 + phase as u128 * 100 + item as u128),
                            // Vary wrapped height to catch overlap with the following item.
                            content: format!(
                                "Item {phase}.{item}\n{}",
                                "wrapped detail ".repeat(if item % 4 == 1 { 30 } else { 1 })
                            ),
                            execution: None,
                        })
                        .collect(),
                })
                .collect(),
        });
        app
    }

    #[test]
    fn graph_drag_group_preserves_parent_phase_item_and_connector_offsets() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mouse = |app: &mut App, kind, x, y| app.mouse(MouseEvent {
            kind, column: x, row: y, modifiers: KeyModifiers::NONE,
        });
        for horizontal in [false, true] {
            for (pixels, zoom) in [(false, DAG_DEFAULT_ZOOM), (true, 1), (true, DAG_DEFAULT_ZOOM + 1)] {
                for grabbed in [None, Some(None), Some(Some(0))] {
                    let mut app = ordered_todo_app(&[1, 1]);
                    app.tasks.truncate(1);
                    app.dag_horizontal = horizontal;
                    app.connections.scene.enabled = pixels;
                    app.dag_zoom = zoom;
                    render_app(&mut app, 220, 140);
                    let project = app.geometry.dag_projection.unwrap();
                    let layout = &app.task_graph.layout;
                    let root = layout.nodes[0].rect;
                    let grabbed_rect = grabbed.map_or(root, |item| layout.children.iter()
                        .find(|child| child.phase == 1 && child.item == item).unwrap().rect);
                    let rect = project.clipped_rect(grabbed_rect).unwrap();
                    let point = (rect.x + rect.width / 2, rect.y + rect.height / 2);
                    assert!(match (grabbed, app.geometry.target(point.0, point.1)) {
                        (None, Some((Target::DagTask(0), _))) => true,
                        (Some(item), Some((Target::TodoChild { task: 0, phase: 1, item: found }, _))) => item == found,
                        _ => false,
                    });
                    mouse(&mut app, MouseEventKind::Down(MouseButton::Left), point.0, point.1);
                    mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), point.0 + 7, point.1 + 2);
                    let frame = render_app(&mut app, 220, 140);
                    assert!(app.task_drag.as_ref().unwrap().moved);
                    assert_eq!(app.native_todos.focus, None);
                    let scene = &mut app.task_drag_scene;
                    let ghost = scene.graph_transform().unwrap();
                    let buffer = scene.take_graph_buffer();
                    let ink = buffer.content.iter().map(|cell| cell.symbol()).collect::<String>();
                    for text in ["Ordered", "Phase 0", "Phase 1", "Item 0.0", "Item 1.0"] {
                        assert!(ink.contains(text), "missing {text} on drag surface");
                    }
                    let layout = &app.task_graph.layout;
                    let shifted = |x: i32, y: i32| {
                        let (x, y) = project.precise_point(f64::from(x), f64::from(y));
                        (x + 7.0, y + 2.0)
                    };
                    if pixels {
                        for bounds in std::iter::once(root)
                            .chain(layout.phases.iter().map(|p| p.rect))
                            .chain(layout.children.iter().filter(|c| c.item.is_some()).map(|c| c.rect))
                        {
                            let (x, y) = shifted(bounds.x, bounds.y);
                            assert!(scene.graph_boxes.iter().any(|b| {
                                let (px, py) = ghost.point(f64::from(b.bounds.x), f64::from(b.bounds.y));
                                (px - x).abs() < 0.0001 && (py - y).abs() < 0.0001
                                    && b.bounds.width == bounds.width && b.bounds.height == bounds.height
                            }), "missing translated graph box for {bounds:?}");
                        }
                    } else {
                        for child in layout.children.iter().filter(|child| child.item.is_some()) {
                            let (x, y) = shifted(child.rect.x, child.rect.y);
                            assert_eq!(frame[(x as u16, y as u16)].symbol(), "╭");
                        }
                        assert!(layout.todo_routes.iter().flat_map(|route| route.points.iter()).any(|&(x, y)| {
                            let (x, y) = shifted(x, y);
                            matches!(frame[(x as u16, y as u16)].symbol(), "▼" | "▶" | "◀" | "▲" | "╶" | "╷")
                        }), "the moving group must paint its internal paths");
                    }
                    assert_eq!(app.tasks[0].title, "Ordered plan");
                }
            }
        }
    }

    #[test]
    fn successful_parent_retracts_preview_in_both_views_without_inventing_item_results() {
        let mut app = ordered_todo_app(&[1]);
        app.tasks.truncate(1);
        app.tasks[0].subagents = serde_json::from_value(serde_json::json!([
            {"id":"child","agent":"scout","task":"Inspect","status":"completed","result":"ok"}
        ])).unwrap();
        for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
            app.set_dashboard_view(dashboard);
            app.select_task_in_view(app.tasks[0].id, dashboard);
            let body_visible = |app: &mut App| {
                render_app(app, 180, 80);
                app.geometry.hits.iter().any(|hit| matches!(hit.target,
                    Target::ChecklistBody(0) | Target::TodoChild { task: 0, .. }))
            };
            for state in [ExecutionState::Running, ExecutionState::Failed, ExecutionState::Idle] {
                app.tasks[0].execution_state = state;
                app.native_todos.reconcile(&app.tasks);
                assert!(body_visible(&mut app), "child success is not parent/list success");
            }
            app.tasks[0].execution_state = ExecutionState::Succeeded;
            app.native_todos.reconcile(&app.tasks);
            assert!(!body_visible(&mut app));
            app.native_todos.toggle(&app.tasks[0]);
            app.native_todos.reconcile(&app.tasks);
            assert!(body_visible(&mut app), "manual reopen survives a poll");
            let list = app.native_todos.checklist(&app.tasks[0]).unwrap();
            assert!(matches!(list, super::super::todos::Checklist::Preview(_)));
            assert_ne!(list.phase(0).item(0).status, "completed");
        }
    }

    #[test]
    fn todo_graph_phase_text_and_dotted_item_outline_follow_current_owner_color() {
        let mut app = ordered_todo_app(&[1]);
        app.tasks.truncate(1);
        let owner = herdr_trackr::types::ManagedAgent {
            id: uuid::Uuid::from_u128(40),
            project_id: app.project_id.unwrap(),
            name: "Owner".into(),
            model: "provider/model".into(),
            color: "#f38ba8".into(),
            paused: false,
        };
        app.tasks[0].agent_id = Some(owner.id);
        app.tasks[0].assigned_agent = Some(owner.clone());
        app.managed_agents.push(owner);
        app.kanban_agent = Some(super::super::KanbanAgent::Managed(uuid::Uuid::from_u128(
            40,
        )));
        for (hex, expected) in [
            ("#f38ba8", Color::Rgb(243, 139, 168)),
            ("#a6e3a1", Color::Rgb(166, 227, 161)),
        ] {
            app.managed_agents[0].color = hex.into();
            let buffer = render_app(&mut app, 160, 80);
            let phase = app
                .geometry
                .hits
                .iter()
                .find(|hit| {
                    matches!(
                        hit.target,
                        Target::TodoChild {
                            task: 0,
                            phase: 0,
                            item: None
                        }
                    )
                })
                .expect("visible phase heading")
                .rect;
            let heading_ink = (phase.y..phase.bottom())
                .flat_map(|y| (phase.x..phase.right()).map(move |x| (x, y)))
                .find(|&(x, y)| buffer[(x, y)].symbol().chars().any(char::is_alphabetic))
                .expect("phase heading text");
            assert_eq!(buffer[heading_ink].fg, expected);
            let item = app
                .geometry
                .hits
                .iter()
                .find(|hit| {
                    matches!(
                        hit.target,
                        Target::TodoChild {
                            task: 0,
                            phase: 0,
                            item: Some(0)
                        }
                    )
                })
                .expect("visible checklist item")
                .rect;
            assert_eq!(buffer[(item.x, item.y)].symbol(), "╭");
            assert_eq!(buffer[(item.x, item.y)].fg, expected);
        }
    }

    #[test]
    fn empty_owner_camera_survives_rotation_refresh_and_project_restore() {
        let mut app = ordered_todo_app(&[1]);
        app.managed_agents = (40..44)
            .map(|id| herdr_trackr::types::ManagedAgent {
                id: uuid::Uuid::from_u128(id),
                project_id: app.project_id.unwrap(),
                name: format!("Owner {id}"),
                model: "provider/model".into(),
                color: "#89b4fa".into(),
                paused: false,
            })
            .collect();
        for task in &mut app.tasks {
            task.assigned_agent = Some(app.managed_agents[0].clone());
            task.agent_id = Some(app.managed_agents[0].id);
        }
        let original = app.tasks.clone();
        render_app(&mut app, 160, 60);
        assert_eq!(app.task_graph.layout.agent_lanes.len(), 4);
        let owner = super::super::KanbanAgent::Managed(uuid::Uuid::from_u128(43));
        app.set_kanban_agent(Some(owner.clone()));
        for _ in 0..2 {
            app.toggle_dag_direction();
            render_app(&mut app, 160, 60);
            assert!(app.selected_task().is_none());
            let lane = app
                .task_graph
                .layout
                .agent_lanes
                .iter()
                .find(|lane| lane.agent == owner)
                .unwrap();
            let viewport = dag_viewport(app.geometry.dag);
            let transform = DagTransform::new(
                viewport,
                &app.task_graph.layout,
                app.dag_pan_x,
                app.dag_pan_y,
                dag_scale(app.dag_zoom),
            );
            let point = transform.screen_point(lane.first_task.0, lane.first_task.1);
            assert!((point.0 - i32::from(viewport.x + viewport.width / 2)).abs() <= 1);
            assert!((point.1 - i32::from(viewport.y + viewport.height / 3)).abs() <= 1);
        }
        app.capture_project_navigation();
        app.selection_hidden = false;
        app.kanban_agent = None;
        app.tasks.clear();
        app.restore_project_navigation(app.project_id.unwrap());
        app.update_sender
            .send(super::super::Update::Snapshot(
                Ok(herdr_trackr::types::TaskList {
                    tasks: original.clone(),
                    managed_agents: app.managed_agents.clone(),
                    ordering_version: 0,
                    default_model: None,
                    afk_deletions: Vec::new(),
                }),
                Ok(herdr_trackr::types::QueueState::default()),
            ))
            .unwrap();
        app.receive();
        render_app(&mut app, 160, 60);
        assert_eq!(app.kanban_agent, Some(owner));
        assert!(app.selected_task().is_none());
        assert_eq!(app.tasks, original);
        app.dag_pan_x += 7;
        app.dag_pan_y += 3;
        render_app(&mut app, 160, 60);
        let panned = (app.dag_pan_x, app.dag_pan_y);
        app.update_sender
            .send(super::super::Update::Snapshot(
                Ok(herdr_trackr::types::TaskList {
                    tasks: original.clone(),
                    managed_agents: app.managed_agents.clone(),
                    ordering_version: 0,
                    default_model: None,
                    afk_deletions: Vec::new(),
                }),
                Ok(herdr_trackr::types::QueueState::default()),
            ))
            .unwrap();
        app.receive();
        render_app(&mut app, 160, 60);
        assert_eq!(
            (app.dag_pan_x, app.dag_pan_y),
            panned,
            "polling must not undo manual panning"
        );
        assert!(app.selected_task().is_none());
        app.set_kanban_agent(None);
        render_app(&mut app, 160, 60);
        assert_eq!(app.task_graph.layout.agent_lanes.len(), 4);
        app.dag_pan_x = 10;
        app.set_kanban_agent(Some(super::super::KanbanAgent::Managed(
            uuid::Uuid::from_u128(99),
        )));
        render_app(&mut app, 160, 60);
        assert_eq!(
            app.dag_pan_x, 10,
            "unavailable identity must not redirect to pan zero"
        );
        assert!(app.selected_task().is_none());
    }

    #[test]
    fn lane_header_falls_back_to_bot_and_name_before_model_is_clipped() {
        for horizontal in [false, true] {
            let mut header = super::super::graphics::GraphLaneHeader {
                viewport: Rect::new(0, 0, 80, 40),
                selected_offset: None,
                start: None,
                end: None,
                center: if horizontal { 20.0 } else { 40.0 },
                horizontal,
                color: MAUVE,
                label: "Agent 2  provider/exact-model".into(),
                columns: "Agent 2  provider/exact-model".width(),
                compact_label: "Agent 2".into(),
                compact_columns: "Agent 2".width(),
            };
            let read_caption = |header: &super::super::graphics::GraphLaneHeader| {
                let mut buffer = Buffer::empty(header.viewport);
                paint_dag_lane_header(&mut buffer, header);
                let rect = header.hit_rect();
                let row = |y| {
                    (rect.x..rect.right())
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                        .trim()
                        .to_owned()
                };
                if horizontal {
                    (rect.y..rect.bottom()).rev().map(row).collect::<String>()
                } else {
                    row(rect.y)
                }
            };
            let full = read_caption(&header);
            assert!(full.contains("🤖"));
            assert!(full.contains("provider/exact-model"));
            let baseline = header.viewport;
            if horizontal {
                header.viewport.height = 12;
            } else {
                header.viewport.width = 12;
            }
            header.center = 6.0;
            let compact = read_caption(&header);
            assert!(compact.contains("🤖"));
            assert!(compact.contains(if horizontal { "Agent2" } else { "Agent 2" }));
            assert!(!compact.contains("provider"));
            assert!(!compact.contains("exact-model"));
            header.viewport = baseline;
            header.center = if horizontal { 20.0 } else { 40.0 };
            assert_eq!(read_caption(&header), full);
        }
    }

    #[test]
    fn pinned_heading_stays_screen_anchored_through_zoom_and_pan() {
        let mut app = ordered_todo_app(&[20]);
        for task in &mut app.tasks {
            task.agent_binding = Some(herdr_trackr::types::TaskAgentBinding {
                agent_id: "long-heading".into(),
                tab_id: "long-heading-tab".into(),
                name: "An owner with a deliberately very long descriptive name".into(),
                model: "provider/very-long-exact-model-version-without-truncation".into(),
            });
        }
        app.connections.scene.enabled = true;
        for _ in 0..2 {
            for zoom in [DAG_DEFAULT_ZOOM, 7, 9, DAG_ZOOM_LEVELS - 1] {
                app.dag_zoom = zoom;
                let mut first = None;
                for pan in 0..4 {
                    if app.task_graph.layout.horizontal {
                        app.dag_pan_x = pan;
                    } else {
                        app.dag_pan_y = pan;
                    }
                    render_app(&mut app, 320, 60);
                    let frame = app.geometry.dag;
                    let rect = app.geometry.dag_headings[0].0;
                    assert_eq!(*first.get_or_insert(rect), rect);
                    assert_eq!(rect.intersection(frame), rect);
                    let scene = &app.dag_labels_scene;
                    let header = &scene.graph_lane_headers[0];
                    if header.horizontal {
                        assert_eq!(rect.x, frame.x);
                    } else {
                        assert_eq!(rect.y, frame.y);
                    }
                }
            }
            app.toggle_dag_direction();
            render_app(&mut app, 320, 60);
        }
    }

    #[test]
    fn popup_points_clamp_without_losing_zero_or_original_origin() {
        for area in [Rect::new(0, 0, 146, 21), Rect::new(4, 3, 120, 40)] {
            for point in [(0, 0), (17, 5), (145, 20), (u16::MAX, u16::MAX)] {
                let anchor = Rect::new(point.0, point.1, 0, 0);
                let panel = project_popup_rect(anchor, 38, 10, area);
                assert_eq!(panel.intersection(area), panel);
                assert_eq!(panel.x, point.0.clamp(area.x, area.right() - 38));
                assert_eq!(panel.y, point.1.clamp(area.y, area.bottom() - 10));
                let small = Rect::new(area.x, area.y, 20, 8);
                assert_eq!(project_popup_rect(anchor, 38, 10, small), small);
                assert_eq!(project_popup_rect(anchor, 38, 10, area), panel);
            }
        }
    }

    #[test]
    fn short_graph_controls_keep_labels_inside_bordered_hit_boxes() {
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.connections.scene.enabled = true;
        let id = uuid::Uuid::from_u128(903);
        app.managed_agents.push(herdr_trackr::types::ManagedAgent {
            id, project_id: app.project_id.unwrap(), name: "Owner".into(),
            model: "provider/model".into(), color: "#89b4fa".into(), paused: true,
        });
        for size in [(146, 21), (120, 40)] {
            render_app(&mut app, size.0, size.1);
            app.roster.context_action(&super::super::KanbanAgent::Managed(id),
                true, &app.managed_agents, &app.models, &app.work);
            app.roster.context_origin = Some((80, 10));
            render_app(&mut app, size.0, size.1);
            for target in [Target::DagZoom, Target::DagDirection, Target::CleanCompleted] {
                let hit = app.geometry.hits.iter().find(|hit|
                    std::mem::discriminant(&hit.target) == std::mem::discriminant(&target)).unwrap();
                assert_eq!(hit.rect.height, 3);
                let button = app.header_scene.buttons.iter().find(|b| b.rect == hit.rect).unwrap();
                assert_eq!(button.label, rounded().inner(hit.rect));
                assert!(app.header_scene.menu_labels.iter().any(|label|
                    !label.text.is_empty() && label.rect.intersection(button.label) == label.rect));
            }
        }
        for height in 1..12 {
            let viewport = Rect::new(1, 2, 144, height);
            let controls = graph_control_rects(viewport);
            for (i, rect) in controls.iter().enumerate() {
                assert_eq!(rect.intersection(viewport), *rect);
                assert_ne!(rect.height, 2);
                assert!(controls[..i].iter().all(|other| !other.intersects(*rect)));
            }
        }
    }

    #[test]
    fn lane_context_captures_the_full_band_in_both_orientations() {
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.connections.scene.enabled = true;
        let id = uuid::Uuid::from_u128(902);
        app.managed_agents.push(herdr_trackr::types::ManagedAgent {
            id, project_id: app.project_id.unwrap(), name: "Owner".into(),
            model: "provider/model".into(), color: "#89b4fa".into(), paused: true,
        });
        for horizontal in [false, true] {
            app.dag_horizontal = horizontal;
            for size in [(120, 40), (146, 21)] {
                app.dag_pan_x = 7;
                app.dag_pan_y = 5;
                render_app(&mut app, size.0, size.1);
                let frame = app.geometry.dag;
                let edge = if horizontal { (frame.x, frame.bottom() - 1) }
                    else { (frame.right() - 1, frame.y) };
                assert!(app.geometry.dag_heading_at(edge.0, edge.1),
                    "visible half-cell frame strips must accept header clicks");
                app.mouse(crossterm::event::MouseEvent {
                    kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
                    column: edge.0, row: edge.1, modifiers: crossterm::event::KeyModifiers::NONE,
                });
                assert!(app.graph_lane_menu_key(crossterm::event::KeyCode::Null.into()));
                app.graph_lane_menu_key(crossterm::event::KeyCode::Esc.into());
                for (band, _) in &app.geometry.dag_context_headers {
                    assert!(app.geometry.dag_headings.iter().any(|(rect, _)| rect == band));
                    for (x, y) in [(band.x, band.y), (band.right() - 1, band.bottom() - 1)] {
                        let covered = app.geometry.hits.iter().any(|hit|
                            matches!(hit.target, Target::DagZoom | Target::DagDirection | Target::CleanCompleted)
                                && contains(hit.rect, x, y));
                        assert_eq!(app.geometry.dag_heading_at(x, y), !covered);
                    }
                }
            }
        }
    }

    #[test]
    fn lane_heading_blocks_covered_cards_disclosures_edges_and_reorder_targets() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut app = ordered_todo_app(&[20]);
        app.connections.scene.enabled = true;
        render_app(&mut app, 160, 60);
        let child = app.task_graph.layout.children[10].rect;
        app.dag_pan_y = child.y;
        app.select_task_in_view(app.tasks[1].id, DashboardView::Dag);
        render_app(&mut app, 160, 60);
        let heading = app.geometry.dag_headings[0].0;
        let covered = app
            .geometry
            .hits
            .iter()
            .find(|hit| {
                matches!(hit.target, Target::TodoChild { .. })
                    && !hit.rect.intersection(heading).is_empty()
            })
            .expect("the pinned heading covers a checklist item")
            .rect
            .intersection(heading);
        let point = (covered.x, covered.y);
        let expanded = app.native_todos.expanded(&app.tasks[0]);
        assert!(app.selected_task().is_some());
        for target in [
            Target::DagTask(0),
            Target::ChecklistToggle(0),
            Target::TodoChild {
                task: 0,
                phase: 0,
                item: Some(10),
            },
        ] {
            app.geometry.hits.push(Hit::plain(covered, target));
            app.geometry.fifo_drop_hits.push((covered, 0));
            app.connections
                .arrow_hits
                .push((covered, "covered-edge".into()));
            for kind in [
                MouseEventKind::Moved,
                MouseEventKind::Down(MouseButton::Left),
            ] {
                app.mouse(MouseEvent {
                    kind,
                    column: point.0,
                    row: point.1,
                    modifiers: KeyModifiers::NONE,
                });
            }
            assert!(app.geometry.target(point.0, point.1).is_none());
            assert!(app.task_drop_target(point.0, point.1).is_none());
            assert_eq!(app.native_todos.expanded(&app.tasks[0]), expanded);
            assert!(app.selected_task().is_none());
            assert!(app.graph_lanes.selected(&app.geometry.dag_headings[0].1));
            assert!(app.native_todos.focus.is_none());
            assert!(app.connections.selected.is_none());
            assert!(app.connections.hovered_route.is_none());
            assert!(app.task_drag.is_none());
        }
        // A foreground popup covering the heading must still receive its own actions.
        app.geometry
            .hits
            .push(Hit::plain(covered, Target::ProjectPopup));
        app.geometry.hits.push(Hit::plain(covered, Target::Cancel));
        assert!(matches!(
            app.geometry.target(point.0, point.1),
            Some((Target::Cancel, _))
        ));
    }

    fn assert_todo_routes_clear(layout: &DagLayout) {
        for route in &layout.todo_routes {
            for segment in route.points.windows(2) {
                assert!(segment[0].0 == segment[1].0 || segment[0].1 == segment[1].1);
            }
            for obstacle in route.obstacles() {
                for rect in layout
                    .children
                    .iter()
                    .map(|child| child.rect)
                    .chain(layout.nodes.iter().map(|node| node.rect))
                {
                    assert!(
                        obstacle.right() <= rect.x
                            || obstacle.x >= rect.right()
                            || obstacle.bottom() <= rect.y
                            || obstacle.y >= rect.bottom(),
                        "route {:?} crosses card {rect:?}",
                        route.points
                    );
                }
            }
        }
    }

    #[test]
    fn horizontal_graph_keeps_owner_blocks_upright_and_continuations_clear() {
        let mut app = ordered_todo_app(&[2, 0, 1]);
        app.tasks
            .push(dag_task(2, TaskKind::AgenticLoop, Status::Todo, "Loop"));
        app.tasks[2].task_config = Some(
            serde_json::from_value(serde_json::json!({
                "type": "agentic_loop", "end_condition": "verified",
                "time_limit_minutes": 60
            }))
            .unwrap(),
        );
        app.tasks
            .push(dag_task(3, TaskKind::Standard, Status::Todo, "After loop"));
        let mut layout = dag_task_layout(
            &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
            &app.native_todos,
            0,
        );
        let vertical = layout.clone();
        layout.horizontal = true;
        layout.arrange_agent_lanes(&DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()), &[], &[]);
        assert!(
            layout
                .nodes
                .windows(2)
                .all(|pair| pair[0].rect.right() < pair[1].rect.x
                    && pair[0].rect.y + pair[0].rect.height / 2
                        == pair[1].rect.y + pair[1].rect.height / 2)
        );
        for (before, after) in vertical.nodes.iter().zip(&layout.nodes) {
            assert_eq!(
                (before.rect.width, before.rect.height),
                (after.rect.width, after.rect.height)
            );
        }
        let owner = layout.nodes[0].rect;
        assert!(
            layout
                .children
                .iter()
                .all(|child| child.rect.y > owner.bottom()
                    && child.rect.right() < layout.nodes[1].rect.x)
        );
        for route in &layout.continuation_routes {
            assert_eq!(dag_route_cells(&route.points).last().unwrap().symbol, "▶");
        }
        let group = &layout.loops[0];
        assert!(group.condition.y > layout.nodes[2].rect.bottom());
        assert!(
            group.routes.iter().flatten().all(|&(x, y)| x >= 0
                && x < layout.world_width
                && y >= 0
                && y < layout.world_height)
        );
        layout.todo_routes.extend(layout.continuation_routes.clone());
        assert_todo_routes_clear(&layout);
    }

    #[test]
    fn agent_lanes_preserve_owner_blocks_and_routes() {
        use herdr_trackr::types::TaskAgentBinding;
        let mut app = ordered_todo_app(&[2, 0, 1]);
        app.tasks
            .push(dag_task(2, TaskKind::AgenticLoop, Status::Todo, "Loop"));
        app.tasks[2].task_config = Some(
            serde_json::from_value(serde_json::json!({
                "type": "agentic_loop", "end_condition": "verified", "time_limit_minutes": 60
            }))
            .unwrap(),
        );
        app.tasks
            .push(dag_task(3, TaskKind::Standard, Status::Todo, "After loop"));
        for (index, task) in app.tasks.iter_mut().enumerate() {
            task.agent_binding = Some(TaskAgentBinding {
                agent_id: format!("lane-{}", index % 2),
                tab_id: format!("tab-{}", index % 2),
                name: "Same readable name".into(),
                model: "openai-codex/gpt-6-luna".into(),
            });
        }
        let binding = &mut app.projects[0].workspace_binding;
        binding.endpoint = Some("http://fixture".into());
        binding.server_incarnation = Some("incarnation".into());
        app.hierarchy = serde_json::from_value(serde_json::json!({
            "workspaces": [{"id":"space","name":"Workspace","endpoint":"http://fixture","server_incarnation":"incarnation"}],
            "tabs": [], "panes": [], "agents": [
                {"id":"lane-0","pane_id":"lane-0","tab_id":"tab-0","workspace_id":"space","name":"Same readable name"},
                {"id":"lane-1","pane_id":"lane-1","tab_id":"tab-1","workspace_id":"space","name":"Same readable name"}
            ]
        })).unwrap();
        let roster = kanban_agent_choices(&app);
        assert_eq!(app.task_numbers(), &[1, 1, 2, 2], "distinct live panes each restart numbering");
        for horizontal in [false, true] {
            let mut cache = TaskGraphCache {
                horizontal,
                ..Default::default()
            };
            let before = app.tasks.clone();
            let layout = cache
                .prepare(
                    &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                    &app.native_todos,
                    0,
                    &roster,
                    &[],
                )
                .clone();
            assert_eq!(
                layout.agent_lanes.len(),
                2,
                "same model/name must not merge distinct agents"
            );
            assert_ne!(layout.agent_lanes[0].color, layout.agent_lanes[1].color);
            assert_eq!(
                layout.sequence,
                vec![(0, 2), (1, 3)],
                "only within-owner FIFO edges"
            );
            if horizontal {
                assert_eq!(
                    layout.agent_lanes[0].rect.bottom(),
                    layout.agent_lanes[1].rect.y
                );
                assert!(
                    layout.nodes[1].rect.x < layout.nodes[0].rect.right(),
                    "each owner starts at its own origin"
                );
            } else {
                assert_eq!(
                    layout.agent_lanes[0].rect.right(),
                    layout.agent_lanes[1].rect.x
                );
                assert_eq!(
                    layout.nodes[0].rect.y, layout.nodes[1].rect.y,
                    "unrelated queues cannot add a global vertical offset"
                );
            }
            let lane_axis = |node: DagNodePlacement| {
                if horizontal {
                    node.rect.y + node.rect.height / 2
                } else {
                    node.rect.x + node.rect.width / 2
                }
            };
            assert_eq!(lane_axis(layout.nodes[0]), lane_axis(layout.nodes[2]));
            assert_ne!(lane_axis(layout.nodes[0]), lane_axis(layout.nodes[1]));
            for child in &layout.children {
                assert_eq!(child.rect.x, layout.nodes[child.owner].rect.x);
                assert!(child.rect.y > layout.nodes[child.owner].rect.bottom());
            }
            let mut routed = layout.clone();
            for &(from, to) in &layout.sequence {
                routed.todo_routes.push(dag_task_continuation(
                    &layout,
                    layout.nodes[from],
                    layout.nodes[to],
                ));
            }
            assert_todo_routes_clear(&routed);
            assert_eq!(
                app.tasks, before,
                "layout cannot mutate execution or assignment"
            );
            app.tasks = before;
            app.tasks[1].agent_binding = app.tasks[0].agent_binding.clone();
            app.task_numbers.take();
            let reassigned = cache.prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &roster,
                &[],
            );
            assert_eq!(
                lane_axis(reassigned.nodes[0]),
                lane_axis(reassigned.nodes[1])
            );
            app.tasks[1].agent_binding = app.tasks[3].agent_binding.clone();
            app.task_numbers.take();
            let retained = cache.prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &[],
                &[],
            );
            assert_eq!(retained.agent_lanes.len(), 1);
            assert_eq!(retained.agent_lanes[0].agent, super::super::KanbanAgent::Unassigned);
            assert_eq!(retained.nodes.len(), layout.nodes.len());
            assert_eq!(retained.sequence, layout.sequence, "sharing the historical band cannot invent a queue edge");
            let mut retired_routes = retained.clone();
            for &(from, to) in &retained.sequence {
                retired_routes.todo_routes.push(dag_task_continuation(retained, retained.nodes[from], retained.nodes[to]));
            }
            assert_todo_routes_clear(&retired_routes);
        }
    }

    #[test]
    fn owner_labels_follow_current_models_in_kanban_and_graph_without_mutating_names() {
        let mut app = animation_app();
        let id = uuid::Uuid::from_u128(40);
        app.managed_agents.push(herdr_trackr::types::ManagedAgent {
            id,
            project_id: app.project_id.unwrap(),
            name: String::new(),
            model: String::new(),
            color: "#89b4fa".into(),
            paused: false,
        });
        let mut task = dag_task(0, TaskKind::Standard, Status::Done, "Retained model provenance");
        task.agent_id = Some(id);
        task.model = Some("provider/historical-model".into());
        task.assigned_agent = Some(herdr_trackr::types::ManagedAgent {
            name: "Historical owner name".into(),
            model: "provider/historical-model".into(),
            ..app.managed_agents[0].clone()
        });
        app.tasks.push(task.clone());
        app.kanban_agent = Some(super::super::KanbanAgent::Managed(id));
        for (name, model, expected) in [
            ("Architecture", "openai-codex/gpt-6.2-astra", "Architecture (Astra)"),
            ("Architecture", "openai-codex/gpt-6-sol", "Architecture (Sol)"),
            ("Engineering", "openai-codex/gpt-6-sol", "Engineering (Sol)"),
            ("Quality", "openai-codex/gpt-6-luna", "Quality (Luna)"),
            ("Quality", "openai-codex/gpt-6.1-terra", "Quality (Terra)"),
            ("Quality", "provider/custom", "Quality (provider/custom)"),
            ("Quality", "", "Quality"),
        ] {
            app.managed_agents[0].name = name.into();
            app.managed_agents[0].model = model.into();
            let choices = kanban_agent_choices(&app);
            assert_eq!(choices[0].label, expected);
            assert_eq!(choices[0].model, model);
            app.dashboard_view = DashboardView::Kanban;
            let buffer = render_app(&mut app, 240, 60);
            assert!(buffer.content.iter().map(|cell| cell.symbol()).collect::<String>().contains(expected));
            app.dashboard_view = DashboardView::Dag;
            for raster in [false, true] {
                app.connections.scene.enabled = raster;
                render_app(&mut app, 240, 60);
                let lane = &app.task_graph.layout.agent_lanes[0];
                assert_eq!(&*lane.header_label, expected);
                assert_eq!(&*lane.header_compact, expected);
                assert_eq!(lane.model, model);
                if raster {
                    assert_eq!(&*app.dag_labels_scene.graph_lane_headers[0].label, expected);
                }
            }
            assert_eq!(app.managed_agents[0].name, name);
            assert_eq!(app.managed_agents[0].model, model);
            assert_eq!(app.tasks[0], task, "display refresh must not rewrite recorded provenance");
        }
    }

    #[test]
    fn empty_roster_lanes_survive_and_model_refreshes_without_tasks() {
        let app = animation_app();
        let mut roster = vec![KanbanAgentChoice {
            agent: Some(super::super::KanbanAgent::Managed(uuid::Uuid::from_u128(
                40,
            ))),
            label: "Scout".into(),
            model: "provider/exact-model-v1".into(),
            color: Color::Rgb(137, 180, 250),
            native_sources: Vec::new(),
        }];
        let display = DisplayTasks::new(&[], &[], None, &[]);
        let mut cache = TaskGraphCache::default();
        let before = cache
            .prepare(&display, &app.native_todos, 0, &roster, &[])
            .clone();
        assert!(before.nodes.is_empty());
        assert_eq!(before.agent_lanes[0].model, "provider/exact-model-v1");
        roster[0].model = "provider/exact-model-v2".into();
        let after = cache.prepare(&display, &app.native_todos, 0, &roster, &[]);
        assert_eq!(after.agent_lanes[0].model, "provider/exact-model-v2");
        assert_eq!(
            after.agent_lanes[0].first_task,
            before.agent_lanes[0].first_task
        );
    }

    #[test]
    fn saved_lane_swap_moves_whole_blocks_including_unassigned_without_changing_links() {
        use super::super::KanbanAgent::{Managed, Unassigned};
        let mut app = ordered_todo_app(&[2]);
        let project = app.project_id.unwrap();
        let owner = uuid::Uuid::from_u128(70);
        let idle = uuid::Uuid::from_u128(71);
        for id in [owner, idle] {
            app.managed_agents.push(herdr_trackr::types::ManagedAgent {
                id, project_id: project, name: format!("Agent {id}"),
                model: String::new(), color: "#89b4fa".into(), paused: false,
            });
        }
        app.tasks[0].agent_id = Some(owner);
        app.tasks.push(dag_task(2, TaskKind::Standard, Status::Todo, "Next owned task"));
        app.tasks[2].agent_id = Some(owner);
        app.tasks.push(dag_task(3, TaskKind::Standard, Status::Todo, "Retired owner"));
        app.tasks[3].agent_id = Some(uuid::Uuid::from_u128(72));
        let tasks = app.tasks.clone();
        let canonical = [Managed(owner), Managed(idle), Unassigned];
        let swapped = [Unassigned, Managed(idle), Managed(owner)];
        app.graph_lanes.orders.insert(uuid::Uuid::from_u128(99), swapped.to_vec());
        for horizontal in [false, true] {
            app.dag_horizontal = horizontal;
            app.graph_lanes.orders.remove(&project);
            render_app(&mut app, 220, 60);
            assert_eq!(app.task_graph.lane_keys(), canonical);
            let before = app.task_graph.layout.clone();
            app.graph_lanes.orders.insert(project, swapped.to_vec());
            render_app(&mut app, 220, 60);
            assert_eq!(app.task_graph.lane_keys(), swapped);
            let after = &app.task_graph.layout;
            assert_eq!(after.sequence, [(0, 2)]);
            assert_eq!(after.sequence, before.sequence);
            assert_eq!(app.tasks, tasks);
            for (index, node) in after.nodes.iter().enumerate() {
                assert_eq!(node.index, index);
                assert_eq!(node.column, if index % 2 == 0 { 2 } else { 0 });
                let lane = after.agent_lanes[node.column].rect;
                assert!(node.rect.x >= lane.x && node.rect.right() <= lane.right());
                assert!(node.rect.y >= lane.y && node.rect.bottom() <= lane.bottom());
            }
            let delta = |a: DagWorldRect, b: DagWorldRect| (b.x - a.x, b.y - a.y);
            let shift = delta(before.nodes[0].rect, after.nodes[0].rect);
            assert_ne!(shift, (0, 0));
            for (a, b) in before.children.iter().zip(&after.children) {
                assert_eq!(delta(a.rect, b.rect), shift);
            }
        }
    }

    #[test]
    fn live_idle_workspace_owners_share_header_and_graph_lifecycle() {
        use super::super::KanbanAgent;
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        let binding = &mut app.projects[0].workspace_binding;
        binding.endpoint = Some("http://fixture".into());
        binding.server_incarnation = Some("fixture-incarnation".into());
        binding.durable_id = Some(uuid::Uuid::from_u128(100));
        app.hierarchy = serde_json::from_value(serde_json::json!({
            "workspaces": [{"id": "space", "name": "Workspace", "endpoint": "http://fixture", "server_incarnation": "fixture-incarnation"}],
            "tabs": [],
            "panes": [],
            "agents": [
                {"id": "idle", "workspace_id": "space", "tab_id": "tab", "pane_id": "idle", "name": "Idle native"},
                {"id": "foreign", "workspace_id": "other", "tab_id": "tab", "pane_id": "foreign-pane", "name": "Foreign"}
            ]
        })).unwrap();
        app.reconcile_kanban_agent();
        let owner = KanbanAgent::Native("idle".into());
        assert_eq!(app.kanban_agent, Some(owner.clone()));
        assert_eq!(kanban_agent_choices(&app)[0].label, "Idle native");
        for horizontal in [false, true] {
            app.dag_horizontal = horizontal;
            render_app(&mut app, 160, 60);
            assert!(app.task_graph.layout.nodes.is_empty());
            assert_eq!(
                app.task_graph
                    .layout
                    .agent_lanes
                    .iter()
                    .map(|lane| &lane.agent)
                    .collect::<Vec<_>>(),
                vec![&owner]
            );
        }
        let mut task = super::super::tests::observed_task(1);
        task.project_id = app.project_id.unwrap();
        let source = task.native_source.as_mut().unwrap();
        source.agent_id = "idle".into();
        source.tab_id = "tab".into();
        source.endpoint = "http://fixture".into();
        source.workspace_durable_id = uuid::Uuid::from_u128(100);
        app.tasks.push(task.clone());
        render_app(&mut app, 160, 60);
        assert_eq!(app.task_graph.layout.agent_lanes[0].agent, owner);
        assert_eq!(app.task_graph.layout.agent_lanes.len(), 1);
        app.tasks[0].model = Some("openai-codex/gpt-6.2-astra".into());
        assert_eq!(kanban_agent_choices(&app)[0].label, "Idle native (Astra)");
        let mut latest = app.tasks[0].clone();
        latest.id = uuid::Uuid::from_u128(2);
        latest.model = Some("openai-codex/gpt-6-sol".into());
        app.tasks.push(latest);
        assert_eq!(kanban_agent_choices(&app)[0].label, "Idle native (Sol)");
        app.hierarchy.agents[0].name = "Engineering".into();
        assert_eq!(kanban_agent_choices(&app)[0].label, "Engineering (Sol)");
        app.tasks.pop();
        app.tasks[0].model = task.model.clone();
        app.tasks[0].native_source.as_mut().unwrap().agent_deleted = true;
        render_app(&mut app, 160, 60);
        assert_eq!(app.task_graph.layout.agent_lanes.len(), 2);
        assert_eq!(app.task_graph.layout.agent_lanes[1].agent, KanbanAgent::Unassigned);
        assert_eq!(app.task_graph.layout.nodes[0].column, 1, "a deletion marker overrides stale live evidence");
        app.tasks.clear();
        app.reconcile_kanban_agent();
        assert_eq!(app.kanban_agent, Some(owner.clone()));
        app.hierarchy.workspaces[0].server_incarnation = "replacement".into();
        app.reconcile_kanban_agent();
        assert!(kanban_agent_choices(&app).is_empty());
        assert_eq!(app.kanban_agent, None);
        app.hierarchy.workspaces[0].server_incarnation = "fixture-incarnation".into();
        app.tasks.push(task.clone());
        app.hierarchy.agents.clear();
        app.reconcile_kanban_agent();
        assert_eq!(app.kanban_agent, None);
        assert!(kanban_agent_choices(&app).is_empty());
        render_app(&mut app, 160, 60);
        assert_eq!(app.task_graph.layout.agent_lanes.len(), 1);
        assert_eq!(app.task_graph.layout.agent_lanes[0].agent, KanbanAgent::Unassigned);
        assert_eq!(app.tasks, [task]);
        app.tasks.clear();
        app.reconcile_kanban_agent();
        render_app(&mut app, 160, 60);
        assert!(app.task_graph.layout.agent_lanes.is_empty());
        assert!(kanban_agent_choices(&app).is_empty());
    }

    #[test]
    fn managed_runtime_observations_share_owner_without_changing_authority() {
        use super::super::KanbanAgent;
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        let durable = uuid::Uuid::from_u128(100);
        let binding = &mut app.projects[0].workspace_binding;
        binding.endpoint = Some("http://fixture".into());
        binding.server_incarnation = Some("fixture-incarnation".into());
        binding.durable_id = Some(durable);
        let owner = herdr_trackr::types::ManagedAgent {
            id: uuid::Uuid::from_u128(40),
            project_id: app.project_id.unwrap(),
            name: "Named owner".into(),
            model: "provider/model".into(),
            color: "#89b4fa".into(),
            paused: false,
        };
        app.hierarchy = serde_json::from_value(serde_json::json!({
            "workspaces": [{"id": "space", "name": "Workspace", "endpoint": "http://fixture", "server_incarnation": "fixture-incarnation"}],
            "tabs": [],
            "panes": [],
            "agents": [{"id": "runtime", "workspace_id": "space", "tab_id": "tab", "pane_id": "runtime", "name": "Runtime", "managed_agent_id": owner.id}]
        })).unwrap();
        app.managed_agents.push(owner.clone());
        let mut task = super::super::tests::observed_task(1);
        task.project_id = app.project_id.unwrap();
        let source = task.native_source.as_mut().unwrap();
        source.agent_id = "runtime".into();
        source.tab_id = "tab".into();
        source.agent_name = "Runtime".into();
        source.endpoint = "http://fixture".into();
        source.workspace_durable_id = durable;
        app.tasks.push(task.clone());
        app.kanban_agent = Some(KanbanAgent::Managed(owner.id));
        assert!(app.kanban_matches(&task));
        render_app(&mut app, 160, 60);
        assert_eq!(app.task_graph.layout.agent_lanes.len(), 1);
        assert_eq!(
            app.task_graph.layout.agent_lanes[0].agent,
            KanbanAgent::Managed(owner.id)
        );
        assert_eq!(app.tasks[0], task);
        assert!(app.tasks[0].agent_id.is_none());
        assert!(app.tasks[0].assigned_agent.is_none());
        assert!(app.tasks[0].native_source.is_some());
        app.tasks[0]
            .native_source
            .as_mut()
            .unwrap()
            .workspace_durable_id = uuid::Uuid::from_u128(101);
        assert!(!app.kanban_matches(&app.tasks[0]));
        render_app(&mut app, 160, 60);
        assert_eq!(
            app.task_graph.layout.agent_lanes.len(),
            2,
            "historical observations from another workspace never inherit live managed ownership"
        );
        assert_eq!(app.task_graph.layout.agent_lanes[1].agent, KanbanAgent::Unassigned);
        // A stale hierarchy can still mention the deleted managed UUID.
        app.managed_agents.clear();
        render_app(&mut app, 160, 60);
        assert_eq!(app.task_graph.layout.agent_lanes.len(), 1);
        assert_eq!(app.task_graph.layout.agent_lanes[0].agent, KanbanAgent::Unassigned);
    }

    #[test]
    fn durable_same_model_lanes_survive_offline_and_refresh_name_and_color() {
        use herdr_trackr::types::ManagedAgent;
        let mut app = ordered_todo_app(&[1, 1]);
        for (index, task) in app.tasks.iter_mut().enumerate() {
            let agent = ManagedAgent {
                id: uuid::Uuid::from_u128(index as u128 + 40),
                project_id: task.project_id,
                name: "Same model owner".into(),
                model: "provider/same".into(),
                color: "#89b4fa".into(),
                paused: false,
            };
            task.agent_id = Some(agent.id);
            app.managed_agents.push(agent.clone());
            task.assigned_agent = Some(agent);
            task.agent_binding = None;
        }
        for horizontal in [false, true] {
            let before = app.tasks.clone();
            let mut cache = TaskGraphCache {
                horizontal,
                ..Default::default()
            };
            let first = cache
                .prepare(
                    &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                    &app.native_todos,
                    0,
                    &kanban_agent_choices(&app),
                    &[],
                )
                .clone();
            assert_eq!(first.agent_lanes.len(), 2);
            let original = app.managed_agents.clone();
            let agent = &mut app.managed_agents[0];
            agent.name = "Renamed owner".into();
            agent.color = "#a6e3a1".into();
            let next = cache.prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &kanban_agent_choices(&app),
                &[],
            );
            assert_eq!(next.agent_lanes.len(), 2);
            assert!(next.agent_lanes[0].name.contains("Renamed owner"));
            assert_eq!(next.agent_lanes[0].color, Color::Rgb(166, 227, 161));
            assert_eq!(next.nodes, first.nodes);
            app.managed_agents.remove(0);
            app.task_numbers.take();
            let retired = cache.prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &kanban_agent_choices(&app),
                &[],
            );
            assert_eq!(retired.agent_lanes.len(), 2);
            assert_eq!(retired.agent_lanes[0].agent, super::super::KanbanAgent::Managed(original[1].id));
            assert_eq!(retired.agent_lanes[1].agent, super::super::KanbanAgent::Unassigned);
            assert_eq!(retired.nodes[0].column, 1);
            assert_eq!(retired.nodes[1].column, 0);
            assert_eq!(app.tasks, before, "roster changes leave tasks and provenance untouched");
            app.managed_agents = original;
        }
    }

    #[test]
    fn ordered_todo_routes_visit_every_card_vertically_without_terminal_stub() {
        for counts in [
            vec![1],
            vec![4],
            vec![5],
            vec![26],
            vec![3, 5, 2],
            vec![0, 2, 0],
        ] {
            let app = ordered_todo_app(&counts);
            let layout = dag_task_layout(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
            );
            let items: Vec<_> = layout
                .children
                .iter()
                .filter(|child| child.item.is_some())
                .collect();
            let expected: Vec<_> = counts
                .iter()
                .enumerate()
                .flat_map(|(phase, &count)| (0..count).map(move |item| (phase, Some(item))))
                .collect();
            assert_eq!(
                items
                    .iter()
                    .map(|child| (child.phase, child.item))
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(items.windows(2).all(|pair| {
                pair[0].rect.x == pair[1].rect.x && pair[0].rect.bottom() < pair[1].rect.y
            }));
            let arrows: Vec<_> = layout
                .todo_routes
                .iter()
                .filter(|route| route.arrow)
                .collect();
            assert_eq!(arrows.len(), items.len());
            for (index, (route, item)) in arrows.iter().zip(&items).enumerate() {
                let target = if index == 0 || items[index - 1].phase != item.phase {
                    (item.rect.x - 1, item.rect.y + item.rect.height / 2)
                } else {
                    (item.rect.x + item.rect.width / 2, item.rect.y - 1)
                };
                assert_eq!(route.points.last(), Some(&target));
                if index > 0 {
                    let previous = items[index - 1].rect;
                    assert_eq!(
                        route.points[0],
                        (previous.x + previous.width / 2, previous.bottom())
                    );
                }
            }
            let parent = layout.nodes[0];
            let center = parent.rect.x + parent.rect.width / 2;
            let entry = layout.todo_routes.first().unwrap();
            let continuation = dag_task_continuation(&layout, parent, layout.nodes[1]);
            assert_eq!(entry.points.first(), Some(&(center, parent.rect.bottom())));
            let first = items[0];
            let first_phase = layout
                .phases
                .iter()
                .find(|phase| phase.phase == first.phase)
                .unwrap()
                .rect;
            assert!(
                entry.points.windows(2).any(|segment| {
                    segment[0].0 == segment[1].0 && segment[0].0 <= first_phase.x - 2
                }),
                "entry must descend outside the phase frame"
            );
            for (route, item) in arrows.iter().zip(&items).skip(1) {
                let phase = layout
                    .phases
                    .iter()
                    .find(|phase| phase.phase == item.phase)
                    .unwrap()
                    .rect;
                for segment in route
                    .points
                    .windows(2)
                    .filter(|pair| pair[0].0 == pair[1].0 && pair[0].1 != pair[1].1)
                {
                    assert!(
                        segment[0].0 != phase.x && segment[0].0 != phase.x + 1,
                        "return rail must not coincide with the phase border"
                    );
                }
            }
            let last = items.last().unwrap().rect;
            assert_eq!(
                continuation.points[0],
                (last.x + last.width / 2, last.bottom())
            );
            assert_eq!(
                continuation.points.last(),
                Some(&(
                    layout.nodes[1].rect.x + layout.nodes[1].rect.width / 2,
                    layout.nodes[1].rect.y - 1
                ))
            );
            let final_layout = dag_task_layout(
                &DisplayTasks::new(&app.tasks[..1], &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
            );
            assert_eq!(
                final_layout.todo_routes.len(),
                items.len(),
                "no outgoing shaft without a successor"
            );
            assert_eq!(
                final_layout.todo_routes.last().unwrap().points.last(),
                layout.todo_routes.last().unwrap().points.last()
            );
            assert_todo_routes_clear(&layout);
            let mut with_continuation = layout.clone();
            with_continuation.todo_routes.push(continuation);
            assert_todo_routes_clear(&with_continuation);
        }
    }

    #[test]
    fn ordered_todo_empty_checklist_keeps_centered_fifo_continuation() {
        use ratatui::{Terminal, backend::TestBackend};
        for counts in [vec![], vec![0, 0]] {
            let mut app = ordered_todo_app(&counts);
            let layout = dag_task_layout(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
            );
            assert_eq!(layout.children.len(), counts.len());
            assert!(layout.todo_routes.is_empty());
            assert!(layout.nodes[0].exit_y >= layout.nodes[0].rect.bottom());
            let route = dag_route_cells(
                &dag_task_continuation(&layout, layout.nodes[0], layout.nodes[1]).points,
            );
            assert_eq!(route.last().unwrap().symbol, "▼");
            assert!(
                route
                    .iter()
                    .all(|cell| cell.x == layout.nodes[0].rect.x + layout.nodes[0].rect.width / 2)
            );
            let mut terminal = Terminal::new(TestBackend::new(174, 80)).unwrap();
            for view in [DashboardView::Kanban, DashboardView::Dag] {
                app.set_dashboard_view(view);
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                assert_eq!(
                    app.geometry
                        .hits
                        .iter()
                        .any(|hit| matches!(hit.target, Target::ChecklistToggle(_))),
                    !counts.is_empty()
                );
            }
        }
    }

    #[test]
    fn ordered_todo_pan_zoom_keeps_child_hits_and_fifo_drop_on_rendered_geometry() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = ordered_todo_app(&[26]);
        let layout = TaskGraphCache::default()
            .prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &kanban_agent_choices(&app),
                &[],
            )
            .clone();
        let last = layout.children.last().unwrap().rect;
        let parent = layout.nodes[0];
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        for zoom in 0..DAG_ZOOM_LEVELS {
            app.connections.scene.reset(true);
            app.dag_zoom = zoom;
            let scale = dag_scale(zoom);
            app.dag_pan_x = (f64::from(parent.exit_x) * scale - 59.0).round() as i32;
            app.dag_pan_y = (f64::from(parent.exit_y) * scale - 27.0).round() as i32;
            let mut geometry = Geometry::default();
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    render_dag(frame, &mut app, &mut geometry, area, 0);
                })
                .unwrap();
            let transform = DagTransform::new(
                dag_viewport(Rect::new(0, 0, 120, 40)),
                &layout,
                app.dag_pan_x,
                app.dag_pan_y,
                scale,
            );
            let hit = geometry
                .hits
                .iter()
                .find(|hit| {
                    matches!(
                        hit.target,
                        Target::TodoChild {
                            task: 0,
                            phase: 0,
                            item: Some(25)
                        }
                    )
                })
                .unwrap();
            assert_eq!(Some(hit.rect), transform.clipped_rect(last), "zoom {zoom}");
            let continuation = dag_task_continuation(&layout, parent, layout.nodes[1]);
            let source = continuation.points[0];
            let drop = transform
                .clipped_rect(DagWorldRect {
                    x: source.0,
                    y: source.1,
                    width: 1,
                    height: 1,
                })
                .unwrap();
            assert!(geometry.fifo_drop_hits.contains(&(drop, 1)), "zoom {zoom}");
            for route in &layout.todo_routes {
                for obstacle in route.obstacles() {
                    assert!(geometry.routing.protected.contains(&obstacle));
                }
            }
        }
    }

    #[test]
    fn owner_accent_survives_checklist_projection_status_and_owner_changes() {
        use herdr_trackr::todos::{TodoList, TodoLists, TodoStatus};
        use serde_json::json;
        let mut app = ordered_todo_app(&[1]);
        let authored = app.tasks[0].task_config.take();
        app.tasks[0].title = "Transition".into();
        app.tasks[0].assigned_agent = Some(herdr_trackr::types::ManagedAgent {
            id: uuid::Uuid::from_u128(70),
            project_id: app.tasks[0].project_id,
            name: "Pink owner".into(),
            model: "openai-codex/gpt-6-luna".into(),
            color: "#f5c2e7".into(),
            paused: false,
        });
        app.managed_agents.push(app.tasks[0].assigned_agent.clone().unwrap());
        let assert_presentation = |app: &mut App, color: Color, disclosed: bool| {
            for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
                app.set_dashboard_view(dashboard);
                app.select_task_in_view(app.tasks[0].id, dashboard);
                app.selection_hidden = true;
                let surface = render_app(app, 200, 80);
                let card = if dashboard == DashboardView::Kanban {
                    app.geometry.columns[match app.tasks[0].status {
                        Status::Todo => 0,
                        Status::Doing => 1,
                        Status::Done => 2,
                    }]
                } else {
                    matching_hit(app, |target| matches!(target, Target::DagTask(0))).rect
                };
                assert!(
                    label_cells_in_area(&surface, card, "Transition")
                        .iter()
                        .all(|cell| cell.fg == color)
                );
                assert_eq!(
                    app.geometry
                        .hits
                        .iter()
                        .any(|hit| matches!(hit.target, Target::ChecklistToggle(0))),
                    disclosed
                );
                app.selection_hidden = false;
                let selected = render_app(app, 200, 80);
                let heading = matching_hit(app, |target| {
                    matches!(target, Target::Dock(super::super::inspector::Action::Title))
                });
                assert!(
                    label_cells_in_area(&selected, heading.rect, "Transition")
                        .iter()
                        .all(|cell| cell.fg == color)
                );
            }
        };
        let pink = Color::Rgb(245, 194, 231);
        assert_presentation(&mut app, pink, false);
        let mut list: TodoList = serde_json::from_value(json!({
            "present":true,"id":uuid::Uuid::from_u128(50),"project_id":app.tasks[0].project_id,
            "source_id":uuid::Uuid::from_u128(51),"binding_id":uuid::Uuid::from_u128(52),
            "task_id":app.tasks[0].id,"session_id":"session","source_instance_id":uuid::Uuid::from_u128(53),
            "branch_id":"branch","generation_id":"one","native_revision":"r1",
            "source_sequence":1,"current":true,"synchronization":"live","identity_ambiguous":false,
            "phases":[{"id":uuid::Uuid::from_u128(54),"title":"Work","closed":0,
                "completed":0,"abandoned":0,"total":1,"items":[{
                    "id":uuid::Uuid::from_u128(55),"content":"Native work",
                    "status":"in_progress","blocker":null,"execution":null
                }]}]
        })).unwrap();
        app.native_todos.receive(Ok(TodoLists {
            lists: vec![list.clone()],
        }));
        assert_presentation(&mut app, pink, true);
        app.native_todos.toggle(&app.tasks[0]);
        assert!(!app.native_todos.expanded(&app.tasks[0]));
        assert_presentation(&mut app, pink, true);
        list.phases[0].items[0].status = TodoStatus::Completed;
        app.tasks[0].status = Status::Done;
        app.native_todos.receive(Ok(TodoLists {
            lists: vec![list.clone()],
        }));
        assert_presentation(&mut app, pink, true);
        app.tasks[0].task_config = authored;
        let mut latest = list.clone();
        latest.id = uuid::Uuid::from_u128(56);
        latest.generation_id = Some("two".into());
        latest.phases.clear();
        app.native_todos.receive(Ok(TodoLists {
            lists: vec![list.clone(), latest.clone()],
        }));
        assert_presentation(&mut app, pink, false);
        latest.present = false;
        app.native_todos.receive(Ok(TodoLists {
            lists: vec![list, latest],
        }));
        assert_presentation(&mut app, pink, false);
        app.native_todos
            .receive(Ok(TodoLists { lists: Vec::new() }));
        assert_presentation(&mut app, pink, true);
        app.managed_agents[0].color = "#a6e3a1".into();
        assert_presentation(&mut app, Color::Rgb(166, 227, 161), true);
        app.managed_agents.clear();
        assert_presentation(&mut app, DAG_NEUTRAL, true);
        app.tasks[0].assigned_agent = None;
        app.tasks[0].task_config = None;
        app.tasks[0].native_source = super::super::tests::observed_task(9).native_source;
        assert_presentation(&mut app, DAG_NEUTRAL, false);
    }

    #[test]
    fn spontaneous_native_checklist_last_item_is_reachable_at_every_zoom() {
        use herdr_trackr::todos::{TodoList, TodoLists};
        use ratatui::{Terminal, backend::TestBackend};
        use serde_json::json;
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.dag_camera_request = DagCameraRequest::None;
        app.tasks = vec![
            dag_task(0, TaskKind::Standard, Status::Doing, "Spontaneous plan"),
            dag_task(1, TaskKind::Standard, Status::Todo, "Continuation"),
        ];
        let list: TodoList = serde_json::from_value(json!({
            "present":true,"id":uuid::Uuid::from_u128(50),"project_id":app.tasks[0].project_id,
            "source_id":uuid::Uuid::from_u128(51),"binding_id":uuid::Uuid::from_u128(52),
            "task_id":app.tasks[0].id,"session_id":"session","source_instance_id":uuid::Uuid::from_u128(53),
            "branch_id":"branch","generation_id":"generation","native_revision":"r1",
            "source_sequence":1,"current":true,"synchronization":"live","identity_ambiguous":false,
            "phases":[
                {"id":uuid::Uuid::from_u128(55),"title":"Empty native phase","closed":0,
                 "completed":0,"abandoned":0,"total":0,"items":[]},
                {"id":uuid::Uuid::from_u128(54),"title":"Native phase","closed":0,
                "completed":0,"abandoned":0,"total":400,"items":(0..400).map(|index| json!({
                    "id":uuid::Uuid::from_u128(1000 + index),"content":format!("Native item {index}"),
                    "status":"blocked","blocker":"Waiting for the actual dependency","execution":null
                })).collect::<Vec<_>>()},
                {"id":uuid::Uuid::from_u128(56),"title":"Trailing empty phase","closed":0,
                 "completed":0,"abandoned":0,"total":0,"items":[]}]
        })).unwrap();
        app.native_todos.receive(Ok(TodoLists {
            lists: vec![list.clone()],
        }));
        let layout = dag_task_layout(
            &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
            &app.native_todos,
            0,
        );
        assert_todo_routes_clear(&layout);
        let last = layout
            .children
            .iter()
            .rev()
            .find(|child| child.item.is_some())
            .unwrap();
        assert_eq!(last.item, Some(399));
        assert!(last.rect.bottom() < layout.nodes[1].rect.y);
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        for zoom in 0..DAG_ZOOM_LEVELS {
            app.connections.scene.reset(true);
            app.dag_zoom = zoom;
            app.dag_pan_x = ((f64::from(last.rect.x + last.rect.width / 2) * dag_scale(zoom))
                - 59.0)
                .round() as i32;
            app.dag_pan_y = ((f64::from(last.rect.y + last.rect.height / 2) * dag_scale(zoom))
                - 18.0)
                .round() as i32;
            let mut geometry = Geometry::default();
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    render_dag(frame, &mut app, &mut geometry, area, 0);
                })
                .unwrap();
            assert!(
                geometry.hits.iter().any(|hit| matches!(
                    hit.target,
                    Target::TodoChild {
                        task: 0,
                        phase: 1,
                        item: Some(399)
                    }
                )),
                "zoom {zoom}"
            );
            assert_eq!(app.tasks[0].task_kind, TaskKind::Standard);
            assert_eq!(app.tasks.len(), 2);
        }
        let mut empty = list.clone();
        for phase in &mut empty.phases {
            phase.items.clear();
        }
        app.native_todos
            .receive(Ok(TodoLists { lists: vec![empty] }));
        app.native_todos.reconcile(&app.tasks);
        app.native_todos.toggle(&app.tasks[0]);
        let empty_layout = dag_task_layout(
            &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
            &app.native_todos,
            0,
        );
        assert!(empty_layout.children.is_empty());
        assert!(empty_layout.phases.is_empty());
        assert!(empty_layout.todo_routes.is_empty());
        assert_eq!(
            empty_layout.nodes[0].exit_y,
            empty_layout.nodes[0].rect.bottom()
        );
        let mut absent = list;
        absent.present = false;
        app.native_todos.receive(Ok(TodoLists {
            lists: vec![absent],
        }));
        let layout = dag_task_layout(
            &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
            &app.native_todos,
            0,
        );
        assert!(layout.children.is_empty());
    }

    #[test]
    fn dag_title_wrapping_bounds_overlong_text_without_splitting_graphemes() {
        let title = "界e\u{301}".repeat(40);
        let lines = dag_title_lines(&title, 7, 3);
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|line| line.width() <= 7));
        assert!(lines[..2].iter().all(|line| !line.contains('…')));
        assert!(lines[2].ends_with('…'));
        let shown = lines.concat();
        assert!(title.starts_with(shown.trim_end_matches('…')));
        assert!(dag_title_lines(&title, 0, 3).is_empty());
        assert!(dag_title_lines(&title, 7, 0).is_empty());
        assert_eq!(dag_title_lines("界", 1, 3), ["…"]);
        assert_eq!(dag_title_lines("界e\u{301}", 3, 1), ["界e\u{301}"]);
    }

    #[test]
    fn task_cards_grow_with_titles_and_preserve_wrapped_words() {
        let mut app = animation_app();
        app.tasks = [
            "Short",
            "A moderately longer task title",
            "Review steering implementation and verify every resulting behavior without truncating the final acceptance requirement",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, title)| dag_task(index, TaskKind::Standard, Status::Todo, title))
        .collect();
        let layout = dag_task_layout(
            &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
            &app.native_todos,
            0,
        );
        assert_eq!(layout.nodes[0].rect.width, 39);
        assert!(layout.nodes[1].rect.width > 39);
        assert_eq!(layout.nodes[2].rect.width, 53);
        assert!(layout.nodes[2].rect.height > 3);
        let center = layout.nodes[0].exit_x;
        for (index, node) in layout.nodes.iter().enumerate() {
            assert_eq!(node.exit_x, center);
            let buffer = dag_node_buffer(
                &app.tasks[index],
                dag_task_color(&app.tasks[index]),
                index,
                false,
                false,
                DagMetrics {
                    node_width: node.rect.width,
                    node_height: node.rect.height,
                    ..task_dag_metrics(0)
                },
                0,
                false,
                None,
            );
            let rows: Vec<String> = (1..buffer.area.height - 1)
                .map(|y| {
                    (1..buffer.area.width - 1)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect()
                })
                .collect();
            assert!(!rows.iter().any(|row| row.contains('…')));
            for word in app.tasks[index].title.split_whitespace() {
                assert!(
                    rows.iter()
                        .any(|row| row.split_whitespace().any(|part| part == word)),
                    "missing complete word {word:?} in {rows:?}"
                );
            }
            if let Some(next) = layout.nodes.get(index + 1) {
                assert!(node.rect.bottom() < next.rect.y);
            }
        }
    }

    #[test]
    fn board_and_graph_show_the_plan_then_evidenced_child_status() {
        for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
            let mut app = animation_app();
            app.dashboard_view = dashboard;
            app.connections.scene.enabled = false;
            let mut task = dag_task(0, TaskKind::Standard, Status::Todo, "Delegate work");
            task.task_config = Some(serde_json::from_value(serde_json::json!({
                "type":"subagents","agents":[{"name":"Survey","agent":"scout","task":"Read records"}]
            })).unwrap());
            app.tasks = vec![task];
            for (status, expected) in [(None, "Subagents: 1 planned"), (Some("aborted"), "Subagents: 1 observed · aborted")] {
                if let Some(status) = status {
                    app.tasks[0].subagents = serde_json::from_value(serde_json::json!([
                        {"id":"Survey","agent":"scout","task":"Read records","status":status,"result":null}
                    ])).unwrap();
                }
                let buffer = render_app(&mut app, 240, 80);
                let hit = app.geometry.hits.iter().find(|hit| matches!(hit.target, Target::Task(_, _) | Target::DagTask(_))).unwrap();
                assert!((hit.rect.y..hit.rect.bottom()).any(|y| {
                    (hit.rect.x..hit.rect.right()).map(|x| buffer[(x, y)].symbol()).collect::<String>().contains(expected)
                }), "{expected}");
            }
        }
    }

    #[test]
    fn owner_local_numbers_match_kanban_graph_and_raster_headings() {
        let text = |buffer: &Buffer| {
            (buffer.area.y..buffer.area.bottom()).map(|y| {
                (buffer.area.x..buffer.area.right()).map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            }).collect::<Vec<_>>().join("\n")
        };
        for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
            for pixels in [false, true] {
                let mut app = animation_app();
                app.dashboard_view = dashboard;
                app.connections.scene.enabled = pixels;
                app.managed_agents = [41, 42].map(|owner| herdr_trackr::types::ManagedAgent {
                    id: uuid::Uuid::from_u128(owner),
                    project_id: app.project_id.unwrap(),
                    name: format!("Owner {owner}"),
                    model: "provider/same-model".into(),
                    color: "#a6e3a1".into(),
                    paused: false,
                }).to_vec();
                app.tasks = [0, 1, 0, 1, 0, 1, 0].into_iter().enumerate().map(|(index, owner)| {
                    let mut task = dag_task(index, TaskKind::Standard, Status::Todo, format!("Item{index}"));
                    task.agent_id = Some(app.managed_agents[owner].id);
                    task.assigned_agent = Some(app.managed_agents[owner].clone());
                    task
                }).collect();
                for owner in [0, 1] {
                    app.set_kanban_agent(Some(super::super::KanbanAgent::Managed(app.managed_agents[owner].id)));
                    let buffer = render_app(&mut app, 240, 80);
                    let rendered = if pixels && dashboard == DashboardView::Dag {
                        text(&app.connections.scene.take_graph_buffer())
                    } else {
                        text(&buffer)
                    };
                    for index in (owner..7).step_by(2) {
                        assert!(rendered.contains(&format!("{}. Item{index}", index / 2 + 1)),
                            "{dashboard:?}, pixels={pixels}: {rendered}");
                    }
                }
            }
        }
    }

    #[test]
    fn graph_geometry_cache_tracks_display_number_width() {
        let mut app = animation_app();
        app.tasks = vec![dag_task(0, TaskKind::Standard, Status::Todo, "A sufficiently long card heading")];
        let mut cache = TaskGraphCache::default();
        cache.prepare(&DisplayTasks::new(&app.tasks, &[], app.project_id, &[9]),
            &app.native_todos, 0, &[], &[]);
        let before = cache.layout_stamp.clone().unwrap();
        cache.prepare(&DisplayTasks::new(&app.tasks, &[], app.project_id, &[10]),
            &app.native_todos, 0, &[], &[]);
        assert!(!std::sync::Arc::ptr_eq(&before, cache.layout_stamp.as_ref().unwrap()));
        assert_eq!(cache.layout.nodes[0].rect.width,
            dag_card_metrics(&app.tasks[0], 9, 0, false).node_width);
    }

    #[test]
    fn loop_cards_show_admitted_iterations_and_elapsed_timer_across_boards() {
        use super::super::graphics::IconKind;
        use herdr_trackr::types::LoopProgress;

        let text = |buffer: &Buffer| {
            (buffer.area.y..buffer.area.bottom())
                .map(|y| {
                    (buffer.area.x..buffer.area.right())
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        for status in [Status::Todo, Status::Doing, Status::Done] {
            for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
                for pixels in [false, true] {
                    let mut app = animation_app();
                    app.dashboard_view = dashboard;
                    app.dag_horizontal = status == Status::Doing;
                    app.connections.scene.enabled = pixels;
                    let mut task = dag_task(0, TaskKind::AgenticLoop, status, "Authored title");
                    task.task_config = Some(
                        serde_json::from_value(serde_json::json!({
                            "type": "agentic_loop", "end_condition": "verified",
                            "max_iterations": 10, "time_limit_minutes": 10
                        }))
                        .unwrap(),
                    );
                    task.loop_progress = Some(LoopProgress {
                        iteration: 7,
                        elapsed_ms: 42_000,
                        iteration_elapsed_ms: Some(9_000),
                    });
                    app.tasks = vec![task];
                    let buffer = render_app(&mut app, 240, 80);
                    let rendered = if pixels && dashboard == DashboardView::Dag {
                        text(&app.connections.scene.take_graph_buffer())
                    } else {
                        text(&buffer)
                    };
                    assert!(rendered.contains("Authored title"), "{rendered}");
                    assert!(rendered.contains("Iterations 7/10"), "{rendered}");
                    assert!(rendered.contains("Time 00:42 / 10m"), "{rendered}");
                    let hit = app
                        .geometry
                        .hits
                        .iter()
                        .find(|hit| matches!(hit.target, Target::Task(_, _) | Target::DagTask(_)))
                        .unwrap();
                    assert!(hit.rect.height >= 3);
                    if dashboard == DashboardView::Kanban {
                        let row = |y| {
                            (hit.rect.x..hit.rect.right())
                                .map(|x| buffer[(x, y)].symbol())
                                .collect::<String>()
                        };
                        let title = row(hit.rect.y);
                        let iterations = row(hit.rect.y + 1);
                        let time = row(hit.rect.y + 2);
                        let label_x = title.find("Authored title").unwrap();
                        assert!(iterations.find("Iterations").unwrap() > label_x);
                        assert!(time.find("Time").unwrap() > label_x);
                        for metadata in [iterations, time] {
                            assert!(!metadata.contains(['├', '└', '│']));
                            assert!(
                                metadata.contains("- -"),
                                "decorative guides continue after metadata"
                            );
                        }
                    }
                    if pixels {
                        assert!(
                            app.connections
                                .scene
                                .icons
                                .iter()
                                .any(|icon| { icon.kind == IconKind::UsagePie(Some(7)) })
                        );
                    } else {
                        assert!(rendered.contains('○'));
                    }
                    app.tasks[0].loop_progress = Some(LoopProgress {
                        iteration: 8,
                        elapsed_ms: 43_000,
                        iteration_elapsed_ms: Some(0),
                    });
                    let buffer = render_app(&mut app, 240, 80);
                    let rendered = if pixels && dashboard == DashboardView::Dag {
                        text(&app.connections.scene.take_graph_buffer())
                    } else {
                        text(&buffer)
                    };
                    assert!(rendered.contains("Iterations 8/10"), "{rendered}");
                    assert!(rendered.contains("Time 00:43 / 10m"), "{rendered}");
                    assert!(!rendered.contains("Iterations 7/10"));
                }
            }
        }
    }

    #[test]
    fn missing_loop_snapshots_only_show_zero_for_pristine_pending_tasks() {
        let mut task = dag_task(0, TaskKind::AgenticLoop, Status::Todo, "Pending loop");
        task.task_config = Some(
            serde_json::from_value(serde_json::json!({
                "type": "agentic_loop", "end_condition": "verified",
                "max_iterations": 10, "time_limit_minutes": 10
            }))
            .unwrap(),
        );
        let pending = loop_card_metadata(&task).unwrap();
        assert_eq!(pending.iterations, "Iterations 0/10");
        assert_eq!(pending.time, "Time 00:00 / 10m");
        assert_eq!(pending.percent, Some(0));
        for (status, state, output) in [
            (Status::Todo, ExecutionState::Failed, None),
            (Status::Doing, ExecutionState::Running, None),
            (Status::Done, ExecutionState::Succeeded, None),
            (
                Status::Todo,
                ExecutionState::Idle,
                Some("Imported execution".to_owned()),
            ),
        ] {
            task.status = status;
            task.execution_state = state;
            task.execution_output = output;
            let metadata = loop_card_metadata(&task).unwrap();
            assert_eq!(metadata.iterations, "Iterations unknown/10");
            assert_eq!(metadata.time, "Time unknown / 10m");
            assert_eq!(metadata.percent, None);
        }
        task.loop_progress = Some(herdr_trackr::types::LoopProgress {
            iteration: 7,
            elapsed_ms: 3_661_000,
            iteration_elapsed_ms: None,
        });
        let metadata = loop_card_metadata(&task).unwrap();
        assert_eq!(metadata.time, "Time 1:01:01 / 10m");
        assert_eq!(metadata.percent, Some(100));
        task.task_kind = TaskKind::Standard;
        assert!(loop_card_metadata(&task).is_none());
        task.task_kind = TaskKind::AgenticLoop;
        task.native_source = super::super::tests::observed_task(9).native_source;
        assert!(loop_card_metadata(&task).is_none());
    }

    #[test]
    fn title_edits_reflow_cached_task_cards() {
        let mut app = animation_app();
        app.tasks = vec![dag_task(0, TaskKind::Standard, Status::Todo, "Short")];
        let mut cache = TaskGraphCache::default();
        let before = cache
            .prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &[],
                &[],
            )
            .nodes[0]
            .rect;
        app.tasks[0].title =
            "An edited task title that now needs several complete lines of visible text".into();
        let after = cache
            .prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &[],
                &[],
            )
            .nodes[0]
            .rect;
        assert!(after.width > before.width);
        assert!(after.height > before.height);
    }

    #[test]
    fn steering_cards_reflow_cached_message_content_without_changing_prompt_titles() {
        let mut app = animation_app();
        let mut task = super::super::tests::observed_task(1);
        task.title = "Original prompt".into();
        task.description = Some(
            "Preserve every requirement in this long steering message and retain the final acceptance condition.\n\nFINAL-STEERING-MARKER".into(),
        );
        app.tasks = vec![task];
        let mut cache = TaskGraphCache::default();
        let prompt = cache
            .prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &[],
                &[],
            )
            .nodes[0]
            .rect;
        assert_eq!(prompt.width, 39);
        assert_eq!(prompt.height, 3);
        app.tasks[0].native_source.as_mut().unwrap().steering = true;
        let steering = cache
            .prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &[],
                &[],
            )
            .nodes[0]
            .rect;
        assert_eq!(steering.width, 53);
        assert!(steering.height > prompt.height);
        let buffer = dag_node_buffer(
            &app.tasks[0],
            dag_task_color(&app.tasks[0]),
            0,
            true,
            false,
            DagMetrics {
                node_width: steering.width,
                node_height: steering.height,
                ..task_dag_metrics(0)
            },
            0,
            false,
            None,
        );
        let rows: Vec<String> = (1..buffer.area.height - 1)
            .map(|y| {
                (1..buffer.area.width - 1)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect();
        assert!(rows[0].contains("Steering ·"));
        assert!(!rows.iter().any(|row| row.contains('…')));
        for word in app.tasks[0]
            .description
            .as_deref()
            .unwrap()
            .split_whitespace()
        {
            assert!(
                rows.iter()
                    .any(|row| row.split_whitespace().any(|part| part == word)),
                "missing steering word {word:?} in {rows:?}"
            );
        }
        let final_row = rows
            .iter()
            .position(|row| row.contains("FINAL-STEERING-MARKER"))
            .unwrap();
        assert!(rows[final_row - 1].trim().is_empty());
        app.tasks[0].description = Some("Short".into());
        let shortened = cache
            .prepare(
                &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
                &app.native_todos,
                0,
                &[],
                &[],
            )
            .nodes[0]
            .rect;
        assert_eq!(shortened.width, 39);
        assert_eq!(shortened.height, 3);
        app.tasks[0].native_source.as_mut().unwrap().steering = false;
        let metrics = dag_card_metrics(&app.tasks[0], 0, 0, false);
        let buffer = dag_node_buffer(
            &app.tasks[0],
            dag_task_color(&app.tasks[0]),
            0,
            true,
            false,
            metrics,
            0,
            false,
            None,
        );
        let prompt_row: String = (1..buffer.area.width - 1)
            .map(|x| buffer[(x, 1)].symbol())
            .collect();
        assert!(prompt_row.contains("Original prompt"));
        assert!(!prompt_row.contains("Steering"));
        assert!(!prompt_row.contains("Short"));
    }

    #[test]
    fn kanban_steering_preview_and_attachment_only_cards_retain_native_selection() {
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Kanban;
        let mut task = super::super::tests::observed_task(1);
        task.title = "OMP Steering - timestamp".into();
        task.description =
            Some("Keep output private.\nRetain the exact full message in inspection.".into());
        task.native_source.as_mut().unwrap().steering = true;
        let id = task.id;
        app.tasks = vec![task];
        app.select_task_in_view(id, DashboardView::Kanban);
        let buffer = render_app(&mut app, 180, 40);
        let hit = matching_hit(&app, |target| matches!(target, Target::Task(1, 0)));
        let shown: String = (hit.content.x..hit.content.right())
            .map(|x| buffer[(x, hit.content.y)].symbol())
            .collect();
        assert!(shown.contains("Steering · Keep output private."));
        assert!(!shown.contains("timestamp"));
        assert_eq!(hit.rect.height, 1);
        assert_eq!(app.selected_task().unwrap().id, id);
        app.tasks[0].description = Some(" \n\t".into());
        app.tasks[0].images.push(herdr_trackr::types::TaskImage {
            kind: "image".into(),
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Wl6U+YAAAAASUVORK5CYII=".into(),
            mime_type: "image/png".into(),
        });
        let metrics = dag_card_metrics(&app.tasks[0], 0, 0, false);
        let buffer = dag_node_buffer(
            &app.tasks[0],
            dag_task_color(&app.tasks[0]),
            0,
            true,
            false,
            metrics,
            0,
            false,
            None,
        );
        let shown = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains("Steering · Image attachment"));
        assert_eq!(app.tasks[0].id, id);
        app.tasks[0].images.clear();
        let buffer = render_app(&mut app, 180, 40);
        let hit = matching_hit(&app, |target| matches!(target, Target::Task(1, 0)));
        let shown: String = (hit.content.x..hit.content.right())
            .map(|x| buffer[(x, hit.content.y)].symbol())
            .collect();
        assert!(shown.contains("Steering · Empty message"));
    }

    #[test]
    fn loop_conditions_grow_to_show_the_complete_expression() {
        let mut app = animation_app();
        let condition = format!(
            "{}final acceptance marker exists",
            "all verification checks pass and ".repeat(20)
        );
        app.tasks = vec![
            dag_task(0, TaskKind::AgenticLoop, Status::Todo, "Loop"),
            dag_task(1, TaskKind::Standard, Status::Todo, "After"),
        ];
        app.tasks[0].task_config = Some(
            serde_json::from_value(serde_json::json!({
                "type": "agentic_loop",
                "end_condition": condition,
                "time_limit_minutes": 60
            }))
            .unwrap(),
        );
        let layout = dag_task_layout(
            &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
            &app.native_todos,
            0,
        );
        let group = &layout.loops[0];
        assert_eq!(group.condition.width, 53);
        assert!(group.condition.height > 9);
        assert!(layout.nodes[1].rect.y > group.false_badge.bottom());
        let area = Rect::new(0, 0, 120, layout.world_height as u16);
        let mut buffer = Buffer::empty(area);
        paint_dag_loop(
            &mut buffer,
            &mut super::super::graphics::Scene::default(),
            DagTransform::new(area, &layout, 0, 0, 1.0),
            group,
            &app.tasks[0],
            false,
            DAG_CARD,
            0,
        );
        let rendered = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("exists)"));
        assert!(!rendered.contains('…'));
    }

    #[test]
    fn dag_continuation_rows_retain_visible_content_when_first_row_is_clipped() {
        let task = dag_task(0, TaskKind::Standard, Status::Todo, "abcdefghij".repeat(6));
        let metrics = task_dag_metrics(5);
        let buffer = dag_node_buffer(
            &task,
            dag_task_color(&task),
            0,
            false,
            true,
            metrics,
            0,
            false,
            None,
        );
        let inner = rounded().inner(buffer.area);
        let first_content = (inner.y..inner.bottom())
            .find(|&y| (inner.x..inner.right()).any(|x| !buffer[(x, y)].symbol().trim().is_empty()))
            .unwrap();
        let world = DagWorldRect {
            x: 0,
            y: 0,
            width: metrics.node_width,
            height: metrics.node_height,
        };
        let transform = DagTransform {
            viewport: Rect::new(0, 0, metrics.node_width as u16, 1),
            pan_x: 0,
            pan_y: i32::from(first_content + 1),
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 1.0,
        };
        let visible = dag_visible_content(&buffer, inner, world, transform);
        assert!(visible.width > 0);
        assert_eq!(visible.y, 0);
        assert_eq!(visible.height, 1);
        assert_eq!(transform.clipped_rect(world), Some(transform.viewport));
    }

    #[test]
    fn canonical_nodes_reserve_five_side_ports_without_displacing_fifo_heads() {
        use ratatui::{Terminal, backend::TestBackend};
        for outgoing in [false, true] {
            let mut app = animation_app();
            app.dashboard_view = DashboardView::Dag;
            app.dag_zoom = 0;
            app.dag_camera_request = DagCameraRequest::None;
            app.tasks = (0..6)
                .map(|index| {
                    dag_task(
                        index,
                        TaskKind::Standard,
                        Status::Todo,
                        format!("Task {index}"),
                    )
                })
                .collect();
            if outgoing {
                app.connections.connections.push(serde_json::json!({
                    "id":"fan-out","configuration":{
                        "source":super::super::connection::task_ref(app.tasks[0].id),
                        "options":app.tasks[1..].iter().enumerate().map(|(index, task)| serde_json::json!({
                            "id":format!("choice-{index}"),"target":super::super::connection::task_ref(task.id)
                        })).collect::<Vec<_>>()
                    }
                }));
            } else {
                for index in 0..5 {
                    app.connections.connections.push(serde_json::json!({
                        "id":format!("incoming-{index}"),"configuration":{
                            "source":super::super::connection::task_ref(app.tasks[index].id),
                            "options":[{"id":"choice","target":super::super::connection::task_ref(app.tasks[5].id)}]
                        }
                    }));
                }
            }
            let mut geometry = Geometry::default();
            let mut terminal = Terminal::new(TestBackend::new(120, 90)).unwrap();
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    render_dag(frame, &mut app, &mut geometry, area, 0);
                    app.connections.draw_arrows(
                        frame.buffer_mut(),
                        &geometry.routing,
                        true,
                        0,
                    );
                })
                .unwrap();
            let anchor = geometry.routing.anchors[if outgoing { 0 } else { 5 }].rect;
            let center = anchor.y + anchor.height / 2;
            let side = anchor.right();
            for offset in -2..=2 {
                let point = geometry
                    .routing
                    .viewport
                    .screen_point(side, center + offset)
                    .unwrap();
                assert!(
                    app.connections
                        .arrow_hits
                        .iter()
                        .any(|(rect, _)| contains(*rect, point.0, point.1))
                );
                if !outgoing {
                    assert_eq!(terminal.backend().buffer()[point].symbol(), "◀");
                }
            }
            if outgoing {
                for destination in &geometry.routing.anchors[1..] {
                    let tip = geometry
                        .routing
                        .viewport
                        .screen_point(
                            destination.rect.right(),
                            destination.rect.y + destination.rect.height / 2,
                        )
                        .unwrap();
                    assert_eq!(terminal.backend().buffer()[tip].symbol(), "◀");
                    assert!(
                        app.connections
                            .arrow_hits
                            .iter()
                            .any(|(rect, _)| { contains(*rect, tip.0, tip.1) })
                    );
                }
            }
            let target = geometry.routing.anchors[5].rect;
            let fifo_head = geometry
                .routing
                .viewport
                .screen_point(target.x + target.width / 2, target.y - 1)
                .unwrap();
            assert_eq!(terminal.backend().buffer()[fifo_head].symbol(), "▼");
            assert!(
                geometry
                    .routing
                    .anchors
                    .windows(2)
                    .all(|pair| pair[0].rect.bottom() < pair[1].rect.y)
            );
        }
    }

    #[test]
    fn dag_camera_keeps_the_real_selection_centered_during_deletion_fade() {
        let mut app = animation_app();
        app.project_id = Some(herdr_trackr::types::DEFAULT_PROJECT_ID);
        app.tasks = (0..100)
            .map(|index| dag_task(index, TaskKind::Standard, Status::Todo, "Camera"))
            .collect();
        app.dag_selected = 52;
        app.accept_afk_deletions(vec![herdr_trackr::types::AfkTaskDeletion {
            task: dag_task(101, TaskKind::AskUser, Status::Todo, "Deleted"),
            position: 0,
            deleted_at_ms: 0,
        }]);
        let display = DisplayTasks::new(&app.tasks, &app.afk_deletions, app.project_id, app.task_numbers());
        let layout = dag_layout(display.len(), 0);
        let selected = layout.nodes[display
            .iter()
            .position(|entry| entry.index == Some(52))
            .unwrap()]
        .rect;
        let viewport = Rect::new(10, 5, 80, 12);
        app.dag_camera_request = DagCameraRequest::CenterSelected;
        apply_dag_camera(&mut app, &layout, viewport);
        let transform = DagTransform::new(
            viewport,
            &layout,
            app.dag_pan_x,
            app.dag_pan_y,
            dag_scale(app.dag_zoom),
        );
        let center = transform.precise_point(
            f64::from(selected.x) + f64::from(selected.width) / 2.0,
            f64::from(selected.y) + f64::from(selected.height) / 2.0,
        );
        assert!(
            (center.0 - (f64::from(viewport.x) + f64::from(viewport.width) / 2.0)).abs() <= 0.5
        );
        assert!(
            (center.1 - (f64::from(viewport.y) + f64::from(viewport.height) / 2.0)).abs() <= 0.5
        );
    }

    #[test]
    fn dag_camera_clamps_reveals_and_centers_selected_nodes() {
        let mut app = animation_app();
        app.tasks = (0..100)
            .map(|index| dag_task(index, TaskKind::Standard, Status::Todo, "Camera"))
            .collect();
        app.dag_zoom = DAG_DEFAULT_ZOOM;
        app.dag_pan_x = i32::MAX;
        app.dag_pan_y = i32::MAX;
        let viewport = Rect::new(10, 5, 80, 12);
        let layout = dag_layout(app.tasks.len(), 0);
        let bounds = dag_pan_bounds(&layout, viewport, dag_scale(app.dag_zoom));
        apply_dag_camera(&mut app, &layout, viewport);
        assert_eq!((app.dag_pan_x, app.dag_pan_y), (bounds.max_x, bounds.max_y));

        app.dag_selected = 52;
        app.dag_pan_x = 0;
        app.dag_pan_y = 0;
        app.dag_camera_request = DagCameraRequest::RevealSelected;
        apply_dag_camera(&mut app, &layout, viewport);
        let selected = layout.nodes[app.dag_selected].rect;
        assert!(selected.x >= app.dag_pan_x);
        assert!(selected.right() <= app.dag_pan_x + i32::from(viewport.width));
        assert!(selected.y >= app.dag_pan_y);
        assert!(selected.bottom() <= app.dag_pan_y + i32::from(viewport.height));
        assert_eq!(app.dag_camera_request, DagCameraRequest::None);

        app.dag_camera_request = DagCameraRequest::CenterSelected;
        apply_dag_camera(&mut app, &layout, viewport);
        let transform = DagTransform::new(
            viewport,
            &layout,
            app.dag_pan_x,
            app.dag_pan_y,
            dag_scale(app.dag_zoom),
        );
        let center = transform.precise_point(
            f64::from(selected.x) + f64::from(selected.width) / 2.0,
            f64::from(selected.y) + f64::from(selected.height) / 2.0,
        );
        assert!(
            (center.0 - (f64::from(viewport.x) + f64::from(viewport.width) / 2.0)).abs() <= 0.5
        );
        assert!(
            (center.1 - (f64::from(viewport.y) + f64::from(viewport.height) / 2.0)).abs() <= 0.5
        );
        let camera = (app.dag_zoom, app.dag_pan_x, app.dag_pan_y);
        app.dag_selected = 0;
        apply_dag_camera(&mut app, &layout, viewport);
        assert_eq!(
            (app.dag_zoom, app.dag_pan_x, app.dag_pan_y),
            camera,
            "ordinary redraws do not recenter on selection"
        );
    }

    #[test]
    fn cursor_zoom_preserves_node_interiors_gaps_and_empty_space() {
        let mut app = animation_app();
        app.tasks = (0..100)
            .map(|index| dag_task(index, TaskKind::Standard, Status::Todo, "Focus"))
            .collect();
        let viewport = Rect::new(10, 5, 80, 20);
        let layout = dag_layout(app.tasks.len(), 0);
        for (old_zoom, new_zoom) in (0..DAG_ZOOM_LEVELS - 1)
            .map(|z| (z, z + 1))
            .chain((1..DAG_ZOOM_LEVELS).rev().map(|z| (z, z - 1)))
        {
            for world_x in [1.0, 20.25, 39.5] {
                let old_scale = dag_scale(old_zoom);
                let old_bounds = dag_pan_bounds(&layout, viewport, old_scale);
                let centered = DagTransform::new(viewport, &layout, 0, 0, old_scale);
                app.dag_pan_x = ((world_x * old_scale + centered.offset_x - 10.0).round() as i32)
                    .clamp(old_bounds.min_x, old_bounds.max_x);
                app.dag_pan_y = (-5).clamp(old_bounds.min_y, old_bounds.max_y);
                let before =
                    DagTransform::new(viewport, &layout, app.dag_pan_x, app.dag_pan_y, old_scale);
                let pointer = (viewport.x + 10, viewport.y + 5);
                let world = (
                    (10.0 + f64::from(before.pan_x) - before.offset_x) / old_scale,
                    (5.0 + f64::from(before.pan_y) - before.offset_y) / old_scale,
                );
                let new_bounds = dag_pan_bounds(&layout, viewport, dag_scale(new_zoom));
                let centered = DagTransform::new(viewport, &layout, 0, 0, dag_scale(new_zoom));
                let requested_x =
                    (world.0 * dag_scale(new_zoom) + centered.offset_x - 10.0).round() as i32;
                let requested_y =
                    (world.1 * dag_scale(new_zoom) + centered.offset_y - 5.0).round() as i32;
                app.dag_zoom = new_zoom;
                app.dag_camera_request = DagCameraRequest::ZoomAt {
                    screen_x: pointer.0,
                    screen_y: pointer.1,
                    old_zoom,
                };
                apply_dag_camera(&mut app, &layout, viewport);
                let after = DagTransform::new(
                    viewport,
                    &layout,
                    app.dag_pan_x,
                    app.dag_pan_y,
                    dag_scale(new_zoom),
                )
                .precise_point(world.0, world.1);
                if (new_bounds.min_x..=new_bounds.max_x).contains(&requested_x) {
                    assert!(
                        (after.0 - f64::from(pointer.0)).abs() <= 0.5,
                        "{old_zoom}->{new_zoom}: {after:?}"
                    );
                } else {
                    assert_eq!(
                        app.dag_pan_x,
                        requested_x.clamp(new_bounds.min_x, new_bounds.max_x)
                    );
                }
                if (new_bounds.min_y..=new_bounds.max_y).contains(&requested_y) {
                    assert!(
                        (after.1 - f64::from(pointer.1)).abs() <= 0.5,
                        "{old_zoom}->{new_zoom}: {after:?}"
                    );
                } else {
                    assert_eq!(
                        app.dag_pan_y,
                        requested_y.clamp(new_bounds.min_y, new_bounds.max_y)
                    );
                }
            }
        }
    }

    #[test]
    fn dag_pan_translates_nodes_routes_and_hits_through_one_clipped_transform() {
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.dag_zoom = DAG_ZOOM_LEVELS - 1;
        app.tasks = (0..16)
            .map(|index| dag_task(index, TaskKind::Standard, Status::Todo, "Task"))
            .collect();
        for pan in [0, 9] {
            app.dag_pan_x = pan;
            let surface = render_app(&mut app, 85, 65);
            let viewport = dag_viewport(app.geometry.dag);
            let layout = &app.task_graph.layout;
            let transform = DagTransform::new(
                viewport,
                &layout,
                pan,
                app.dag_pan_y,
                dag_scale(app.dag_zoom),
            );
            for node in &layout.nodes {
                let expected = transform.clipped_rect(node.rect);
                let hit = app.geometry.hits.iter().find(
                    |hit| matches!(hit.target, Target::DagTask(index) if index == node.index),
                );
                assert_eq!(hit.map(|hit| hit.rect), expected);
            }
            for pair in layout.nodes.windows(2) {
                for cell in
                    dag_route_cells(&dag_task_continuation(&layout, pair[0], pair[1]).points)
                {
                    let (x, y) = transform.screen_point(cell.x, cell.y);
                    if transform.contains_screen_point(x, y) {
                        assert_eq!(surface[(x as u16, y as u16)].symbol(), cell.symbol);
                    }
                }
            }
        }
    }

    #[test]
    fn dag_saved_routes_follow_reordered_resized_and_removed_tasks() {
        use ratatui::{Terminal, backend::TestBackend};

        fn render(app: &mut App) -> Buffer {
            let mut terminal = Terminal::new(TestBackend::new(120, 180)).unwrap();
            let mut geometry = Geometry::default();
            terminal
                .draw(|frame| {
                    render_dag(frame, app, &mut geometry, Rect::new(0, 0, 120, 180), 0);
                })
                .unwrap();
            app.geometry = geometry;
            terminal.backend().buffer().clone()
        }

        let mut app = animation_app();
        app.tasks = (0..4)
            .map(|index| dag_task(index, TaskKind::Standard, Status::Todo, "Task"))
            .collect();
        let source = app.tasks[0].clone();
        app.connections.connections.push(serde_json::json!({
            "id": "saved",
            "configuration": {
                "source": super::super::connection::task_ref(source.id),
                "options": [{
                    "id": "next",
                    "target": super::super::connection::task_ref(app.tasks[3].id)
                }]
            }
        }));
        render(&mut app);
        for transition in 0..4 {
            match transition {
                0 => app.tasks.swap(0, 3),
                1 => app.tasks[0].task_kind = TaskKind::AgenticLoop,
                2 => {
                    app.tasks.pop();
                }
                _ => app.tasks.insert(0, source.clone()),
            }
            let reused = render(&mut app);
            let hits = app.connections.arrow_hits.clone();
            if transition == 2 {
                assert!(
                    hits.iter().all(|(_, id)| id != "saved"),
                    "a removed source must not retain a selectable saved route"
                );
            }
            app.geometry.routing.anchors.clear();
            assert_eq!(reused, render(&mut app));
            assert_eq!(hits, app.connections.arrow_hits);
        }
    }

    #[test]
    fn dag_blit_skips_cjk_glyphs_clipped_by_either_horizontal_edge() {
        fn clipped_surface(world_x: i32) -> Buffer {
            use ratatui::{Terminal, backend::TestBackend};

            let mut source = Buffer::empty(Rect::new(0, 0, 2, 1));
            Paragraph::new("界").render(Rect::new(0, 0, 2, 1), &mut source);
            let transform = DagTransform {
                viewport: Rect::new(1, 0, 2, 1),
                pan_x: 0,
                pan_y: 0,
                offset_x: 0.0,
                offset_y: 0.0,
                scale: 1.0,
            };
            let backend = TestBackend::new(4, 1);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    frame.render_widget(Paragraph::new("│..│"), frame.area());
                    blit_dag_node(
                        frame.buffer_mut(),
                        &source,
                        DagWorldRect {
                            x: world_x,
                            y: 0,
                            width: 2,
                            height: 1,
                        },
                        transform,
                    );
                })
                .unwrap();
            terminal.backend().buffer().clone()
        }

        let left = clipped_surface(-1);
        assert_eq!(left[(0, 0)].symbol(), "│");
        assert_eq!(left[(1, 0)].symbol(), ".");
        let right = clipped_surface(1);
        assert_eq!(right[(2, 0)].symbol(), ".");
        assert_eq!(right[(3, 0)].symbol(), "│");
    }

    #[test]
    fn dag_border_only_clipping_keeps_click_hit_without_hover_repaint() {
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.dag_zoom = DAG_DEFAULT_ZOOM;
        app.dag_selected = 1;
        app.tasks = (0..100)
            .map(|index| dag_task(index, TaskKind::Standard, Status::Todo, "Plain task"))
            .collect();
        app.hovered_task_id = Some(app.tasks[0].id);
        render_app(&mut app, 65, 28);
        let first = app.task_graph.layout.nodes[0].rect;
        // Clip at the bottom viewport edge; the top edge is now header chrome.
        app.dag_pan_y = first.y - i32::from(dag_viewport(app.geometry.dag).height) + 1;

        let surface = render_app(&mut app, 65, 28);
        let hit = matching_hit(
            &app,
            |target| matches!(target, Target::DagTask(index) if *index == 0),
        );
        assert_eq!(hit.rect.height, 1);
        assert_eq!(hit.content.height, 0);
        assert!(
            (hit.rect.x..hit.rect.right())
                .any(|x| !surface[(x, hit.rect.y)].symbol().trim().is_empty())
        );
        assert!(matches!(
            app.geometry.target(hit.rect.x, hit.rect.y),
            Some((Target::DagTask(0), _))
        ));
    }

    #[test]
    fn observed_prompt_order_arrows_render_without_fifo_reorder_targets() {
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.tasks = vec![
            super::super::tests::observed_task(102),
            dag_task(0, TaskKind::Standard, Status::Done, "Managed first"),
            dag_task(1, TaskKind::Standard, Status::Done, "Managed second"),
            super::super::tests::observed_task(103),
        ];
        let surface = render_app(&mut app, 240, 80);
        let viewport = dag_viewport(app.geometry.dag);
        let layout = &app.task_graph.layout;
        let transform = DagTransform::new(
            viewport,
            &layout,
            app.dag_pan_x,
            app.dag_pan_y,
            dag_scale(app.dag_zoom),
        );
        assert_eq!(layout.sequence, vec![(1, 2), (0, 3)]);
        for &(from, to) in &layout.sequence {
            let route = dag_route_cells(
                &dag_task_continuation(&layout, layout.nodes[from], layout.nodes[to]).points,
            );
            assert_eq!(route.last().unwrap().symbol, "▼");
            for cell in route {
                let (x, y) = transform.screen_point(cell.x, cell.y);
                assert!(transform.contains_screen_point(x, y));
                assert_eq!(surface[(x as u16, y as u16)].symbol(), cell.symbol);
                let reorder_target = app
                    .geometry
                    .fifo_drop_hits
                    .iter()
                    .any(|(rect, _)| contains(*rect, x as u16, y as u16));
                assert_eq!(reorder_target, from == 1);
            }
        }
    }

    #[test]
    fn wrapped_activity_scroll_reaches_the_final_inner_row() {
        let mut task = interaction_task(TaskKind::Standard, None);
        task.status = Status::Todo;
        let mut app = animation_app();
        app.tasks = vec![task];

        let _initial_surface = render_app(&mut app, 30, 24);
        let details_inner = app.inspector.body;
        app.tasks[0].execution_output = Some(format!(
            "{}\nFINAL DETAILS ROW",
            "W".repeat(usize::from(details_inner.width) * usize::from(details_inner.height + 1))
        ));
        app.inspector.tab = super::super::inspector::Tab::Activity;
        app.detail_scroll = u16::MAX;

        let surface = render_app(&mut app, 30, 24);
        let details_inner = app.inspector.body;
        let visible_details = (details_inner.y..details_inner.bottom())
            .map(|y| buffer_row(&surface, y, 30))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(app.detail_scroll > 0);
        assert!(visible_details.contains("FINAL DETAILS ROW"));
    }

    #[test]
    fn fitting_loop_graph_centers_the_return_rail_on_initial_view_and_reset() {
        let mut app = animation_app();
        app.tasks = vec![
            dag_task(0, TaskKind::Standard, Status::Done, "Before"),
            dag_task(1, TaskKind::AgenticLoop, Status::Todo, "Loop"),
            dag_task(2, TaskKind::Standard, Status::Todo, "After"),
        ];
        let layout = dag_task_layout(
            &DisplayTasks::new(&app.tasks, &[], app.project_id, app.task_numbers()),
            &app.native_todos,
            0,
        );
        let condition = &layout.loops[0];
        let left_border = f64::from(condition.condition.x) + 0.5;
        let return_rail = f64::from(
            condition.routes[2]
                .iter()
                .map(|point| point.0)
                .max()
                .unwrap(),
        ) + 0.5;
        for zoom in [2, DAG_DEFAULT_ZOOM, 11] {
            app.dag_zoom = zoom;
            let scale = dag_scale(zoom);
            // Content fits, but the old symmetric routing allocation does not.
            let width = ((return_rail - left_border) * scale).ceil() as u16 + 6;
            let viewport = Rect::new(7, 3, width, 80);
            for reset in [false, true] {
                app.dag_pan_x = if reset { 17 } else { 0 };
                app.dag_pan_y = 0;
                app.dag_camera_request = if reset {
                    DagCameraRequest::CenterSelected
                } else {
                    DagCameraRequest::None
                };
                apply_dag_camera(&mut app, &layout, viewport);
                let transform =
                    DagTransform::new(viewport, &layout, app.dag_pan_x, app.dag_pan_y, scale);
                let left = transform.precise_point(left_border, 0.0).0;
                let right = transform.precise_point(return_rail, 0.0).0;
                let viewport_center = f64::from(viewport.x) + f64::from(viewport.width) * 0.5;
                assert!(
                    ((left + right) * 0.5 - viewport_center).abs() <= 1.0,
                    "the entire condition and return rail must be centered, zoom={zoom}, reset={reset}"
                );
                assert!(left >= f64::from(viewport.x));
                assert!(right <= f64::from(viewport.right()));
                app.dag_pan_x += 4;
                let camera = (app.dag_zoom, app.dag_pan_x, app.dag_pan_y);
                apply_dag_camera(&mut app, &layout, viewport);
                assert_eq!(
                    (app.dag_zoom, app.dag_pan_x, app.dag_pan_y),
                    camera,
                    "normal redraw retains a deliberately panned camera"
                );
            }
        }
    }

    #[test]
    fn dag_centers_smaller_world_by_default_with_bounded_pan_room() {
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.dag_zoom = 0;
        app.tasks = vec![
            dag_task(0, TaskKind::Standard, Status::Todo, "First"),
            dag_task(1, TaskKind::Standard, Status::Todo, "Second"),
        ];
        let _surface = render_app(&mut app, 120, 80);
        let viewport = dag_viewport(app.geometry.dag);
        let layout = &app.task_graph.layout;
        let first = matching_hit(
            &app,
            |target| matches!(target, Target::DagTask(index) if *index == 0),
        );
        assert_eq!(
            first.rect.x,
            viewport.x
                + u16::try_from(
                    (i32::from(viewport.width) - layout.world_width) / 2 + layout.nodes[0].rect.x
                )
                .unwrap()
        );
        assert_eq!(
            first.rect.y,
            viewport.y
                + u16::try_from(
                    (i32::from(viewport.height) - layout.world_height) / 2 + layout.nodes[0].rect.y
                )
                .unwrap()
        );
        assert!(app.geometry.dag_min_pan_x < 0);
        assert!(app.geometry.dag_min_pan_y < 0);
        assert!(app.geometry.dag_max_pan_x > 0);
        assert!(app.geometry.dag_max_pan_y > 0);
        assert_eq!(app.dag_pan_x, 0);
        assert_eq!(app.dag_pan_y, 0);
    }

    #[test]
    fn rendering_dag_is_read_only_for_fifo_tasks_and_selection_state() {
        let mut app = animation_app();
        app.dashboard_view = DashboardView::Dag;
        app.dag_selected = 2;
        app.selected = [1, 0, 1];
        app.offsets = [1, 0, 0];
        app.column = 2;
        app.tasks = (0..5)
            .map(|index| {
                dag_task(
                    index,
                    TaskKind::Standard,
                    [Status::Todo, Status::Doing, Status::Done][index % 3],
                    format!("Immutable {}", index + 1),
                )
            })
            .collect();
        let tasks_before = app
            .tasks
            .iter()
            .map(|task| (task.id, task.title.clone(), task.status, task.task_kind))
            .collect::<Vec<_>>();
        let selected_before = app.selected;
        let offsets_before = app.offsets;
        let column_before = app.column;
        let dag_selected_before = app.dag_selected;

        let _surface = render_app(&mut app, 65, 28);

        assert_eq!(
            app.tasks
                .iter()
                .map(|task| (task.id, task.title.clone(), task.status, task.task_kind))
                .collect::<Vec<_>>(),
            tasks_before
        );
        assert_eq!(app.selected, selected_before);
        assert_eq!(app.offsets, offsets_before);
        assert_eq!(app.column, column_before);
        assert_eq!(app.dag_selected, dag_selected_before);
    }
    #[test]
    fn kanban_code_routes_leave_task_icons_and_right_edge_clearance_intact() {
        let mut app = animation_app();
        let mut source = interaction_task(TaskKind::AskUser, None);
        source.id = uuid::Uuid::from_u128(101);
        source.status = Status::Todo;
        let mut destination = interaction_task(TaskKind::PromptUserToCompleteTask, None);
        destination.id = uuid::Uuid::from_u128(102);
        destination.status = Status::Doing;
        app.connections.connections.push(serde_json::json!({
            "id":"route","configuration":{"source":super::super::connection::task_ref(source.id),
            "options":[{"id":"choice","target":super::super::connection::task_ref(destination.id)}]}
        }));
        app.connections.selected = Some("route".into());
        app.tasks = vec![source, destination];
        let surface = render_app(&mut app, 90, 40);
        let hit = matching_hit(&app, |target| matches!(target, Target::Task(0, 0)));
        let icon_x = (hit.rect.x..hit.rect.right())
            .find(|x| surface[(*x, hit.rect.y)].symbol() == "🗨")
            .expect("source icon survives routing");
        assert!(hit.rect.right().saturating_sub(icon_x) >= 3);
        assert!(
            app.connections
                .arrow_hits
                .iter()
                .all(|(rect, _)| rect.y != hit.rect.y || rect.x.abs_diff(icon_x) > 1)
        );
    }

    #[test]
    fn same_column_return_enters_left_without_overwriting_icons_or_borders() {
        let mut app = animation_app();
        app.tasks = (0..3)
            .map(|index| {
                dag_task(
                    index,
                    TaskKind::PromptUserToCompleteTask,
                    Status::Todo,
                    "Task",
                )
            })
            .collect();
        app.connections.connections.push(serde_json::json!({
            "id":"backward","configuration":{"source":super::super::connection::task_ref(app.tasks[2].id),
            "options":[{"id":"choice","target":super::super::connection::task_ref(app.tasks[0].id)}]}
        }));
        let surface = render_app(&mut app, 90, 40);
        let column = app.geometry.columns[0];
        let hit = matching_hit(&app, |target| matches!(target, Target::Task(0, 0)));
        let icon = (hit.rect.x..hit.rect.right())
            .find(|&x| surface[(x, hit.rect.y)].symbol() == "♙")
            .unwrap();
        assert_eq!(surface[(icon + 1, hit.rect.y)].symbol(), " ");
        assert_eq!(surface[(hit.rect.x - 1, hit.rect.y)].symbol(), "▶");
        assert!(app.connections.arrow_hits.iter().all(|(rect, _)| {
            rect.x > column.x
                && rect.x < column.right() - 1
                && rect.y > column.y
                && rect.y < column.bottom() - 1
        }));
        for y in hit.rect.y..=hit.rect.y + 2 {
            assert_eq!(surface[(column.right() - 1, y)].symbol(), "│");
        }
    }

    #[test]
    fn selecting_a_route_clears_task_selection_in_both_boards() {
        for dashboard in [DashboardView::Kanban, DashboardView::Dag] {
            let mut app = animation_app();
            app.dashboard_view = dashboard;
            app.tasks = (0..2)
                .map(|index| dag_task(index, TaskKind::Standard, Status::Todo, "Task"))
                .collect();
            app.connections.connections.push(serde_json::json!({
                "id":"saved", "configuration":{
                    "source":super::super::connection::task_ref(app.tasks[0].id),
                    "options":[{"id":"next","target":super::super::connection::task_ref(app.tasks[1].id)}]
                }
            }));
            render_app(&mut app, 120, 40);
            assert!(app.selected_task().is_some());
            app.key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::F(6),
                crossterm::event::KeyModifiers::NONE,
            ));
            assert_eq!(app.connections.selected.as_deref(), Some("saved"));
            render_app(&mut app, 120, 40);
            assert!(app.selected_task().is_none());
        }
    }

    #[test]
    fn header_brand_reserves_eight_columns_without_overlapping_project_tabs() {
        for width in [110, 111, 124] {
            let mut app = animation_app();
            let surface = render_app(&mut app, width, 40);
            let reserved = if width >= 111 { 8 } else { 0 };
            assert_eq!(app.geometry.project_tabs.x, reserved);
            assert!(app.geometry.project_tabs.right() <= width);
            if reserved > 0 {
                for (index, symbol) in " Trackr".chars().enumerate() {
                    assert_eq!(surface[(index as u16, 1)].symbol(), symbol.to_string());
                }
            }
        }
    }

    #[test]
    fn dashboard_pairs_have_equal_paint_and_hit_widths_with_shared_separator_ownership() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut app = animation_app();
        app.project_id = Some(uuid::Uuid::from_u128(1));
        for width in [0, 1, 5, 14, 25, 29, 51, 69] {
            app.header_scene.reset(true);
            let mut terminal = Terminal::new(TestBackend::new(80, 3)).unwrap();
            let mut geometry = Geometry::default();
            let area = Rect::new(0, 0, width, 3);
            terminal
                .draw(|frame| render_dashboard_tabs(frame, &mut app, &mut geometry, area))
                .unwrap();
            assert_eq!(app.header_scene.buttons.len(), geometry.hits.len());
            assert_eq!(geometry.hits.len() % 2, 0);
            for (buttons, hits) in app
                .header_scene
                .buttons
                .chunks_exact(2)
                .zip(geometry.hits.chunks_exact(2))
            {
                assert_eq!(buttons[0].rect.width, buttons[1].rect.width);
                assert_eq!(hits[0].rect.width, hits[1].rect.width);
                assert_eq!(buttons[0].rect, hits[0].rect);
                assert_eq!(buttons[1].rect, hits[1].rect);
                assert!(hits[1].rect.right() <= area.right());
                let (_, owner) = geometry.target(hits[0].rect.right() - 1, 1).unwrap();
                assert_eq!(owner, hits[1].rect);
            }
        }
    }

    #[test]
    fn dashboard_icon_label_groups_have_equal_left_and_right_padding() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut app = animation_app();
        app.project_id = Some(uuid::Uuid::from_u128(1));
        app.header_scene.reset(true);
        let mut terminal = Terminal::new(TestBackend::new(69, 3)).unwrap();
        terminal
            .draw(|frame| {
                render_dashboard_tabs(
                    frame,
                    &mut app,
                    &mut Geometry::default(),
                    Rect::new(0, 0, 69, 3),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        for button in &app.header_scene.buttons {
            let icon = app
                .header_scene
                .icons
                .iter()
                .find(|icon| button.label.contains((icon.rect.x, icon.rect.y).into()))
                .unwrap();
            let text_right = (button.label.x..button.label.right())
                .rev()
                .find(|&x| buffer[(x, 1)].symbol() != " ")
                .unwrap()
                + 1;
            assert_eq!(
                icon.rect.x - button.rect.x,
                button.rect.right() - text_right,
                "unbalanced icon/text padding in {:?}",
                button.rect
            );
        }
    }

    #[test]
    fn selected_workspace_tab_does_not_cover_the_board_with_a_tooltip() {
        let mut app = animation_app();
        let id = app.project_id.unwrap();
        for mouse in [true, false] {
            app.menu_hovered = mouse.then_some(MenuHover::Project(0));
            app.toolbar_selected = (!mouse).then_some(ToolbarHover::Header(super::super::HeaderControl::Project(id)));
            render_app(&mut app, 124, 32);
            assert!(app.geometry.hits.iter().any(|hit| matches!(hit.target, Target::Project(0))));
            assert!(app.connections.scene.native_text.is_empty());
        }
    }

    #[test]
    fn project_tab_hover_preserves_static_label_colors() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut app = animation_app();
        app.projects = (0..2)
            .map(|index| herdr_trackr::types::Project {
                id: uuid::Uuid::from_u128(index + 1),
                name: format!("Project {index}"),
                max_parallel_tasks: 1,
                max_agents: 16,
                workspace_binding: Default::default(),
            })
            .collect();
        app.project_id = Some(app.projects[0].id);
        let mut terminal = Terminal::new(TestBackend::new(100, 3)).unwrap();
        let mut original = None;
        for hovered in [
            None,
            Some(MenuHover::Project(0)),
            Some(MenuHover::Project(1)),
            Some(MenuHover::ProjectCreate),
        ] {
            app.menu_hovered = hovered;
            app.project_tabs_scene.reset(false);
            terminal
                .draw(|frame| {
                    render_project_tabs(
                        frame,
                        &mut app,
                        &mut Geometry::default(),
                        Rect::new(0, 0, 100, 3),
                    )
                })
                .unwrap();
            if let Some(original) = &original {
                assert_eq!(
                    terminal.backend().buffer(),
                    original,
                    "hover must not recolor either project label or the fixed +"
                );
            } else {
                original = Some(terminal.backend().buffer().clone());
            }
        }
    }

    #[test]
    fn native_header_labels_remain_visible_with_and_without_graphics() {
        let mut app = animation_app();
        app.project_id = Some(uuid::Uuid::from_u128(1));
        app.projects = vec![herdr_trackr::types::Project {
            id: app.project_id.unwrap(),
            name: "Project".into(),
            max_parallel_tasks: 1,
            max_agents: 16,
            workspace_binding: Default::default(),
        }];
        for width in [88, 124, 220] {
            for graphics in [true, false] {
                app.connections.scene.enabled = graphics;
                let surface = render_app(&mut app, width, 24);
                for (target, label) in [
                    (Target::ProjectSave, "Save"),
                    (Target::ProjectLoad, "Load"),
                    (Target::Play, "▶"),
                    (Target::Project(0), "Project"),
                    (Target::ProjectCreate, "+"),
                ] {
                    let hit = matching_hit(&app, |candidate| {
                        std::mem::discriminant(candidate) == std::mem::discriminant(&target)
                    });
                    label_cells_in_area(&surface, hit.content, label);
                }
                if width == 220 {
                    for (target, label) in [
                        (Target::KanbanTab, "Kanban"),
                        (Target::DagTab, "Graph"),
                        (Target::New, "New Task"),
                        (Target::Connect, "Connect"),
                        (Target::Edit, "Edit"),
                        (Target::Duplicate, "Duplicate"),
                        (Target::Delete, "Delete"),
                        (Target::ListMaker, "Orchestrate"),
                        (Target::Decisions, "Decisions"),
                        (Target::Refresh, "Refresh"),
                    ] {
                        let hit = matching_hit(&app, |candidate| {
                            std::mem::discriminant(candidate) == std::mem::discriminant(&target)
                        });
                        label_cells_in_area(&surface, hit.content, label);
                    }
                }
            }
        }
    }

    #[test]
    fn project_padding_compresses_before_overflow_and_keeps_title_spaces() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut app = animation_app();
        app.projects = ["One", "Two", "Six"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| herdr_trackr::types::Project {
                id: uuid::Uuid::from_u128(index as u128 + 1),
                name: name.into(),
                max_parallel_tasks: 1,
                max_agents: 16,
                workspace_binding: Default::default(),
            })
            .collect();
        let mut widths = Vec::new();
        for width in [60, 30] {
            app.project_tabs_scene.reset(true);
            let mut terminal = Terminal::new(TestBackend::new(80, 3)).unwrap();
            let mut geometry = Geometry::default();
            terminal
                .draw(|frame| {
                    render_project_tabs(frame, &mut app, &mut geometry, Rect::new(0, 0, width, 3))
                })
                .unwrap();
            assert_eq!(app.project_tab_scroll.maximum, 0);
            let projects = geometry
                .hits
                .iter()
                .filter(|hit| matches!(hit.target, Target::Project(_)))
                .collect::<Vec<_>>();
            assert_eq!(projects.len(), 3);
            widths.push(projects[0].rect.width);
            for hit in projects {
                // Three shoulder cells plus at least one unobstructed title space.
                assert!(hit.content.x >= hit.rect.x + 4);
                assert!(hit.content.right() <= hit.rect.right() - 4);
            }
        }
        assert!(widths[0] > widths[1]);
    }

    #[test]
    fn project_tabs_keep_distinct_labels_and_selected_overlap_ownership() {
        let mut app = animation_app();
        let first = uuid::Uuid::from_u128(31);
        let second = uuid::Uuid::from_u128(32);
        app.projects = vec![
            herdr_trackr::types::Project {
                id: first,
                name: "Default".into(),
                max_parallel_tasks: 1,
                max_agents: 16,
                workspace_binding: Default::default(),
            },
            herdr_trackr::types::Project {
                id: second,
                name: "Rosa's space".into(),
                max_parallel_tasks: 1,
                max_agents: 16,
                workspace_binding: Default::default(),
            },
        ];
        app.project_id = Some(first);
        render_app(&mut app, 120, 24);

        let first_tab = matching_hit(&app, |target| matches!(target, Target::Project(0)));
        let second_tab = matching_hit(&app, |target| matches!(target, Target::Project(1)));
        let plus = matching_hit(&app, |target| matches!(target, Target::ProjectCreate));
        assert!(!first_tab.rect.intersection(second_tab.rect).is_empty());
        assert!(
            first_tab
                .content
                .intersection(second_tab.content)
                .is_empty()
        );
        assert!(second_tab.content.intersection(plus.content).is_empty());
        assert!(matches!(
            app.geometry.target(second_tab.rect.x, first_tab.content.y),
            Some((Target::Project(0), _))
        ));
    }

    // Each click must submit directly, including while a tab scrolls behind the button.
    // Reject it and dismiss feedback to exercise the next position on the same strip.
    fn finish_tab_create(app: &mut App, requests: &std::sync::mpsc::Receiver<super::super::network::Work>, previous: usize) {
        use super::super::network::{Failure, Work};
        let previous = app.projects[previous].id;
        let mut creates = requests.try_iter().filter_map(|work| match work {
            Work::CreateProject(request) => Some(request), _ => None,
        });
        let request = creates.next().expect("one click must create a workspace");
        assert!(creates.next().is_none());
        assert_eq!(app.project_action, None);
        assert_eq!(app.project_id, Some(request.operation_id));
        app.receive_project_creation(request.operation_id, Err(Failure { message: "Offline".into(), uncertain: false }));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.project_id, Some(previous));
        assert!(app.project_creation.is_none());
    }

    #[test]
    fn fixed_plus_keeps_its_glyph_and_clicks_as_selected_projects_scroll_behind_it() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{Terminal, backend::TestBackend};

        let mut app = animation_app();
        let (work, requests) = std::sync::mpsc::channel();
        app.work = work;
        app.projects = (0..4)
            .map(|index| herdr_trackr::types::Project {
                id: uuid::Uuid::from_u128(index + 1),
                name: format!("Project {index}"),
                max_parallel_tasks: 1,
                max_agents: 16,
                workspace_binding: Default::default(),
            })
            .collect();
        let area = Rect::new(4, 0, 40, 3);
        let glyph_x = area.right() - 5;
        let mut terminal = Terminal::new(TestBackend::new(60, 3)).unwrap();
        // Include both a title crossing the '+' and a selected shoulder that
        // starts beyond the normal project viewport.
        for selected in [2, 3] {
            app.project_id = Some(app.projects[selected].id);
            app.project_tabs_scene.reset(false);
            let mut geometry = Geometry::default();
            terminal
                .draw(|frame| render_project_tabs(frame, &mut app, &mut geometry, area))
                .unwrap();
            // Sweep from the leftmost through every intermediate position to
            // the rightmost scroll, without selection-triggered auto-reveal.
            for offset in 0..=app.project_tab_scroll.maximum {
                app.project_tab_scroll.offset = offset;
                app.menu_hovered = Some(MenuHover::ProjectCreate);
                app.project_tabs_scene.reset(false);
                let mut geometry = Geometry::default();
                terminal
                    .draw(|frame| render_project_tabs(frame, &mut app, &mut geometry, area))
                    .unwrap();
                assert_eq!(
                    terminal.backend().buffer()[(glyph_x, 1)].symbol(),
                    "+",
                    "selected {selected}, scroll {offset}"
                );
                assert_eq!(app.menu_hovered, Some(MenuHover::ProjectCreate));
                for x in [area.right() - 9, glyph_x, area.right() - 1] {
                    assert!(matches!(
                        geometry.target(x, 1),
                        Some((Target::ProjectCreate, _))
                    ));
                }
                app.geometry = geometry;
                app.mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: glyph_x,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                });
                finish_tab_create(&mut app, &requests, selected);
            }
        }
    }

    #[test]
    fn project_strip_keeps_selected_unicode_name_and_add_action_inside_narrow_widths() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{Terminal, backend::TestBackend};

        let mut app = animation_app();
        let (work, requests) = std::sync::mpsc::channel();
        app.work = work;
        app.projects = (0..4)
            .map(|index| herdr_trackr::types::Project {
                id: uuid::Uuid::from_u128(index + 1),
                name: if index == 2 {
                    "界e\u{301}界 A project with a very long name".into()
                } else {
                    format!("Project {index}")
                },
                max_parallel_tasks: 1,
                max_agents: 16,
                workspace_binding: Default::default(),
            })
            .collect();
        app.project_id = Some(app.projects[2].id);
        for width in [8, 9, 13, 14, 15, 22, 35, 80] {
            app.project_tabs_scene.reset(false);
            let mut terminal = Terminal::new(TestBackend::new(100, 3)).unwrap();
            let mut geometry = Geometry::default();
            let area = Rect::new(4, 0, width, 3);
            terminal
                .draw(|frame| render_project_tabs(frame, &mut app, &mut geometry, area))
                .unwrap();
            let surface = terminal.backend().buffer();
            if width < 9 {
                assert!(geometry.hits.is_empty());
                continue;
            }
            let plus = geometry
                .hits
                .iter()
                .find(|hit| matches!(hit.target, Target::ProjectCreate))
                .unwrap();
            hit_label_cells(surface, plus, "+");
            let plus_content = plus.content;
            assert!(matches!(
                geometry.target(plus_content.x, plus_content.y),
                Some((Target::ProjectCreate, _))
            ));
            for hit in &geometry.hits {
                assert!(hit.rect.x >= area.x && hit.rect.right() <= area.right());
                if !hit.content.is_empty() {
                    assert!(geometry.target(hit.content.x, hit.content.y).is_some());
                }
            }
            let mut ordered = geometry.hits.iter().collect::<Vec<_>>();
            ordered.sort_by_key(|hit| hit.rect.x);
            for pair in ordered.windows(2) {
                assert!(!pair[0].rect.intersection(pair[1].rect).is_empty());
                assert!(pair[0].content.intersection(pair[1].content).is_empty());
            }
            if width >= 14 {
                let selected = geometry
                    .hits
                    .iter()
                    .find(|hit| matches!(hit.target, Target::Project(2)))
                    .unwrap();
                assert!(selected.rect.width <= 30);
                label_cells_in_area(surface, selected.content, "…");
                if width <= 14 {
                    hit_label_cells(surface, selected, "…");
                }
                if width >= 35 {
                    let x = selected.content.x;
                    let y = selected.content.y;
                    assert_eq!(surface[(x, y)].symbol(), "界");
                    assert_eq!(surface[(x + 2, y)].symbol(), "e\u{301}");
                    assert_eq!(surface[(x + 3, y)].symbol(), "界");
                }
            }
            app.geometry = geometry;
            app.mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: plus_content.x,
                row: plus_content.y,
                modifiers: KeyModifiers::NONE,
            });
            finish_tab_create(&mut app, &requests, 2);
        }
    }

    #[test]
    fn pending_project_refresh_does_not_flash_missing_usage_diagnostics() {
        let mut app = animation_app();
        app.queue.usage = Default::default();
        let diagnostic = "provider observation unavailable";
        app.queue.usage.error = Some(diagnostic.into());
        let text = |buffer: &Buffer| {
            (0..24)
                .flat_map(|y| (0..80).map(move |x| buffer[(x, y)].symbol()))
                .collect::<String>()
        };

        app.refresh_pending = true;
        let pending = render_app(&mut app, 80, 24);
        assert!(!text(&pending).contains(diagnostic));

        app.refresh_pending = false;
        super::super::inspector::action(&mut app, super::super::inspector::Action::Status);
        let settled = render_app(&mut app, 80, 24);
        assert!(text(&settled).contains(diagnostic));
    }
    #[test]
    fn new_task_header_uses_context_typography_without_changing_the_action_icon() {
        let mut app = animation_app();
        app.form = Some(Form::new(TaskKind::Standard, None, None, Default::default(), &[]));
        for graphics in [false, true] {
            app.connections.scene.enabled = graphics;
            let buffer = render_app(&mut app, 100, 30);
            if graphics {
                let heading = app.header_scene.menu_labels.iter().find(|label| &*label.text == "New Task").unwrap();
                assert_eq!((heading.scale_percent, heading.compact_heading, heading.color), (168, false, Color::Reset));
                assert!(app.header_scene.icons.iter().any(|icon| icon.heading && icon.kind == super::super::graphics::IconKind::New));
            } else {
                label_cells_in_area(&buffer, buffer.area, "New Task");
            }
        }
    }

    #[test]
    fn project_rename_keeps_the_cursor_tail_visible() {
        let mut app = animation_app();
        let id = uuid::Uuid::from_u128(31);
        app.projects = vec![herdr_trackr::types::Project {
            id,
            name: "Project 1".into(),
            max_parallel_tasks: 1,
            max_agents: 16,
            workspace_binding: Default::default(),
        }];
        app.project_id = Some(id);
        app.project_action = Some(ProjectAction::Rename { id });
        app.project_draft.name = super::super::input::Input::new(
            "LongName-abcdefghijklmnopqrstuvwxyz-abcdefghijklmnopqrstuvwxyz-TAIL",
        );

        let surface = render_app(&mut app, 60, 18);
        label_cells_in_area(&surface, surface.area, "TAIL");
    }

    #[test]
    fn agent_rename_retains_board_and_clips_only_its_popup() {
        for pixel_graphics in [false, true] {
            let mut app = animation_app();
            app.dashboard_view = super::super::DashboardView::Dag;
            app.connections.scene.enabled = pixel_graphics;
            let id = uuid::Uuid::from_u128(901);
            app.managed_agents.push(herdr_trackr::types::ManagedAgent {
                id,
                project_id: app.project_id.unwrap(),
                name: "Retained owner".into(),
                model: "provider/model".into(),
                color: "#89b4fa".into(),
                paused: true,
            });
            let before = render_app(&mut app, 120, 40);
            let dag = app.geometry.dag;
            let headers = app.dag_labels_scene.graph_lane_headers.len();
            let graph_frame = app.connections.scene.graph_frame;
            if pixel_graphics {
                assert!(graph_frame.is_some());
                assert!(headers > 0);
            }
            assert!(!dag.is_empty());
            app.roster.context_action(&super::super::KanbanAgent::Managed(id),
                true, &app.managed_agents, &app.models, &app.work);
            let after = render_app(&mut app, 120, 40);
            let panel = app.geometry.hits.iter()
                .find(|hit| matches!(hit.target, Target::ProjectPopup)).unwrap().rect;
            assert!(panel.x > 0 && panel.y > 0);
            assert_eq!(app.popup_scene.clip, panel);
            assert_eq!(app.geometry.dag, dag);
            assert_eq!(app.dag_labels_scene.graph_lane_headers.len(), headers);
            assert_eq!(app.connections.scene.graph_frame, graph_frame);
            assert_eq!(app.connections.scene.tab_exclusion,
                if pixel_graphics { rounded().inner(panel) } else { panel });
            assert!(!app.popup_scene.native_overlay && app.popup_scene.overlay);
            if pixel_graphics {
                let [title] = &app.popup_scene.menu_labels[..] else { panic!("expected one title") };
                assert_eq!((&*title.text, title.scale_percent, title.compact_heading),
                    ("Rename Agent", 168, false));
                assert_eq!(title.color, Color::Reset);
                assert_eq!(title.rect.intersection(panel), title.rect);
            } else {
                label_cells_in_area(&after, panel, "Rename Agent");
            }
            assert!(app.popup_scene.icons.iter().all(|icon| icon.rect.height == 1));
            for y in 0..40 {
                for x in 0..120 {
                    if !panel.contains((x, y).into()) {
                        assert_eq!(before[(x, y)].symbol(), after[(x, y)].symbol());
                    }
                }
            }
        }
    }

    #[test]
    fn workspace_dialogs_share_compact_headers_and_bordered_hit_geometry() {
        use ratatui::{Terminal, backend::TestBackend};
        for size in [(120, 40), (146, 21), (38, 16), (20, 8)] {
            for pixel_graphics in [false, true] {
                for deleting in [false, true] {
                    let mut app = animation_app();
                    let id = app.project_id.unwrap();
                    app.connections.scene.enabled = pixel_graphics;
                    app.project_action = Some(if deleting {
                        ProjectAction::Delete { id }
                    } else {
                        ProjectAction::Rename { id }
                    });
                    app.project_draft.name = super::super::input::Input::new(
                        "abcdefghijklmnopqrstuvwxyz-TAIL");
                    let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).unwrap();
                    terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                    let panel = app.geometry.hits.iter()
                        .find(|hit| matches!(hit.target, Target::ProjectPopup)).unwrap().rect;
                    assert_eq!(app.popup_scene.clip, panel);
                    let title = if deleting { "Delete Workspace?" } else { "Rename Workspace" };
                    if pixel_graphics && size.1 > 8 {
                        let [label] = &app.popup_scene.menu_labels[..] else { panic!("expected one title") };
                        assert_eq!(&*label.text, title);
                        assert_eq!(label.rect.intersection(rounded().inner(panel)), label.rect);
                    } else {
                        let visible = title.len().min(usize::from(panel.width.saturating_sub(4)));
                        label_cells_in_area(terminal.backend().buffer(), panel, &title[..visible]);
                        assert!(app.popup_scene.menu_labels.is_empty());
                    }
                    assert!(app.popup_scene.icons.iter().all(|icon| icon.rect.intersection(panel) == icon.rect));
                    let buttons = app.geometry.hits.iter().filter(|hit|
                        matches!(hit.target, Target::ProjectRenameSave |
                            Target::ProjectConfirmDelete | Target::ProjectCancel)).collect::<Vec<_>>();
                    assert_eq!(buttons.len(), 2);
                    for hit in buttons {
                        assert_eq!(hit.rect.height, 3);
                        assert_eq!(hit.rect.intersection(panel), hit.rect);
                        assert!(matches!(app.geometry.target(hit.rect.right() - 1, hit.rect.bottom() - 1),
                            Some((Target::ProjectRenameSave | Target::ProjectConfirmDelete | Target::ProjectCancel, _))));
                        if pixel_graphics {
                            assert!(app.popup_scene.buttons.iter().any(|button| button.rect == hit.rect));
                        } else {
                            assert_eq!(terminal.backend().buffer()[(hit.rect.x, hit.rect.y)].symbol(), "╭");
                        }
                    }
                    if !deleting {
                        let hit = app.geometry.hits.iter()
                            .find(|hit| matches!(hit.target, Target::ProjectNameInput { .. })).unwrap();
                        assert_eq!(hit.rect.height, if size.1 <= 8 { 1 } else { 3 });
                        let field = hit.content;
                        assert!(field.contains(terminal.get_cursor_position().unwrap()));
                        if pixel_graphics && hit.rect.height >= MENU_CONTROL_HEIGHT {
                            assert!(app.popup_scene.buttons.iter().any(|b| b.rect == hit.rect));
                        } else {
                            assert_eq!(terminal.backend().buffer()[(hit.rect.x, field.y)].symbol(), "│");
                        }
                        assert_eq!(terminal.backend().buffer()[(hit.rect.x - 6, field.y)].symbol(), "N");
                        let Target::ProjectNameInput { lines, left, .. } = hit.target.clone() else { unreachable!() };
                        app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left),
                            column: field.x + 1, row: field.y, modifiers: KeyModifiers::NONE });
                        assert_eq!(app.project_draft.name.cursor_position(&lines), (0, left + 1));
                    }
                }
            }
        }
    }
}
