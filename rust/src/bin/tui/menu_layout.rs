use ratatui::layout::Rect;

use super::{menu, view};

pub(super) const POLICY_CONTROL_OFFSET: u16 = 1 + menu::LABEL_CONTROL_BLANK_ROWS;

/// Half-row measurements retain the graphic divider's sub-cell position.
/// Label top through selector border bottom, not just the box, is centered.
#[derive(Clone, Copy, Debug)]
pub(super) struct BandGeometry {
    pub(super) upper_rule: u32,
    pub(super) label_top: u32,
    pub(super) group_bottom: u32,
    pub(super) lower_rule: u32,
    pub(super) clearance: u32,
    pub(super) headings_top: u16,
}

pub(super) fn band_geometry(upper_rule: u32, group_half_rows: u32) -> BandGeometry {
    let label_top = (upper_rule + view::MENU_DIVIDER_GAP_HALF_ROWS).div_ceil(2) * 2;
    let clearance = label_top.saturating_sub(upper_rule);
    let group_bottom = label_top + group_half_rows;
    // Keep both rules at row centers. Equal divider parity makes the actual
    // normal-font ink inset cancel when reusing this clearance for headings.
    // The group midpoint may round by at most half a half-row.
    let divider_clearance = 2 * (u32::from(menu::CONTROL_DIVIDER_BLANK_ROWS) + 1);
    let lower_rule = (group_bottom + divider_clearance) | 1;
    BandGeometry {
        upper_rule,
        label_top,
        group_bottom,
        lower_rule,
        clearance,
        headings_top: ((lower_rule + clearance).div_ceil(2)).min(u32::from(u16::MAX)) as u16,
    }
}

/// Removes the shared logical blank rows immediately following a divider.
pub(super) fn after_divider(raw_body: Rect) -> Rect {
    let blank_rows = menu::DIVIDER_LABEL_BLANK_ROWS.min(raw_body.height);
    Rect::new(
        raw_body.x,
        raw_body.y.saturating_add(blank_rows),
        raw_body.width,
        raw_body.height.saturating_sub(blank_rows),
    )
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TableLayout {
    pub(super) headings: Rect,
    pub(super) divider: Rect,
    pub(super) rows: Rect,
}

/// Allocates a heading band, its following divider row, and the data rows.
pub(super) fn table_layout(raw_body: Rect, heading_rows: u16) -> TableLayout {
    let heading_height = heading_rows.min(raw_body.height);
    let after_heading_y = raw_body.y.saturating_add(heading_height);
    let after_heading_height = raw_body.height.saturating_sub(heading_height);
    let divider_height = u16::from(after_heading_height > 0);
    let rows_y = after_heading_y.saturating_add(divider_height);
    TableLayout {
        headings: Rect::new(raw_body.x, raw_body.y, raw_body.width, heading_height),
        divider: Rect::new(raw_body.x, after_heading_y, raw_body.width, divider_height),
        rows: Rect::new(
            raw_body.x,
            rows_y,
            raw_body.width,
            after_heading_height.saturating_sub(divider_height),
        ),
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ActionBarLayout {
    pub(super) body: Rect,
    pub(super) feedback: Rect,
    pub(super) divider: Rect,
    pub(super) actions: Rect,
    pub(super) hints: Rect,
    pub(super) compact: bool,
}

/// Allocates body, feedback, divider, actions, and measured shortcut rows.
/// Prioritizes actions and feedback, then the requested body before optional hints.
pub(super) fn action_bar(
    inner: Rect,
    feedback_rows: u16,
    hint_rows: u16,
    minimum_body_rows: u16,
) -> ActionBarLayout {
    let action_height = if inner.height < 24 {
        1
    } else {
        view::MENU_CONTROL_HEIGHT
    };
    allocate_action_bar(
        inner,
        feedback_rows,
        hint_rows,
        minimum_body_rows,
        action_height,
    )
}

/// Allocates a keyboard-only footer without reserving an action row.
pub(super) fn shortcut_bar(
    inner: Rect,
    feedback_rows: u16,
    hint_rows: u16,
    minimum_body_rows: u16,
) -> ActionBarLayout {
    allocate_action_bar(inner, feedback_rows, hint_rows, minimum_body_rows, 0)
}

fn allocate_action_bar(
    inner: Rect,
    feedback_rows: u16,
    hint_rows: u16,
    minimum_body_rows: u16,
    action_height: u16,
) -> ActionBarLayout {
    let compact = inner.height < 24;
    let action_height = action_height.min(inner.height);
    let feedback_height = feedback_rows.min(inner.height.saturating_sub(action_height));
    let remaining = inner
        .height
        .saturating_sub(action_height)
        .saturating_sub(feedback_height);
    let body_floor = minimum_body_rows.min(remaining);
    let divider_and_gap = menu::FOOTER_ACTION_BLANK_ROWS.saturating_add(1);
    let has_divider = remaining.saturating_sub(body_floor) >= divider_and_gap;
    let divider_rows = if has_divider { divider_and_gap } else { 0 };
    let hint_height = hint_rows.min(
        remaining
            .saturating_sub(body_floor)
            .saturating_sub(divider_rows),
    );
    let hints_y = inner.bottom().saturating_sub(hint_height);
    let actions_y = hints_y
        .saturating_sub(menu::ACTION_SHORTCUT_BLANK_ROWS)
        .saturating_sub(action_height);
    let actions = Rect::new(inner.x, actions_y, inner.width, action_height);
    let divider_y = if has_divider {
        actions_y.saturating_sub(divider_and_gap)
    } else {
        actions_y.saturating_sub(divider_and_gap).max(inner.y)
    };
    let divider = Rect::new(inner.x, divider_y, inner.width, u16::from(has_divider));
    let feedback_bottom = if has_divider { divider_y } else { actions_y };
    let feedback_y = feedback_bottom.saturating_sub(feedback_height);
    ActionBarLayout {
        body: Rect::new(
            inner.x,
            inner.y,
            inner.width,
            feedback_y.saturating_sub(inner.y),
        ),
        feedback: Rect::new(inner.x, feedback_y, inner.width, feedback_height),
        divider,
        actions,
        hints: Rect::new(inner.x, hints_y, inner.width, hint_height),
        compact,
    }
}
