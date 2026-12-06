use super::*;

/// Entry estimates are not a partition of model occupancy. Capacity and
/// occupied/reserved/free space come only from the disclosed window metrics.
#[derive(Default)]
pub(super) struct WindowUsage {
    pub(super) reported: Option<herdr_trackr::inspection::ContextWindow>,
}

impl WindowUsage {
    pub(super) fn capacity(&self) -> Option<u64> {
        self.reported.as_ref()?.capacity.filter(|&n| n != 0)
    }
    pub(super) fn category(&self, g: usize) -> Option<u64> {
        let w = self.reported.as_ref()?;
        match g { 10 => w.reserve, 11 => w.free, _ => None }
    }
    pub(super) fn used(&self) -> Option<u64> {
        self.reported.as_ref()?.used
    }
    pub(super) fn percent(&self, n: usize) -> Option<String> {
        Some(percentage(n as u64, self.capacity()?))
    }
    pub(super) fn category_percent(&self, group: usize) -> Option<String> {
        Some(percentage(self.category(group)?, self.capacity()?))
    }
}

fn percentage(value: u64, total: u64) -> String {
    let tenths = (u128::from(value) * 1000 + u128::from(total) / 2) / u128::from(total);
    if tenths == 0 && value > 0 { "<0.1%".into() }
    else if tenths % 10 == 0 { format!("{}%", tenths / 10) }
    else { format!("{}.{:01}%", tenths / 10, tenths % 10) }
}

const PALETTE: [Color; GROUPS.len()] = [
    Color::Rgb(154,117,196), Color::Rgb(115,146,205), Color::Rgb(142,163,192),
    Color::Rgb(128,146,167), Color::Rgb(173,135,185), Color::Rgb(41,146,166),
    Color::Rgb(121,72,202), Color::Rgb(151,133,174), Color::Rgb(181,114,169),
    Color::Rgb(165,62,125), Color::Rgb(147,158,104), Color::Rgb(84,83,98),
    Color::Rgb(128,146,167), Color::Rgb(142,163,192),
];
pub(super) fn group_ink(g: usize) -> Color { PALETTE[g] }

/// Measure both ends against the complete capacity. Fractions survive down to one physical pixel.
fn boundary(value: u64, total: u64, width: u32) -> u32 {
    ((u128::from(value) * u128::from(width)) / u128::from(total)) as u32
}

#[derive(Default)]
pub(super) struct CapturedText {
    counts: Vec<u64>,
    total: u64,
}

impl CapturedText {
    pub(super) fn add_bytes(&mut self, group: usize, bytes: usize) {
        if group >= self.counts.len() { self.counts.resize(group + 1, 0); }
        let estimate = bytes.div_ceil(4) as u64;
        self.counts[group] += estimate;
        self.total += estimate;
    }
    pub(super) fn from_entries(entries: &[Entry]) -> Self {
        let mut text = Self { counts: vec![0; GROUPS.len()], total: 0 };
        for e in entries.iter().filter(|e| e.available) {
            // Measure only disclosed bytes, not the estimated size of a withheld
            // or truncated original. This partition never describes model occupancy.
            text.add_bytes(e.group, e.text.len());
        }
        text
    }
}

impl Inspector {
    fn captured_only(&self) -> bool {
        self.captured.total != 0 && (self.usage.capacity().is_none() ||
            self.usage.reported.as_ref().is_some_and(|w| w.used.is_none() && w.free.is_none() && w.reserve.is_none()))
    }

    pub(super) fn draw_composition_panel(&mut self, f: &mut Frame, scene: &mut Scene, heading: Rect,
        bar: Rect, legend: Rect, cell: Option<crate::tui::graphics::Metrics>) {
        let title = if self.captured_only() {
            let total = self.captured.total;
            let kind = if self.grouping.local() { "Working text" } else { "Captured text" };
            let full = format!("{kind} composition · {total} estimated tokens · Window utilization unavailable");
            if full.chars().count() <= usize::from(heading.width) { full }
            else {
                format!("{kind} · ~{total} tokens · window unknown")
            }
        } else if let Some(threshold) = self.usage.reported.as_ref().and_then(|w| w.threshold) {
            format!("Context Composition · model window · compaction threshold {threshold}")
        } else { "Context Composition · model window".into() };
        menu_text(f, scene, heading, &title, LILAC, BG);
        self.draw_composition(f, scene, bar, legend, cell);
    }

    pub(super) fn draw_composition(&mut self, f: &mut Frame, scene: &mut Scene, bar: Rect, legend: Rect, cell: Option<crate::tui::graphics::Metrics>) {
        let inset = u16::from(bar.width >= 12);
        let bar = bar.inner(Margin::new(inset, 0));
        let legend = legend.inner(Margin::new(inset, 0));
        self.legend_max = 0;
        if let Some(w) = &self.usage.reported && let Some(cap) = self.usage.capacity() {
            let known = w.used.unwrap_or(0).checked_add(w.reserve.unwrap_or(0))
                .and_then(|n| n.checked_add(w.free.unwrap_or(0)));
            if let Some(known) = known.filter(|&n| n <= cap) && (w.used.is_some() || w.free.is_some() || w.reserve.is_some()) {
                let compact = legend.width < 72;
                let parts = [
                    (if compact { "Used (est.)" } else { "Occupied (aggregate estimate)" }, group_ink(0), w.used.unwrap_or(0)),
                    (if compact { "Reserve" } else { GROUPS[10].1 }, group_ink(10), w.reserve.unwrap_or(0)),
                    (if compact { "Free" } else { GROUPS[11].1 }, group_ink(11), w.free.unwrap_or(0)),
                    ("Unreported", RAIL, cap-known),
                ];
                self.legend_max = paint_segments(f, scene, bar, legend, cell, cap, parts.into_iter(), &mut self.legend_scroll);
                return;
            }
        }
        if self.captured_only() {
            let parts = self.captured.counts.iter().copied().enumerate().map(|(g,n)| (self.grouping.label(g), self.grouping.ink(g), n));
            self.legend_max = paint_segments(f, scene, bar, legend, cell, self.captured.total, parts, &mut self.legend_scroll);
            return;
        }
        self.legend_scroll = 0;
        let w = self.usage.reported.as_ref();
        let msg = match (w.and_then(|w| w.used), self.usage.capacity()) {
            (Some(n), Some(cap)) => format!("Aggregate only: ~{n} / {cap} tokens · {}", percentage(n, cap)),
            (Some(n), None) => format!("Aggregate only: ~{n} tokens · capacity unavailable"),
            _ => "Window usage unavailable".into(),
        };
        menu_text(f, scene, bar, &msg, LINE_NUMBER, PAPER);
        text(f, legend, "No complete window partition reported", LINE_NUMBER, BG);
    }
}

pub(super) fn paint_segments<'a>(f: &mut Frame, scene: &mut Scene, bar: Rect, legend: Rect,
    cell: Option<crate::tui::graphics::Metrics>, capacity: u64, parts: impl Iterator<Item=(&'a str, Color, u64)>,
    scroll: &mut u16) -> u16 {
        if bar.is_empty() || capacity == 0 { return 0; }
        // Legend wraps independently from the bar; a short terminal can scroll the summary.
        let mut keys = Vec::new();
        let (mut lx, mut ly) = (0u16, 0u16);
        let mut start = 0;
        // Work in pixels when available, cells otherwise. Quantize the native
        // label only after centering it between the true segment boundaries.
        let cw = cell.map_or(1, |m| m.width as u32);
        let width = u32::from(bar.width) * cw;
        for (name, ink, n) in parts.filter(|(_, _, n)| *n != 0) {
            let end = start + n;
            let pct = percentage(n, capacity);
            let a = boundary(start, capacity, width);
            let b = boundary(end, capacity, width);
            let x = (a / cw) as u16;
            let right = (b / cw) as u16;
            let rect = Rect::new(bar.x+x, bar.y, right-x, 1);
            let len = pct.len() as u16;
            let label = if b - a >= u32::from(len + 2) * cw {
                let left = a + (b - a - u32::from(len) * cw + cw) / 2;
                Rect::new(bar.x + (left / cw) as u16, bar.y, len, 1)
            } else { Rect::default() };
            if cell.is_some() {
                if a < b {
                    let anchor = Rect::new(rect.x, rect.y, rect.width.max(1), rect.height);
                    // Cancel the compact button's one-pixel inset on all edges.
                    scene.buttons.push(HeaderButton { rect: anchor, label, center_contents: false,
                        pixel_edges: [(a - u32::from(x)*cw) as i32 - 1, -1,
                            b as i32 - i32::from(x + anchor.width)*cw as i32 + 1, 1],
                        background: ink, border: ink, rounded_left: a == 0, rounded_right: b == width });
                }
            } else { f.render_widget(Block::default().style(Style::default().bg(ink)), rect); }
            if !label.is_empty() {
                let fg = match ink { Color::Rgb(r,g,b) if 3*u32::from(r)+6*u32::from(g)+u32::from(b)>1280 => BG, _ => Color::White };
                menu_text(f, scene, label, &pct, fg, ink);
            }
            let columns = usize::from(legend.width).saturating_sub(3+pct.len());
            let label = format!("{} {pct}", view::ellipsis(name, columns));
            let w = (unicode_width::UnicodeWidthStr::width(label.as_str()) as u16+2).min(legend.width);
            if lx > 0 && lx.saturating_add(w) > legend.width { lx=0; ly+=1; }
            keys.push((lx,ly,w,ink,label));
            lx=lx.saturating_add(w+2);
            start=end;
        }
        let max = (ly+1).saturating_sub(legend.height);
        *scroll = (*scroll).min(max);
        for (x,y,w,ink,label) in keys {
            if y < *scroll || y-*scroll >= legend.height || w < 2 { continue; }
            let r=Rect::new(legend.x+x,legend.y+y-*scroll,w,1);
            let swatch=Rect{width:1,..r};
            if scene.enabled { scene.icons.push(Icon{rect:swatch,kind:IconKind::ColorSwatch,heading:false,color:ink,background:BG,gradient:None}); }
            else {text(f,swatch,"■",ink,BG);}
            text(f,Rect::new(r.x+2,r.y,r.width-2,1),&label,FG,BG);
        }
        max
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tall_panel_returns_a_row_to_the_reader_and_centers_native_percentages() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut inspector = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "fixture".into());
        inspector.captured.add_bytes(0, 17 * 4);
        inspector.captured.add_bytes(1, 83 * 4);
        let mut terminal = Terminal::new(TestBackend::new(44, 40)).unwrap();
        let mut scene = Scene::default();
        scene.enabled = true;
        terminal.draw(|f| {
            let [summary, reader, _] = inspector_panes(f.area());
            assert_eq!((summary.height, reader.y), (7, 7));
            let [heading, bar, legend] = composition_slots(f, &mut scene, summary, EDGE);
            assert_eq!((heading.y, bar.y, bar.height, legend.y, legend.height), (1, 3, 1, 5, 1));
            inspector.draw_composition(f, &mut scene, bar, legend, Some(crate::tui::graphics::Metrics { width: 10, height: 20 }));
        }).unwrap();
        let buf = terminal.backend().buffer();
        // Forty cells of bar: the first boundary is at 6.8 cells, not 6.
        for (group, x, pct) in [(0, 4, "17%"), (1, 24, "83%")] {
            let segment = scene.buttons.iter().find(|b| b.background == group_ink(group)).unwrap();
            assert_eq!(segment.label, Rect::new(x, 3, 3, 1));
            assert_eq!(segment.rect.height, 1);
            assert_eq!((x..x+3).map(|col| buf[(col, 3)].symbol()).collect::<String>(), pct);
        }
    }

    #[test]
    fn captured_text_counts_only_the_disclosed_prefix_not_the_original_estimate() {
        let entry = |available, group, raw: &str| Entry {
            available, group, text: raw.into(), label: "fixture".into(), tool: None,
            formatted: None, estimate: Some(1000), truncated: true, timestamp_ms: None,
        };
        let text = CapturedText::from_entries(&[entry(true, 5, "abcdef"), entry(true, 6, "界"),
            entry(false, 9, "not disclosed")]);
        assert_eq!((text.total, text.counts[5], text.counts[6], text.counts[9]), (3, 2, 1, 0));
    }

    #[test]
    fn reported_window_keeps_free_and_reserved_out_of_occupied_share() {
        let window = WindowUsage { reported: Some(herdr_trackr::inspection::ContextWindow {
            capacity: Some(100), used: Some(40), reserve: Some(10), free: Some(50), threshold: None, headroom: None,
        }) };
        assert_eq!((window.used(),window.capacity()),(Some(40),Some(100)));
        assert_eq!(window.category_percent(5), None);
        assert_eq!(window.category_percent(10).as_deref(), Some("10%"));
        assert_eq!(window.percent(1).as_deref(), Some("1%"));
        assert_eq!(boundary(1,100,700),7);
        assert_eq!(boundary(40,100,700),280);
        assert_eq!(WindowUsage::default().percent(40),None);
    }

    #[test]
    fn painted_segments_and_legend_use_the_same_full_window() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut view = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "fixture".into());
        view.usage.reported = Some(herdr_trackr::inspection::ContextWindow {
            capacity: Some(100), used: Some(40), reserve: Some(10), free: Some(50), threshold: None, headroom: None,
        });
        let mut terminal = Terminal::new(TestBackend::new(102, 5)).unwrap();
        terminal.draw(|f| view.draw_composition(f, &mut Scene::default(),
            Rect::new(0, 0, 102, 1), Rect::new(0, 1, 102, 4), None)).unwrap();
        let buf = terminal.backend().buffer();
        for (x, group) in [(1, 0), (2, 0), (40, 0), (41, 10), (50, 10), (51, 11), (100, 11)] {
            assert_eq!(buf[(x, 0)].bg, group_ink(group));
        }
        let legend: String = (1..5).flat_map(|y| (0..102).map(move |x| buf[(x,y)].symbol())).collect();
        assert!(legend.contains("aggregate estimate) 40%") && legend.contains("Free Space 50%"));
    }

    #[test]
    fn compact_report_keeps_free_space_labeled_on_one_legend_row() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut inspector = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "fixture".into());
        inspector.usage.reported = Some(herdr_trackr::inspection::ContextWindow {
            capacity: Some(32_000), used: Some(8_068), headroom: Some(7_548),
            reserve: Some(16_384), free: Some(7_548), threshold: Some(15_616),
        });
        let mut terminal = Terminal::new(TestBackend::new(54, 2)).unwrap();
        terminal.draw(|f| inspector.draw_composition(f, &mut Scene::default(),
            Rect::new(0, 0, 54, 1), Rect::new(0, 1, 54, 1), None)).unwrap();
        let b = terminal.backend().buffer();
        let legend: String = (0..54).map(|x| b[(x, 1)].symbol()).collect();
        for label in ["Used (est.) 25.2%", "Reserve 51.2%", "Free 23.6%"] {
            assert!(legend.contains(label), "{legend}");
        }
    }

    #[test]
    fn partial_report_does_not_turn_unknown_space_into_free_or_disclosed_rows_into_occupancy() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut inspector = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "fixture".into());
        inspector.usage.reported = Some(herdr_trackr::inspection::ContextWindow {
            capacity: Some(400), used: Some(100), headroom: None, reserve: None, free: None, threshold: None,
        });
        inspector.runtime.estimates[5] = Some(100); // Visible text coincidentally matches aggregate.
        let mut terminal = Terminal::new(TestBackend::new(82, 4)).unwrap();
        terminal.draw(|f| inspector.draw_composition(f, &mut Scene::default(),
            Rect::new(0, 0, 82, 1), Rect::new(0, 1, 82, 3), None)).unwrap();
        let b = terminal.backend().buffer();
        assert_eq!(b[(20, 0)].bg, group_ink(0));
        assert_eq!(b[(21, 0)].bg, RAIL);
        let legend: String = (1..4).flat_map(|y| (0..82).map(move |x| b[(x,y)].symbol())).collect();
        assert!(legend.contains("aggregate estimate) 25%") && legend.contains("Unreported 75%"));
        assert!(!legend.contains("User Messages") && !legend.contains("Free Space"));
    }
}
