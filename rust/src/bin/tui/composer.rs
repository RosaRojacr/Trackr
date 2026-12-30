// Attachment presentation and marker compaction ported from Oh My Pi:
// packages/tui/src/prompt/{composer-attachments,attachment-chips}.ts and
// registered atomic editing in packages/tui/src/components/editor.ts.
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

use super::{input::Input, view};
use herdr_trackr::{task_images::task_image_dimensions, types::TaskImage};
use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Rect},
    style::{Color, Modifier},
    text::Line,
    widgets::{Paragraph, Widget, Wrap},
};

pub const IMAGE_ICON: &str = "🖼";
pub const CARD_WIDTH: u16 = 14;
pub const CARD_HEIGHT: u16 = 6;
pub const CARD_GAP: u16 = 2;

pub fn color(index: usize) -> Color {
    const PALETTE: [Color; 6] = [
        Color::Rgb(255, 179, 102),
        Color::Rgb(125, 207, 255),
        Color::Rgb(189, 147, 249),
        Color::Rgb(105, 220, 158),
        Color::Rgb(255, 141, 188),
        Color::Rgb(240, 223, 120),
    ];
    PALETTE[index % PALETTE.len()]
}

pub fn label(index: usize) -> String {
    format!("{IMAGE_ICON} #{}", index + 1)
}

pub fn marker(index: usize, dimensions: Option<(u32, u32)>) -> String {
    match dimensions {
        Some((width, height)) => format!("[Image #{}, {width}x{height}]", index + 1),
        None => format!("[Image #{}]", index + 1),
    }
}

/// Saved valid markers acquire registered occurrences. Missing legacy references
/// are appended visibly, so merely opening/cancelling a draft never drops bytes.
pub fn reopen(description: &mut Input, images: &[TaskImage]) -> (Vec<Option<(u32, u32)>>, bool) {
    let dimensions = images.iter().map(task_image_dimensions).collect::<Vec<_>>();
    if images.is_empty() {
        return (dimensions, false);
    }
    let text = std::mem::take(&mut description.text);
    let mut input = Input::default();
    let mut referenced = vec![false; images.len()];
    let mut rest = text.as_str();
    while let Some(start) = rest.find("[Image #") {
        input.append_loaded_text(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(']').filter(|end| !rest[..*end].contains('\n'));
        let parsed = end.and_then(|end| {
            let inside = &rest[8..end];
            let number = inside.split_once(',').map_or(inside, |(number, _)| number);
            let index = number.parse::<usize>().ok()?.checked_sub(1)?;
            (index < images.len()
                && !number.starts_with('0')
                && number.bytes().all(|byte| byte.is_ascii_digit()))
            .then_some((end + 1, index))
        });
        if let Some((mut end, index)) = parsed {
            let reference = format!(" attachment://{}", index + 1);
            if rest[end..].starts_with(&reference)
                && !rest[end + reference.len()..]
                    .starts_with(|character: char| character.is_ascii_digit())
            {
                end += reference.len();
            }
            input.insert_atom(index, &label(index), rest[..end].to_owned());
            referenced[index] = true;
            rest = &rest[end..];
        } else {
            input.append_loaded_text("[");
            rest = &rest[1..];
        }
    }
    input.append_loaded_text(rest);
    let appended = referenced.iter().any(|present| !present);
    for (index, present) in referenced.into_iter().enumerate() {
        if !present {
            if !input.text.is_empty() {
                input.append_loaded_text("\n");
            }
            input.insert_atom(index, &label(index), marker(index, dimensions[index]));
        }
    }
    *description = input;
    (dimensions, appended)
}

pub fn remap_expansion(expansion: &str, old: usize, new: usize) -> String {
    if old == new {
        return expansion.to_owned();
    }
    let old_marker = format!("[Image #{}", old + 1);
    let new_marker = format!("[Image #{}", new + 1);
    let mut result = expansion.replacen(&old_marker, &new_marker, 1);
    let old_reference = format!(" attachment://{}", old + 1);
    if result.ends_with(&old_reference) {
        result.truncate(result.len() - old_reference.len());
        result.push_str(&format!(" attachment://{}", new + 1));
    }
    result
}

/// OMP's SIXEL fallback: cursor-addressed raster placements cannot compose inside
/// border rows. Trackr's existing raster path is SIXEL, so retain the icon rather
/// than transmitting a second image that could overwrite the editor.
pub fn draw_cards(buffer: &mut Buffer, rect: Rect, dimensions: &[Option<(u32, u32)>]) {
    let per_row = ((rect.width + CARD_GAP) / (CARD_WIDTH + CARD_GAP)).max(1) as usize;
    for (index, dimensions) in dimensions.iter().enumerate() {
        let x = rect.x + (index % per_row) as u16 * (CARD_WIDTH + CARD_GAP);
        let y = rect.y + (index / per_row) as u16 * (CARD_HEIGHT + 1);
        if x + CARD_WIDTH > rect.right() || y + CARD_HEIGHT > rect.bottom() {
            continue;
        }
        let card = Rect::new(x, y, CARD_WIDTH, CARD_HEIGHT);
        let style = view::normal().fg(color(index));
        view::rounded()
            .border_style(style)
            .title_top(
                Line::styled(
                    format!(" {} ", label(index)),
                    style.add_modifier(Modifier::BOLD),
                )
                .centered(),
            )
            .title_bottom(
                Line::styled(
                    dimensions.map_or_else(String::new, |(width, height)| {
                        format!(" {} ", view::ellipsis(&format!("{width}x{height}"), 10))
                    }),
                    style,
                )
                .centered(),
            )
            .render(card, buffer);
        Paragraph::new(IMAGE_ICON)
            .alignment(Alignment::Center)
            .style(view::normal().fg(view::MUTED))
            .render(Rect::new(x + 1, y + 2, CARD_WIDTH - 2, 1), buffer);
    }
}

pub fn band_height(width: u16, count: usize) -> u16 {
    if count == 0 {
        return 0;
    }
    let per_row = ((width + CARD_GAP) / (CARD_WIDTH + CARD_GAP)).max(1) as usize;
    (count.div_ceil(per_row) as u16) * (CARD_HEIGHT + 1)
}

const REJECT_HINT: &str = "Orchestration does not accept image attachments.";
const POSITIONS_NOTICE: &str = "Existing images were added at the end. Save keeps their positions. Cancel leaves the task unchanged.";

fn text_height(text: &str, width: u16) -> u16 {
    Paragraph::new(text)
        .wrap(Wrap { trim: false })
        .line_count(width.max(1))
        .min(usize::from(u16::MAX)) as u16
}

pub fn description_band_height(
    width: u16,
    count: usize,
    notice: bool,
    accepts_images: bool,
) -> u16 {
    (if accepts_images {
        0
    } else {
        text_height(REJECT_HINT, width)
    })
    .saturating_add(if notice && count > 0 {
        text_height(POSITIONS_NOTICE, width)
    } else {
        0
    })
    .saturating_add(band_height(width, count))
}

pub fn draw_band(
    buffer: &mut Buffer,
    rect: Rect,
    dimensions: &[Option<(u32, u32)>],
    notice: bool,
    accepts_images: bool,
) {
    let notice = notice && !dimensions.is_empty();
    let mut y = rect.y;
    if !accepts_images {
        let hint_rows = text_height(REJECT_HINT, rect.width);
        Paragraph::new(REJECT_HINT)
            .style(view::normal().fg(view::MUTED))
            .wrap(Wrap { trim: false })
            .render(
                Rect::new(rect.x, y, rect.width, hint_rows.min(rect.height)),
                buffer,
            );
        y = y.saturating_add(hint_rows);
    }
    if notice {
        let rows = text_height(POSITIONS_NOTICE, rect.width);
        Paragraph::new(POSITIONS_NOTICE)
            .style(view::normal().fg(view::MUTED))
            .wrap(Wrap { trim: false })
            .render(
                Rect::new(
                    rect.x,
                    y,
                    rect.width,
                    rows.min(rect.bottom().saturating_sub(y)),
                ),
                buffer,
            );
        y = y.saturating_add(rows);
    }
    draw_cards(
        buffer,
        Rect::new(rect.x, y, rect.width, rect.bottom().saturating_sub(y)),
        dimensions,
    );
}

/// Compact only registered references, preserving original attachment order.
pub fn sync(
    input: &mut Input,
    images: &mut Vec<TaskImage>,
    dimensions: &mut Vec<Option<(u32, u32)>>,
) {
    if images.is_empty() {
        return;
    }
    let mut referenced = vec![false; images.len()];
    for atom in input.atoms() {
        if let Some(present) = referenced.get_mut(atom.id) {
            *present = true;
        }
    }
    if referenced.iter().all(|present| *present) {
        return;
    }
    let mut remap = vec![0; images.len()];
    let mut next = 0;
    for (index, present) in referenced.iter().enumerate() {
        if *present {
            remap[index] = next;
            next += 1;
        }
    }
    let mut index = 0;
    images.retain(|_| {
        let keep = referenced[index];
        index += 1;
        keep
    });
    let mut index = 0;
    dimensions.retain(|_| {
        let keep = referenced[index];
        index += 1;
        keep
    });
    input.remap_atoms(|old, expansion| {
        let new = remap[old];
        (new, label(new), remap_expansion(expansion, old, new))
    });
}

/// Import all files before changing the draft. Validate the post-selection batch
/// by moving payloads, restoring originals on failure without copying image bytes.
pub fn import_paths(
    input: &mut Input,
    images: &mut Vec<TaskImage>,
    dimensions: &mut Vec<Option<(u32, u32)>>,
    paths: &[String],
    maximum: usize,
) -> Result<(), String> {
    let imported = herdr_trackr::task_images::import_task_image_paths(paths)
        .map_err(|error| error.to_string())?;
    let imported_dimensions = imported
        .iter()
        .map(task_image_dimensions)
        .collect::<Vec<_>>();
    let mut description = input.clone();
    let original_count = images.len();
    for (offset, dimensions) in imported_dimensions.iter().enumerate() {
        let index = original_count + offset;
        description.insert_atom(index, &label(index), marker(index, *dimensions));
        // OMP inserts a separator after each new image atom, not when reopening it.
        description.insert(" ", usize::MAX, true);
    }
    let mut retained = vec![false; original_count];
    for atom in description.atoms() {
        if let Some(present) = retained.get_mut(atom.id) {
            *present = true;
        }
    }
    let mut remap = vec![0; original_count + imported.len()];
    let mut next = 0;
    for (index, present) in retained.iter().enumerate() {
        if *present {
            remap[index] = next;
            next += 1;
        }
    }
    for mapped in &mut remap[original_count..] {
        *mapped = next;
        next += 1;
    }
    description.remap_atoms(|old, expansion| {
        let new = remap[old];
        (new, label(new), remap_expansion(expansion, old, new))
    });
    if description.expanded_len() > maximum {
        return Err(format!(
            "Images not added. The description would exceed {maximum} characters, including image markers."
        ));
    }
    let mut proposed = Vec::with_capacity(original_count + imported.len());
    let mut removed = Vec::new();
    for (index, image) in std::mem::take(images).into_iter().enumerate() {
        if retained[index] {
            proposed.push(image);
        } else {
            removed.push(image);
        }
    }
    let retained_count = proposed.len();
    proposed.extend(imported);
    if let Err(error) = herdr_trackr::types::validate_task_images(&proposed) {
        proposed.truncate(retained_count);
        let mut kept = proposed.into_iter();
        let mut removed = removed.into_iter();
        *images = retained
            .iter()
            .map(|present| {
                if *present {
                    kept.next().expect("retained image")
                } else {
                    removed.next().expect("removed image")
                }
            })
            .collect();
        return Err(error.to_string());
    }
    *images = proposed;
    let mut index = 0;
    dimensions.retain(|_| {
        let keep = retained[index];
        index += 1;
        keep
    });
    dimensions.extend(imported_dimensions);
    *input = description;
    Ok(())
}
