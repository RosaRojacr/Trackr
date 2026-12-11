use super::*;
use ratatui::widgets::Wrap;
use std::borrow::Cow;

impl Inspector {
    pub(super) fn selection_source(&self) -> &'static str {
        if self.observation_index() { return owner::IN_FLIGHT; }
        let node = self.rows.get(self.row).copied();
        if let Some(source) = node.and_then(|n| self.owner_tree.source(n)) {
            let stored = node.and_then(|n| self.owner_tree.target(n)).is_some_and(|target|
                matches!(target, owner::Target::Root | owner::Target::Category(_) | owner::Target::Entry(_) | owner::Target::Note(_)));
            let retained = self.runtime.basis == Some("Read-only · last verified")
                && source != owner::IN_FLIGHT && (!stored || self.owner_panel.as_ref().is_some_and(owner::Panel::stored_locked));
            return if retained { "Last verified owner document (not a current sample)" } else { source };
        }
        if self.runtime.basis == Some(UNKNOWN) { return UNKNOWN; }
        if self.runtime.owner_epoch.is_some() {
            let row = self.selected();
            let source = row.and_then(|Row(_, i)| self.entries[i?].local_source());
            let stale = self.runtime.basis == Some("Read-only · last verified");
            if source.is_none() && row.is_some_and(|Row(g,_)| Some(g) == runtime::group("builtin") || Some(g) == runtime::group("custom")) {
                return if stale { "Last verified native tool descriptor (not wire bytes)" }
                    else { "Loaded native tool descriptor (generated representation, not wire bytes)" };
            }
            return match (source.map(|(kind, _)| kind), stale) {
                (Some(LocalSourceKind::CurrentFile), false) => "Current file at sample time (read-only)",
                (Some(LocalSourceKind::CurrentFile), true) => "Last verified file snapshot (not current)",
                (Some(LocalSourceKind::BundledTemplate), false) => "Bundled template reference (not assembled context)",
                (Some(LocalSourceKind::BundledTemplate), true) => "Last verified bundled template reference",
                (None, false) => "Assembled OMP context at sample time",
                (None, true) => "Last verified assembled OMP context (not current)",
            };
        }
        if self.working.has_snapshot() { return "Working copy of historical task snapshot"; }
        match self.runtime.basis {
            Some("OMP runtime sample") => "Assembled OMP context (authorized task sample)",
            Some("Selected task snapshot") => "Historical task snapshot",
            _ if self.task_id.is_some() => "Historical public task snapshot (not live OMP context)",
            _ => UNKNOWN,
        }
    }
    pub(super) fn draw_details(&self, f: &mut Frame, scene: &mut Scene, panel: Rect) {
        let body = details_panel(f, scene, panel);
        let mut y = body.y;
        let head = |f: &mut Frame, y: &mut u16, label: &str| {
            if *y < body.bottom() {
                text(f, Rect::new(body.x, *y, body.width, 1), label, LILAC, BG);
                *y += 1;
            }
        };
        let field = |f: &mut Frame, y: &mut u16, label: &str, value: &str| {
            let key = 12.min(body.width / 2);
            let available = Rect::new(body.x + key, *y, body.width - key, body.bottom().saturating_sub(*y));
            if available.is_empty() { return; }
            text(f, Rect::new(body.x, *y, key, 1), label, LINE_NUMBER, BG);
            let paragraph = Paragraph::new(value).style(view::normal().bg(BG)).wrap(Wrap { trim: false });
            let height = paragraph.line_count(available.width).min(usize::from(available.height)) as u16;
            f.render_widget(paragraph, Rect { height, ..available });
            *y += height.max(1);
        };
        let gap = u16::from(body.height >= 20);
        head(f, &mut y, "Source");
        field(f, &mut y, "Type", self.selection_source());
        if self.page == Page::Live && let Some(owner::Target::Request(_,id)) = self.rows.get(self.row).and_then(|&n| self.owner_tree.target(n))
            && let Some(inputs) = self.owner_panel.as_ref().and_then(owner::Panel::request_inputs)
            && let Some(row) = inputs.row(id) {
            field(f,&mut y,"Kind",owner::kind_label(row.kind));
            field(f,&mut y,"Effect",row.effect.label());
            if let Some(media) = &row.media { field(f,&mut y,"Media",&media.mime); }
            if let Some(reason) = &row.reason { field(f,&mut y,"Reason",reason); }
            if let Some(receipt) = &inputs.receipt {
                field(f,&mut y,"Request",&receipt.id);
                for binding in receipt.bindings.iter().filter(|b| b.row == *id) { field(f,&mut y,"Wire path",&binding.location()); }
            } else { field(f,&mut y,"Request","Preview · not a sent-request receipt"); }
            return;
        }
        // Metadata has the complete session, attempt and task IDs. Use the scoped
        // task title for readable provenance without pushing statistics out of view.
        if self.task_id.is_some() {
            let width = body.width.saturating_sub(12.min(body.width / 2));
            field(f, &mut y, "Task", &view::ellipsis(&self.task, usize::from(width)));
        }
        y = y.saturating_add(gap);
        head(f, &mut y, "Statistics");
        let (tokens, pct) = self.selected_amounts();
        let amount = |value: Cow<'static, str>| if value == "—" { Cow::Borrowed(UNKNOWN) } else { value };
        let (count, sum, peak) = self.items().fold((0usize, Some(0usize), Some(0usize)), |(n, sum, peak), e| {
            (n + 1, sum.zip(e.estimate).and_then(|(a,b)| a.checked_add(b)), peak.zip(e.estimate).map(|(a,b)| a.max(b)))
        });
        let reported = (self.task_id.is_some() || self.runtime.owner_epoch.is_some()) && self.runtime.basis != Some(UNKNOWN);
        let estimate = |n: Option<usize>| match (count, n) {
            (0, _) if reported => Cow::Borrowed("N/A"),
            (0, _) | (_, None) => Cow::Borrowed(UNKNOWN),
            (_, Some(n)) => Cow::Owned(format!("~{n}")),
        };
        field(f, &mut y, "Tokens", &amount(tokens));
        let shown = if reported { Cow::Owned(count.to_string()) } else { Cow::Borrowed(UNKNOWN) };
        field(f, &mut y, "Shown items", &shown);
        field(f, &mut y, "Average", &estimate(sum.and_then(|n| n.checked_div(count))));
        field(f, &mut y, "Largest", &estimate(peak));
        y = y.saturating_add(gap);
        head(f, &mut y, "Context properties");
        field(f, &mut y, "% capacity", &amount(pct));
        let property = if self.selected().is_some_and(|Row(g, _)| matches!(self.grouping.id(g), "reserve" | "free")) { "N/A" } else { UNKNOWN };
        field(f, &mut y, "Pinned", property);
        field(f, &mut y, "Compactable", property);
    }
}
