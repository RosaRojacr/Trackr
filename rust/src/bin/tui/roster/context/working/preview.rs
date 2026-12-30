use super::*;

impl Working {
    pub(super) fn scroll_legend(&mut self, down: bool) {
        self.legend_row = if down { self.legend_row.saturating_add(1).min(self.legend_end) }
            else { self.legend_row.saturating_sub(1) };
    }

    pub(super) fn draw_preview(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect,
        runtime: &runtime::Sample, usage: &WindowUsage) {
        let Some(doc) = &self.doc else { return };
        self.chart = area;
        self.legend_end = 0;
        let [heading, bar, legend] = composition_slots(f, scene, area, EDGE);
        // Breakdown rows carry their category; chronological rows have no category headers.
        // Null source text isn't an estimated zero. Explicitly empty Markdown is 0.
        let mut counts = vec![0u64; doc.categories.len()];
        let mut group = 0;
        let mut authored = false;
        for &row in &self.rows {
            match row {
                RowKey::Category(i) => group = i,
                RowKey::Entry(i) => {
                    let entry = &doc.entries[i];
                    if self.chronological {
                        let Some(index) = doc.categories.iter().position(|c| c.id == entry.category_id) else { continue };
                        group = index;
                    }
                    let bytes = self.find_draft_text(entry).filter(|text| !text.is_empty() || entry.markdown.is_some()).map(str::len);
                    if let Some(bytes) = bytes {
                        authored = true;
                        counts[group] += bytes.div_ceil(4) as u64;
                    }
                }
            }
        }
        let sum: u64 = counts.iter().sum();
        if doc.source.is_none() {
            menu_text(f, scene, heading, "Working copy · not live context usage", LILAC, BG);
            if sum == 0 { menu_text(f, scene, bar, "No text to estimate yet", LINE_NUMBER, PAPER); return; }
            let parts = doc.categories.iter().zip(counts).map(|(c,n)| (c.presentation.name.as_str(), c.presentation.color.parse().unwrap_or(LILAC), n));
            let cell = scene.enabled.then(crate::tui::graphics::Metrics::current).flatten();
            self.legend_end = composition::paint_segments(f, scene, bar, legend, cell, sum, parts, &mut self.legend_row);
            return;
        }
        let title = if authored { format!("Draft preview · ~{sum} tokens · your text only") }
            else { "Draft preview · your text only".into() };
        menu_text(f, scene, heading, &title, LILAC, BG);
        let same_source = doc.source.as_ref().is_some_and(|s| runtime.session_id.as_deref() == Some(s.session_id.as_str()) && runtime.attempt == s.attempt);
        let cap = same_source.then(|| usage.capacity()).flatten();
        let unavailable = match (authored, cap) {
            (false, _) => Some("No draft text to estimate yet"),
            (_, None) => Some("Window size unknown · percentages unavailable"),
            (_, Some(n)) if sum > n => Some("The draft estimate exceeds the context window. Percentages aren’t shown."),
            _ => None,
        };
        if let Some(reason) = unavailable {
            menu_text(f, scene, bar, reason, LINE_NUMBER, BG);
            return;
        }
        let cap = cap.unwrap();
        let remaining = cap - sum;
        let reserve = usage.category(10).filter(|&n| n <= cap);
        let reserved = reserve.unwrap_or(0).min(remaining);
        let compact = legend.width < 72;
        let reserve_name = if compact { "Reserve" } else { "Preview reserve" };
        let remainder_name = match (reserve.is_some(), compact) {
            (true, true) => "Free",
            (true, false) => "Preview free",
            (false, _) => "Unmodeled",
        };
        let parts = doc.categories.iter().zip(counts).map(|(c,n)| (c.presentation.name.as_str(), c.presentation.color.parse().unwrap_or(LILAC), n))
            .chain([(reserve_name, group_ink(10), reserved), (remainder_name, group_ink(11), remaining-reserved)]);
        let cell = scene.enabled.then(crate::tui::graphics::Metrics::current).flatten();
        self.legend_end = composition::paint_segments(f, scene, bar, legend, cell, cap, parts, &mut self.legend_row);
    }
}
