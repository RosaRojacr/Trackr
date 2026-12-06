//! Geometry for the summary immediately under the Agents and Context title rule.
use crate::tui::{graphics::{Metrics, Scene}, view};
use ratatui::{Frame, layout::{Constraint, Layout, Margin, Rect}, style::{Color, Style}};

const WEIGHTS: [u16; 5] = [357, 466, 228, 228, 217];

pub(super) fn compact(inside: Rect) -> bool { inside.height < 34 }

#[derive(Clone, Copy)]
pub(super) struct Field {
    pub label: Rect,
    pub control: Rect,
    pub edges: [i32; 4],
}

impl Field {
    fn new(area: Rect) -> Self {
        let [label, control, _] = Layout::vertical([
            Constraint::Length(1), Constraint::Min(1), Constraint::Length(1),
        ]).areas(area);
        Self { label, control, edges: [0; 4] }
    }
}

pub(super) struct Band {
    strip: Rect,
    pub body: Rect,
}

impl Band {
    fn with_rows(body: Rect, rows: u16) -> Self {
        let [strip, body] = Layout::vertical([Constraint::Length(rows), Constraint::Min(1)]).areas(body);
        Self { strip, body }
    }

    pub fn new(body: Rect, compact: bool) -> Self {
        Self::with_rows(body, if compact { 3 } else { 5 })
    }

    pub fn divider(&self, f: &mut Frame, scene: &mut Scene) {
        view::menu_divider_at(f, scene, self.strip, (u32::from(self.strip.bottom()) * 2).saturating_sub(1));
    }

    pub fn fields(&self, cell: Option<Metrics>) -> [Field; 5] {
        let strip = self.strip;
        let phone = strip.width < 48;
        let weights = if phone { [11, 9, 5, 5, 5] } else { WEIGHTS };
        let slots: [Rect; 5] = Layout::horizontal(weights.map(Constraint::Fill))
            .spacing(u16::from(strip.width >= 140)).areas(strip);
        let mut fields = std::array::from_fn(|i| Field::new(if phone {
            Rect { width: slots[i].width.saturating_sub(u16::from(i < 4)), ..slots[i] }
        } else { slots[i].inner(Margin::new(1, 0)) }));
        if let Some(cell) = cell.filter(|_| strip.width >= 140) {
            // Measure all five silhouettes on a single pixel ruler before snapping
            // to semantic cells, so rounding does not accumulate between columns.
            let cw = cell.width;
            let normal = cw * 4 + cw / 5;
            let gaps = [cw * 15 / 4, cw * 4 + cw / 3, normal, normal];
            let left_pad = cw + cw / 3;
            let available = i32::from(strip.width) * cw - left_pad - (cw - cw / 3) - gaps.iter().sum::<i32>();
            let total = i64::from(WEIGHTS.iter().sum::<u16>());
            let boundary = |w: u16| ((i64::from(available) * i64::from(w) + total / 2) / total) as i32;
            let mut origin = i32::from(strip.x) * cw + left_pad;
            let mut weight = 0;
            for (i, field) in fields.iter_mut().enumerate() {
                let start = origin + boundary(weight);
                weight += WEIGHTS[i];
                let end = origin + boundary(weight);
                let x = (start / cw) as u16;
                let right = ((end + cw - 1) / cw) as u16;
                for slot in [&mut field.control, &mut field.label] {
                    slot.x = x;
                    slot.width = right - x;
                }
                field.edges = [start - i32::from(x) * cw - cw / 2, 0, end - i32::from(right) * cw + cw / 2, 0];
                origin += gaps.get(i).copied().unwrap_or(0);
            }
        }
        fields
    }

    pub fn policy(body: Rect, compact: bool, short_window: bool, cell: Option<Metrics>, minima: [u16; 3]) -> (Self, [Field; 3]) {
        let band = Self::new(body, compact);
        let [first, second, mut third, _, last] = band.fields(cell);
        third.label.width = last.label.right().saturating_sub(third.label.x);
        third.control.width = third.label.width;
        let fields = [first, second, third];
        if fields.iter().zip(minima).all(|(f, min)| f.label.width >= min) {
            return (band, fields);
        }
        let x = first.label.x;
        let width = last.label.right().saturating_sub(x);
        let gap = second.label.x.saturating_sub(first.label.right());
        // At medium widths the Task column can lend room to the longer policy labels.
        let needed = minima.iter().copied().sum::<u16>() + 2 * gap;
        if width >= needed {
            let extra = width - needed;
            let mut x = x;
            let fields = std::array::from_fn(|i| {
                let w = minima[i] + if i < 2 { extra / 2 } else { extra % 2 };
                let f = Field::new(Rect::new(x, band.strip.y, w, band.strip.height));
                x = x.saturating_add(w).saturating_add(gap);
                f
            });
            return (band, fields);
        }
        // Short windows pair the two numeric controls with their labels. Other
        // narrow windows stack groups. Reserve the last row for the same rule.
        let paired = short_window && width >= 32;
        let height = if compact { 1 } else { view::MENU_CONTROL_HEIGHT };
        let stride = 2 + height;
        let band = Self::with_rows(body, if paired { 5 } else { 3 * stride });
        let available = Rect { height: band.strip.height.saturating_sub(1), ..band.strip };
        let fields = std::array::from_fn(|i| {
            let y = available.y.saturating_add(if paired { i as u16 } else { i as u16 * stride });
            let beside = paired && i < 2;
            let inset = if beside { minima[i] + 1 } else { 0 };
            let label = Rect::new(x, y, if beside { minima[i] } else { width }, 1).intersection(available);
            let control = Rect::new(x.saturating_add(inset), y.saturating_add(u16::from(!beside)), width.saturating_sub(inset), height).intersection(available);
            Field { label, control, edges: [0; 4] }
        });
        (band, fields)
    }
}

pub(super) fn selector(control: Rect) -> [Rect; 3] {
    // Each outline already insets its facing edge; allocate the inter-cell
    // gutters to the value rather than opening a second gap beside each arrow.
    let [left, _, right] = view::editor_selector(control);
    let center = Rect::new(left.right(), control.y, right.x.saturating_sub(left.right()), control.height);
    [left, center, right]
}

pub(super) fn label(f: &mut Frame, scene: &mut Scene, r: Rect, title: &str, suffix: &str) {
    if r.is_empty() { return; }
    let style = Style::default().fg(Color::White).bg(Color::Rgb(17, 16, 21));
    let buf = f.buffer_mut();
    buf.set_style(r, style);
    let (colon, _) = buf.set_stringn(r.x, r.y, title, usize::from(r.width - 1), style);
    buf[(colon, r.y)].set_symbol(":");
    if !suffix.is_empty() && colon + 1 < r.right() {
        buf.set_stringn(colon + 1, r.y, suffix, usize::from(r.right() - colon - 1), style);
    }
    if scene.enabled { scene.extend_clip(r); }
}
