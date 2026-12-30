//! Selection and disclosure use tree nodes rather than visible row indices.
use super::*;
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Node {
    Category(usize),
    Tool(usize, usize),
    Entry(usize),
}

impl Node {
    fn group(self, entries: &[Entry]) -> usize {
        match self {
            Self::Category(g) | Self::Tool(g, _) => g,
            Self::Entry(i) => entries[i].group,
        }
    }

    fn parent(self, entries: &[Entry], grouping: &grouping::Grouping) -> Option<Self> {
        match self {
            Self::Category(g) => grouping.parent(g).map(Self::Category),
            Self::Tool(g, _) => Some(Self::Category(g)),
            Self::Entry(i) => {
                let e = &entries[i];
                Some(e.tool.map_or(Self::Category(e.group), |name| Self::Tool(e.group, name)))
            }
        }
    }

    pub(super) fn contains(self, i: usize, e: &Entry, grouping: &grouping::Grouping) -> bool {
        match self {
            // Local sources are separate leaves. Category text, exports and token estimates
            // still describe only the assembled projection, not source files or references.
            Self::Category(g) => e.local_source().is_none() && grouping.ancestors(e.group).any(|ancestor| ancestor == g),
            Self::Tool(g, name) => e.local_source().is_none() && g == e.group && Some(name) == e.tool,
            Self::Entry(n) => n == i,
        }
    }

    fn label(self, inspector: &Inspector) -> &str {
        match self {
            Self::Category(g) => inspector.grouping.label(g),
            Self::Tool(_, index) => &inspector.tools[index],
            Self::Entry(i) => &inspector.entries[i].label,
        }
    }
}

// Rebuild these alongside the disclosure index. Scroll, hover and focus changes
// never change membership, so they need neither a transcript scan nor its bytes.
#[derive(Clone, Copy, Default)]
pub(super) struct Stats {
    pub(super) count: usize,
    first: usize,
    measured: usize,
    sum: u128,
    peak: usize,
    incomplete: bool,
}

impl Stats {
    fn add(&mut self, index: usize, entry: &Entry) {
        if self.count == 0 { self.first = index; }
        self.count += 1;
        self.incomplete |= !entry.available || entry.truncated;
        if let Some(tokens) = entry.estimate {
            self.measured += 1;
            self.sum += tokens as u128;
            self.peak = self.peak.max(tokens);
        }
    }

    fn subtotal(self) -> Option<usize> {
        if self.measured == 0 { return None; }
        self.sum.try_into().ok()
    }

    pub(super) fn average(self) -> Option<usize> {
        if self.measured != self.count { return None; }
        self.subtotal()?.checked_div(self.count)
    }

    pub(super) fn largest(self) -> Option<usize> {
        (self.measured == self.count && self.count != 0).then_some(self.peak)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Branch {
    stats: Stats,
    // First row outside this subtree, even when the subtree is collapsed.
    end: usize,
}

#[derive(Clone, Copy, Default)]
pub(super) struct CategoryRow {
    pub(super) visible: bool,
    branch: bool,
    subtree: Branch,
}

impl Inspector {
    fn selected_node(&self) -> Option<Node> {
        self.rows.get(self.row).copied()
    }

    pub(super) fn selected(&self) -> Option<Row> {
        let node = self.selected_node()?;
        Some(Row(node.group(&self.entries), if let Node::Entry(i) = node { Some(i) } else { None }))
    }

    pub(super) fn indexed_items(&self, node: Node) -> impl Iterator<Item = (usize, &Entry)> {
        // A leaf is already indexed. Do not rescan the entire transcript for
        // each visible chronological row or each repaint of a selected entry.
        let (start, entries) = match node {
            Node::Entry(i) => (i, &self.entries[i..=i]),
            _ => (0, self.entries.as_slice()),
        };
        entries.iter().enumerate().filter_map(move |(i, e)| {
            let index = start + i;
            node.contains(index, e, &self.grouping).then_some((index, e))
        })
    }

    pub(super) fn items(&self) -> impl Iterator<Item = &Entry> {
        self.selected_node().into_iter().flat_map(|node| self.indexed_items(node)).map(|(_, e)| e)
    }

    fn stats(&self, node: Node) -> Stats {
        let branch = match node {
            Node::Category(g) => self.category_rows.get(g).map(|row| &row.subtree),
            Node::Tool(g, tool) => self.tool_rows.get(&(g, tool)),
            Node::Entry(_) => None,
        };
        if let Some(branch) = branch { return branch.stats; }
        let mut stats = Stats::default();
        for (i, e) in self.indexed_items(node) { stats.add(i, e); }
        stats
    }

    pub(super) fn selected_stats(&self) -> Stats {
        self.selected_node().map_or_else(Stats::default, |node| self.stats(node))
    }

    pub(super) fn sole_entry(&self, node: Node) -> Option<usize> {
        let stats = self.stats(node);
        (stats.count == 1).then_some(stats.first)
    }

    pub(super) fn selection_projectable(&self) -> bool {
        let stats = self.selected_stats();
        stats.count > 0 && !stats.incomplete
    }

    #[cfg(test)]
    pub(super) fn selection_label(&self) -> &str {
        self.selected_node().map_or("", |node| node.label(self))
    }

    pub(super) fn selection_path(&self) -> String {
        let Some(node) = self.selected_node() else { return String::new() };
        let mut category = String::new();
        self.grouping.path(node.group(&self.entries), &mut category);
        if let Some(i) = self.sole_entry(node) && self.entries[i].group == node.group(&self.entries) {
            let e = &self.entries[i];
            return match e.tool {
                Some(tool) => format!("{category} / {} / {}", self.tools[tool], e.label),
                None => format!("{category} / {}", e.label),
            };
        }
        match node {
            Node::Tool(_, index) => format!("{category} / {}", self.tools[index]),
            _ => category,
        }
    }

    pub(super) fn rebuild(&mut self) {
        let selected = self.selected_node();
        let cursor = self.focus_row.and_then(|i| self.rows.get(i).copied());
        self.rebuild_at(selected, cursor);
    }

    pub(super) fn rebuild_at(&mut self, selected: Option<Node>, cursor: Option<Node>) {
        self.rows.clear();
        self.category_rows.clear();
        self.category_rows.resize(self.expanded.len(), CategoryRow::default());
        self.tool_rows.clear();
        let mut children = std::collections::HashMap::new();
        if self.chronological {
            // Future inputs are not journal events. Pin them separately above
            // the unchanged chronological projection, in producer order.
            self.rows.extend(self.owner_tree.timeline_inputs.iter().copied().map(Node::Entry));
        }
        for (i, entry) in self.entries.iter().enumerate() {
            let category = &mut self.category_rows[entry.group];
            category.visible = true;
            category.branch = true;
            if self.chronological {
                if !self.owner_tree.is_private(Some(Node::Entry(i))) { self.rows.push(Node::Entry(i)); }
                continue;
            }
            // Match Node::contains: a reference file is selectable on its own
            // but is not part of a category's text, estimate or coverage.
            if entry.local_source().is_none() {
                for g in self.grouping.ancestors(entry.group) {
                    self.category_rows[g].subtree.stats.add(i, entry);
                }
            }
            if self.expanded[entry.group] && let Some(tool) = entry.tool {
                let branch = (entry.group, tool);
                let row = self.tool_rows.entry(branch).or_default();
                if entry.local_source().is_none() { row.stats.add(i, entry); }
                let indices = children.entry(branch).or_insert_with(|| {
                    (!self.collapsed_tools.contains(&branch)).then(Vec::new)
                });
                if let Some(indices) = indices { indices.push(i); }
            }
        }
        // Keep evidence independent of disclosure arrows and chronological order:
        // Find must see collapsed custom children, not every category definition.
        for g in 0..self.category_rows.len() {
            self.category_rows[g].visible |= if self.grouping.local() || g >= GROUPS.len() { self.grouping.user_created(g) }
                else { self.history_replies && g == 6 || self.runtime.live_categories[g]
                    || self.usage.category(g).or(self.runtime.estimates[g]).is_some_and(|n| n > 0) };
            if self.category_rows[g].visible {
                for parent in self.grouping.ancestors(g).skip(1) {
                    self.category_rows[parent].visible = true;
                    self.category_rows[parent].branch = true;
                }
            }
        }
        if !self.chronological {
            for g in 0..self.category_rows.len() {
                if self.category_rows[g].visible && self.grouping.parent(g).is_none() { self.append_branch(g, &mut children); }
            }
        }
        // Collapsing an ancestor selects that ancestor; opening an unrelated branch
        // never changes the selection or the document's independent scroll position.
        let mut candidate = selected;
        self.row = loop {
            let Some(node) = candidate else { break 0 };
            if let Some(i) = self.rows.iter().position(|&r| r == node) { break i; }
            if self.chronological {
                break self.rows.iter().position(|r| matches!(*r, Node::Entry(i) if node.contains(i, &self.entries[i], &self.grouping))).unwrap_or(0);
            }
            candidate = node.parent(&self.entries, &self.grouping);
        };
        self.focus_row = cursor.and_then(|node| self.rows.iter().position(|&r| r == node));
        if self.focus == 15 && self.focus_row.is_none() { self.focus = 0; }
        if self.selected_node() != selected { self.scroll = 0; }
        if self.reference_view.as_ref().is_some_and(|(id,_)| self.owner_target() != Some(owner::Target::Entry(*id))) {
            self.reference_view = None;
        }
        self.tree_offset = self.tree_offset.min(self.rows.len().saturating_sub(self.tree_slots));
    }

    fn append_branch(&mut self, g: usize, tools: &mut std::collections::HashMap<(usize,usize), Option<Vec<usize>>>) {
        self.rows.push(Node::Category(g));
        if !self.expanded[g] {
            self.category_rows[g].subtree.end = self.rows.len();
            return;
        }
        if self.grouping.local() || g >= GROUPS.len() {
            for child in 0..self.expanded.len() {
                if self.category_rows[child].visible && self.grouping.parent(child) == Some(g) { self.append_branch(child, tools); }
            }
        }
        for (i, entry) in self.entries.iter().enumerate().filter(|(_, e)| e.group == g) {
            if let Some(tool) = entry.tool {
                if let Some(indices) = tools.remove(&(g,tool)) {
                    self.rows.push(Node::Tool(g,tool));
                    if let Some(indices) = indices { self.rows.extend(indices.into_iter().map(Node::Entry)); }
                    self.tool_rows.get_mut(&(g, tool)).unwrap().end = self.rows.len();
                }
            } else { self.rows.push(Node::Entry(i)); }
        }
        self.category_rows[g].subtree.end = self.rows.len();
    }

    pub(super) fn is_branch(&self, node: Node) -> bool {
        !self.chronological && match node {
            Node::Category(g) => self.category_rows.get(g).is_some_and(|c| c.branch),
            Node::Tool(..) => true,
            Node::Entry(_) => false,
        }
    }

    fn is_open(&self, node: Node) -> bool {
        match node {
            Node::Category(g) => self.expanded[g],
            Node::Tool(g, name) => !self.collapsed_tools.contains(&(g, name)),
            Node::Entry(_) => false,
        }
    }

    pub(super) fn toggle_branch(&mut self, i: usize) {
        let Some(node) = self.rows.get(i).copied().filter(|&n| self.is_branch(n)) else { return };
        match node {
            Node::Category(g) => self.expanded[g] = !self.expanded[g],
            Node::Tool(g, name) => {
                if let Some(i) = self.collapsed_tools.iter().position(|t| *t == (g, name)) {
                    self.collapsed_tools.swap_remove(i);
                } else { self.collapsed_tools.push((g, name)); }
            }
            Node::Entry(_) => return,
        }
        self.rebuild();
    }

    pub(super) fn reveal_tree_selection(&mut self) {
        if self.auto_tool_tab && self.page == Page::Live {
            // Preserve the Raw source reader (including its byte selection) everywhere else.
            let tool = match self.rows.get(self.row) {
                Some(&Node::Entry(i)) => matches!(self.entries[i].formatted, Some(Presentation::Tool(_))),
                Some(&Node::Category(g)) => self.runtime.owner_epoch.is_some()
                    && matches!(self.grouping.id(g), "builtin" | "custom"),
                _ => false,
            };
            let tab = usize::from(!tool);
            if self.tab != tab { self.set_tab(tab); }
        }
        self.reveal_tree_row(self.row);
    }

    pub(super) fn reveal_tree_row(&mut self, row: usize) {
        if self.tree_slots > 0 {
            self.tree_offset = self.tree_offset.min(row).max((row + 1).saturating_sub(self.tree_slots));
        }
    }

    pub(super) fn select_tree_row(&mut self, i: usize) {
        let i = i.min(self.rows.len().saturating_sub(1));
        if self.row != i { self.reference_view = None; self.row = i; self.scroll = 0; }
        if !self.working.active && self.working.has_snapshot() && let Some(&node) = self.rows.get(i)
            && let Some(index) = self.sole_entry(node) {
            self.working.resume_snapshot(index, self.tab);
        }
        self.reveal_tree_selection();
    }

    pub(super) fn navigate_branch(&mut self, right: bool) {
        let Some(node) = self.selected_node() else { return };
        if !self.chronological {
            if self.is_branch(node) && self.is_open(node) != right {
                self.toggle_branch(self.row);
            } else if right && self.is_branch(node) {
                self.select_tree_row(self.row + 1);
            } else if !right && let Some(parent) = node.parent(&self.entries, &self.grouping)
                && let Some(i) = self.rows.iter().position(|&n| n == parent) {
                self.select_tree_row(i);
            }
        }
        self.reveal_tree_selection();
    }

    pub(super) fn set_tree_view(&mut self, chronological: bool) {
        if self.chronological == chronological { return; }
        if !chronological && let Some(Node::Entry(i)) = self.selected_node()
            && matches!(self.owner_tree.target(Node::Entry(i)), Some(owner::Target::Request(..))) {
            for g in self.grouping.ancestors(self.entries[i].group) { self.expanded[g] = true; }
        }
        self.chronological = chronological;
        self.rebuild();
        self.reveal_tree_selection();
    }

    fn depth(&self, node: Node) -> u16 {
        if self.chronological { return 0; }
        let parents = self.grouping.ancestors(node.group(&self.entries)).skip(1).count() as u16;
        parents + match node {
            Node::Category(_) => 0,
            Node::Tool(..) => 1,
            Node::Entry(i) => 1 + u16::from(self.entries[i].tool.is_some()),
        }
    }

    fn subtree_end(&self, i: usize, node: Node) -> usize {
        match node {
            Node::Entry(_) => i + 1,
            Node::Category(g) => self.category_rows[g].subtree.end,
            Node::Tool(g, t) => self.tool_rows[&(g, t)].end,
        }
    }

    pub(super) fn selected_amounts(&self) -> (Cow<'static, str>, Cow<'static, str>) {
        self.selected_node().map_or((Cow::Borrowed("—"), Cow::Borrowed("—")), |node| self.amounts(node))
    }

    fn amounts(&self, node: Node) -> (Cow<'static, str>, Cow<'static, str>) {
        if let Node::Category(g) = node && !self.grouping.local() && let Some(tokens) = self.usage.category(g) {
            return (Cow::Owned(tokens.to_string()), self.usage.category_percent(g).map_or(Cow::Borrowed("—"), Cow::Owned));
        }
        if let Node::Category(g) = node && !self.grouping.local() && let Some(tokens) = self.runtime.estimates.get(g).copied().flatten() {
            let percent = usize::try_from(tokens).ok().and_then(|t| self.usage.percent(t));
            return (Cow::Owned(format!("~{tokens}")), percent.map_or(Cow::Borrowed("—"), |p| Cow::Owned(format!("~{p}"))));
        }
        let stats = self.stats(node);
        let Some(tokens) = stats.subtotal() else { return (Cow::Borrowed("—"), Cow::Borrowed("—")) };
        let suffix = if stats.measured != stats.count { "+" } else { "" };
        (Cow::Owned(format!("~{tokens}{suffix}")), self.usage.percent(tokens)
            .map_or(Cow::Borrowed("—"), |p| Cow::Owned(format!("~{p}{suffix}"))))
    }

    pub(super) fn draw_tree(&mut self, f: &mut Frame, scene: &mut Scene, tree: Rect) {
        let tall = tree.height >= 32;
        let band = if tall { 2 } else { 1 };
        let [title, heading, list] = Layout::vertical([
            Constraint::Length(band), Constraint::Length(band), Constraint::Min(0)
        ]).areas(tree);
        self.hits.push((tree, Hit::Tree));
        let title_text = if self.chronological { "CHRONOLOGICAL VIEW" } else { "CONTEXT BREAKDOWN" };
        // In ANSI the last row of a tall header band is reserved for the divider.
        let header_slot = |r: Rect| Rect { height: if scene.enabled { r.height } else { r.height.min(1) }, ..r };
        let (title_slot, column_slot) = (header_slot(title), header_slot(heading));
        let heading_indent = 1;
        menu_text(f, scene, inset(title_slot, heading_indent), title_text, LILAC, BG);
        // SIXEL can put a rule on the exact band boundary. ANSI needs the
        // band's final unused text row rather than the next band's label row.
        let divider = |r: Rect| (u32::from(r.bottom()) * 2).saturating_sub(u32::from(!scene.enabled));
        let (title_rule, heading_rule) = (divider(title), divider(heading));
        if title.height > 1 { view::menu_divider_at(f, scene, tree, title_rule); }
        let [names, counts, percents] = if self.grouping.session.is_some() && column_slot.width >= 31 {
            // Keep nested names legible instead of using the full heading width for the numbers.
            let names = column_slot.width - 15;
            [slot(column_slot, 0, names), slot(column_slot, names, 8), slot(column_slot, names + 8, 7)]
        } else { columns(column_slot, self.usage.capacity().is_some()) };
        menu_text(f, scene, inset(names, heading_indent), if self.chronological { "ENTRY" } else { "CATEGORY" }, FG, BG);
        metric_label(f, scene, counts, if counts.width >= 6 { "TOKENS" } else { "TOK" }, BG);
        metric_label(f, scene, percents, if percents.width >= 14 { "% OF CAPACITY" } else { "%" }, BG);
        if heading.height > 1 { view::menu_divider_at(f, scene, tree, heading_rule); }
        // Two lines per root category when all roots can fit; scroll deeper rows independently.
        let pitch = if usize::from(list.height) >= 2 * GROUPS.len() { 2 } else { 1 };
        let slots = usize::from(list.height / pitch);
        // Only the rows move. Titles, controls and the paper stay in the
        // retained frame when the raster sees no changes outside this list.
        if scene.enabled { scene.scroll_region = list; }
        if self.tree_slots != slots {
            self.tree_slots = slots;
            self.tree_offset = self.tree_offset.min(self.rows.len().saturating_sub(slots));
            self.reveal_tree_selection();
        }
        if self.rows.is_empty() {
            let gap = u16::from(list.height > 1);
            let message = Rect::new(list.x, list.y + gap, list.width, list.height.min(1));
            menu_text(f, scene, inset(message, 1),
                if self.runtime.basis == Some(UNKNOWN) { "Context unavailable" } else if self.chronological { "No entries to show" }
                else { "No context categories" }, LINE_NUMBER, BG);
        }
        let cell = scene.enabled.then(crate::tui::graphics::Metrics::current).flatten();
        for (i, &node) in self.rows.iter().enumerate().skip(self.tree_offset).take(slots) {
            let y = list.y + (i - self.tree_offset) as u16 * pitch;
            let r = Rect::new(list.x, y, list.width, pitch);
            let selected = i == self.row;
            let focused = self.reader_focus(0) && self.focus_row.unwrap_or(self.row) == i;
            let bg = if focused { crate::tui::menu::FOCUSED_FILL } else if selected { ACTIVE } else { BG };
            self.hits.push((r, Hit::Row(i)));
            if selected || focused {
                f.render_widget(Block::default().style(Style::default().bg(bg)), r);
                if let Some(m) = cell.filter(|_| y != 0) {
                    scene.buttons.push(HeaderButton {
                        rect: Rect::new(r.x, y - 1, r.width, pitch + 1),
                        label: r.inner(Margin::new(1, 0)), pixel_edges: [0, m.height / 2, 0, m.height / 2],
                        center_contents: false, background: bg,
                        border: if focused { view::MENU_SELECTED_BORDER } else { EDGE },
                        rounded_left: true, rounded_right: true,
                    });
                } else if focused { menu_text(f, scene, slot(r, 0, 1), "▏", view::MENU_SELECTED_BORDER, bg); }
            }
            let name = Rect { x: names.x, width: names.width, ..r };
            let count = Rect { x: counts.x, width: counts.width, ..r };
            let pct = Rect { x: percents.x, width: percents.width, ..r };
            let depth = self.depth(node);
            let step = 2;
            let lead = depth * step;
            let mut branch = node;
            for level in (1..=depth).rev() {
                let arm = slot(name, (level - 1) * step, step);
                let parent = branch.parent(&self.entries, &self.grouping).unwrap();
                let more = self.rows.get(self.subtree_end(i, branch))
                    .is_some_and(|n| n.parent(&self.entries, &self.grouping) == Some(parent));
                if level == depth {
                    connector(f, scene, arm, if more { "├─" } else { "└─" }, bg);
                } else if more { connector(f, scene, arm, "│", bg); }
                branch = parent;
            }
            let g = node.group(&self.entries);
            if self.is_branch(node) {
                let arrow = slot(name, lead, 1);
                let glyph = if self.is_open(node) { "⌄" } else { "›" };
                let focused = self.reader_focus(15) && self.focus_row == Some(i);
                menu_text(f, scene, arrow, glyph, if focused { view::MENU_SELECTED_BORDER } else { LILAC },
                    if focused { crate::tui::menu::FOCUSED_FILL } else { bg });
                self.hits.push((arrow, Hit::Disclosure(i)));
            }
            // Reserve disclosure space only in a tree. Shrink the icon before
            // sacrificing the distinguishing part of a compact entry name.
            let icon_start = lead + u16::from(!self.chronological);
            let icon_width = match name.width.saturating_sub(icon_start) {
                20.. => HEADING_ICON_WIDTH, 15.. => 3, _ => 0,
            };
            if icon_width != 0 {
                let icon = slot(name, icon_start, icon_width);
                let (kind, symbol) = match node {
                    Node::Category(_) => self.grouping.icon(g),
                    Node::Tool(..) => (Some(IconKind::Edit), "◇"),
                    Node::Entry(_) => (Some(IconKind::Document), "▤"),
                };
                heading_icon(f, scene, icon, kind, symbol, self.grouping.ink(g), bg);
            }
            let mut label = inset(name, icon_start + icon_width + u16::from(icon_width != 0));
            if self.chronological && matches!(self.owner_tree.target(node), Some(owner::Target::Request(..))) {
                menu_text(f, scene, slot(label, 0, 5), "Next ", LILAC, bg);
                label = inset(label, 5);
            }
            if let Node::Entry(index) = node && self.draft_text(index).is_some() {
                menu_text(f, scene, slot(label, 0, 1), "*", LILAC, bg);
                label = inset(label, 1);
            }
            label.width = label.width.saturating_sub(u16::from(!count.is_empty()));
            let value = node.label(self);
            let value = if tree.width < 31 && matches!(node, Node::Entry(_)) {
                value.strip_prefix("Task ").unwrap_or(value)
            } else { value };
            let chars = usize::from(label.width);
            // Compact rows without room for the icon still carry the category ink.
            let ink = if icon_width == 0 && matches!(node, Node::Category(_)) { self.grouping.ink(g) } else { FG };
            if unicode_width::UnicodeWidthStr::width(value) > chars {
                menu_text(f, scene, label, &view::ellipsis(value, chars), ink, bg);
            } else { menu_text(f, scene, label, value, ink, bg); }
            let (tokens, percent) = self.amounts(node);
            metric_label(f, scene, count, &tokens, bg);
            metric_label(f, scene, pct, &percent, bg);
            if scene.enabled && pitch > 1 && !selected && i + 1 != self.row {
                view::menu_divider_at(f, scene, tree, u32::from(r.bottom()) * 2);
            }
        }
    }
}

fn columns(r: Rect, known_capacity: bool) -> [Rect; 3] {
    let pct = match r.width { 54.. => 17, 31.. => 8, 22.. if known_capacity => 7, _ => 0 };
    let tokens = match r.width { 46.. => 13, 31.. => 10, 22.. if known_capacity => 8, 24.. => 8, 16.. => 6, _ => 0 };
    let label = r.width - pct - tokens;
    [slot(r, 0, label), slot(r, label, tokens), slot(r, label + tokens, pct)]
}

fn slot(r: Rect, at: u16, width: u16) -> Rect {
    let rest = inset(r, at);
    Rect { width: rest.width.min(width), ..rest }
}

fn inset(r: Rect, left: u16) -> Rect {
    let dx = left.min(r.width);
    Rect { x: r.x + dx, width: r.width - dx, ..r }
}

fn metric_label(f: &mut Frame, scene: &mut Scene, r: Rect, value: &str, bg: Color) {
    if r.is_empty() { return; }
    let chars = value.chars().count() as u16;
    // Never render a truncated numeral as if it were the complete measurement.
    let (value, width) = if chars > r.width { ("…", 1) } else { (value, chars) };
    let offset = (r.width - width) / 2;
    menu_text(f, scene, Rect { x: r.x + offset, width, ..r }, value, if value == "—" { LINE_NUMBER } else { FG }, bg);
}

fn connector(f: &mut Frame, scene: &mut Scene, r: Rect, arm: &str, bg: Color) {
    if r.is_empty() { return; }
    // Continue the stem on the cell grid, but place its junction on the
    // icon/label centerline, which may fall between two terminal rows.
    if scene.enabled && r.height % 2 == 0 {
        let stem_height = if arm == "└─" { r.height / 2 } else { r.height };
        for y in r.y..r.y + stem_height {
            scene.cell(i32::from(r.x), i32::from(y), "│", EDGE, false, crate::tui::graphics::Departure::None);
        }
        if arm != "│" { menu_text(f, scene, r, arm, EDGE, bg); }
        return;
    }
    let label_y = r.y + r.height / 2;
    for y in r.y..r.bottom() {
        if y <= label_y || arm != "└─" {
            text(f, Rect { y, height: 1, ..r }, if y == label_y { arm } else { "│" }, EDGE, bg);
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn inspector() -> Inspector {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        v.tools.push("todo".into());
        for (group, tool, label, text) in [
            (5, None, "Task request", "public request"),
            (9, Some(0), "Published checklist", "public checklist"),
        ] {
            v.entries.push(Entry {
                group, tool, label: label.into(), text: text.into(), formatted: None, estimate: Some(text.len().div_ceil(4)),
                timestamp_ms: None, available: true, truncated: false,
            });
            v.expanded[group] = true;
        }
        v.rebuild();
        v
    }

    fn render(v: &mut Inspector, height: u16) -> ratatui::buffer::Buffer {
        let mut term = Terminal::new(TestBackend::new(72, height)).unwrap();
        v.hits.clear();
        term.draw(|f| {
            let area = f.area();
            v.draw_tree(f, &mut Scene::default(), area);
        }).unwrap();
        term.backend().buffer().clone()
    }

    fn locate(frame: &ratatui::buffer::Buffer, label: &str) -> Option<(u16, u16)> {
        let width = label.chars().count() as u16;
        for y in 0..frame.area.height {
            for x in 0..=frame.area.width.saturating_sub(width) {
                if (x..x + width).flat_map(|col| frame[(col, y)].symbol().chars()).eq(label.chars()) {
                    return Some((x, y));
                }
            }
        }
        None
    }

    #[test]
    fn unavailable_context_leaves_space_below_column_divider() {
        for (height, expected) in [(12, 3), (38, 5)] {
            for enabled in [false, true] {
                let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
                v.runtime.basis = Some(UNKNOWN);
                let mut scene = Scene::default();
                scene.enabled = enabled;
                let mut term = Terminal::new(TestBackend::new(72, height)).unwrap();
                term.draw(|f| v.draw_tree(f, &mut scene, f.area())).unwrap();
                let y = locate(term.backend().buffer(), "Context unavailable").unwrap().1;
                assert_eq!(y, expected);
            }
        }
    }

    #[test]
    fn empty_reader_has_no_selection_or_category_target() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        v.task_id = Some(Uuid::nil());
        v.rebuild();
        let mut tty = Terminal::new(TestBackend::new(160, 45)).unwrap();
        tty.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        assert!(v.rows.is_empty() && v.selected().is_none() && v.items().next().is_none());
        assert!(v.copy_text(false).is_empty() && v.copy_text(true).is_empty());
        assert!(locate(tty.backend().buffer(), "No selection").is_some());
        assert!(locate(tty.backend().buffer(), "User Messages").is_none());
        assert!(v.hits.iter().any(|(_,h)| *h == Hit::Work(working::Command::New)));
        assert!(!v.hits.iter().any(|(_,h)| matches!(h, Hit::Row(_) | Hit::Disclosure(_) | Hit::Work(working::Command::Edit | working::Command::Delete))));
        key(&mut v, KeyCode::Delete);
        assert!(!v.working.active && v.category_menu.is_none());
    }

    #[test]
    fn category_evidence_does_not_infer_a_partition_from_window_totals() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        v.usage.reported = Some(herdr_trackr::inspection::ContextWindow {
            capacity: Some(100), used: Some(30), reserve: Some(0), free: None,
            headroom: Some(70), threshold: Some(100),
        });
        v.runtime.estimates[5] = Some(0);
        v.rebuild();
        assert!(v.rows.is_empty());
        v.usage.reported.as_mut().unwrap().free = Some(70);
        v.runtime.estimates[6] = Some(4);
        v.rebuild();
        assert_eq!(v.rows, [Node::Category(6), Node::Category(11)]);
        assert_eq!(v.selected_amounts().0, "~4");
        v.select_tree_row(1);
        assert_eq!(v.selected_amounts().0, "70");
        v.set_tree_view(true);
        assert!(v.rows.is_empty() && v.selected().is_none());
        v.set_tree_view(false);
        assert_eq!(v.selected_node(), Some(Node::Category(6)));
    }

    #[test]
    fn compact_live_metrics_show_measured_subtotals_and_small_percentages() {
        let mut v = inspector();
        v.usage.reported = Some(herdr_trackr::inspection::ContextWindow {
            capacity: Some(500_000), used: Some(370_000), threshold: None, reserve: None, free: None, headroom: None,
        });
        v.entries[0].estimate = Some(27);
        v.entries[1].estimate = Some(123_456);
        v.entries.push(Entry { group: 9, label: "No measurement".into(), tool: None, text: String::new(),
            estimate: None, formatted: None, available: false, truncated: false, timestamp_ms: None });
        v.rebuild_at(Some(Node::Category(9)), None);
        assert_eq!(v.selected_amounts(), (Cow::Borrowed("~123456+"), Cow::Borrowed("~24.7%+")));
        let mut term = Terminal::new(TestBackend::new(24, 20)).unwrap();
        term.draw(|f| v.draw_tree(f, &mut Scene::default(), f.area())).unwrap();
        let buffer = term.backend().buffer();
        for (count, share) in [("~27", "~<0.1%"), ("~123456+", "~24.7%+")] {
            let (_, y) = locate(buffer, count).unwrap();
            assert_eq!(locate(buffer, share).unwrap().1, y);
        }
    }

    #[test]
    fn collapsed_tool_and_session_totals_exclude_files_and_follow_replaced_content() {
        let mut v = inspector();
        let session = v.grouping.add_owner("session".into(), "Agent context".into(), None);
        v.grouping.session = Some(session);
        v.expanded.push(true);
        v.entries[1].estimate = Some(8);
        v.entries.push(Entry {
            group: 9, tool: None, label: "Help".into(), text: "separate file".into(),
            formatted: Some(Presentation::LocalSource { kind: LocalSourceKind::CurrentFile, id: "help".into() }),
            estimate: None, available: true, truncated: false, timestamp_ms: None,
        });
        v.rebuild_at(Some(Node::Category(session)), None);
        assert_eq!(v.selected_amounts().0, "~12");
        assert_eq!(v.selected_stats().average(), Some(6));
        assert_eq!(v.selected_stats().largest(), Some(8));
        let frame = render(&mut v, 16);
        let (_, y) = locate(&frame, "Published checklist").unwrap();
        // The file is a sibling of the tool, not one of the tool's children.
        assert_eq!(frame[(2, y)].symbol(), "│");
        assert_eq!(frame[(4, y)].symbol(), "└");
        let tool = v.rows.iter().position(|r| *r == Node::Tool(9, 0)).unwrap();
        v.select_tree_row(tool);
        v.toggle_branch(tool);
        assert_eq!(v.selected_amounts().0, "~8");
        assert_eq!(v.selection_path(), "Agent context / Tool Output / todo / Published checklist");
        assert!(v.selection_projectable());
        v.entries.push(Entry {
            group: 9, tool: Some(0), label: "Hidden".into(), text: String::new(),
            formatted: None, estimate: None, available: false, truncated: false, timestamp_ms: None,
        });
        v.rebuild();
        assert_eq!(v.selected_amounts().0, "~8+");
        assert!(!v.selection_projectable());
        v.rebuild_at(Some(Node::Category(session)), None);
        assert_eq!(v.selected_amounts().0, "~12+");
        assert_eq!(v.selected_stats().average(), None);
        assert_eq!(v.selected_stats().largest(), None);
        assert!(!v.selection_projectable());
    }

    #[test]
    fn missing_metrics_align_with_the_centers_of_their_headings() {
        let mut inspector = inspector();
        inspector.entries[0].estimate = None;
        inspector.rebuild();
        let frame = render(&mut inspector, 38);
        let (tokens, _) = locate(&frame, "TOKENS").unwrap();
        let (capacity, _) = locate(&frame, "% OF CAPACITY").unwrap();
        let (_, y) = locate(&frame, "User Messages").unwrap();
        assert_eq!(frame[(tokens + 3, y)].symbol(), "—");
        assert_eq!(frame[(capacity + 6, y)].symbol(), "—");
    }

    #[test]
    fn row_icons_and_labels_share_the_hit_band_in_both_orders() {
        let mut v = inspector();
        let mut terminal = Terminal::new(TestBackend::new(72, 38)).unwrap();
        for (chrono, name, symbol) in [(false, "User Messages", "◌"), (true, "Task request", "▤")] {
            v.chronological = chrono;
            v.rebuild();
            let mut scene = Scene::default();
            scene.enabled = true;
            terminal.draw(|f| v.draw_tree(f, &mut scene, f.area())).unwrap();
            let (row, _) = v.hits.iter().find(|(_, hit)| matches!(hit, Hit::Row(i) if v.rows[*i].label(&v) == name)).unwrap();
            let icon = scene.icons.iter().find(|icon| icon.rect.y == row.y).unwrap();
            let label = scene.menu_labels.iter().find(|label| &*label.text == name).unwrap();
            assert_eq!((row.height, icon.rect.height, icon.rect.width), (2, 2, HEADING_ICON_WIDTH));
            assert_eq!((label.rect.y, label.rect.height), (row.y, row.height));
            assert!(icon.rect.right() < label.rect.x);
            for height in [12, 38] {
                let buffer = render(&mut v, height);
                let (x, y) = locate(&buffer, name).unwrap();
                assert!((0..x).any(|col| buffer[(col, y)].symbol() == symbol));
            }
            v.hits.clear();
        }
    }

    #[test]
    fn focus_highlights_the_row_not_the_outer_frame_in_both_orders() {
        let mut v = inspector();
        let mut term = Terminal::new(TestBackend::new(120, 44)).unwrap();
        for chrono in [false, true] {
            v.chronological = chrono;
            v.rebuild();
            term.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
            let frame = term.backend().buffer();
            let (tree, _) = v.hits.iter().find(|(_, hit)| *hit == Hit::Tree).unwrap();
            assert_eq!(frame[(tree.x - 1, tree.y)].fg, EDGE);
            let (row, _) = v.hits.iter().find(|(_, hit)| matches!(hit, Hit::Row(i) if *i == v.row)).unwrap();
            assert_eq!(frame[(row.x, row.y)].bg, crate::tui::menu::FOCUSED_FILL);
        }
    }

    #[test]
    fn compact_unknown_window_preserves_sibling_identity_and_token_estimates() {
        let mut v = inspector();
        for (g, label) in [(5, "Task title"), (6, "Task result")] {
            v.entries.push(Entry { group: g, tool: None, label: label.into(), text: "test".into(), formatted: None,
                estimate: Some(1), timestamp_ms: None, available: true, truncated: false });
            v.expanded[g] = true;
        }
        v.rebuild();
        let mut term = Terminal::new(TestBackend::new(23, 22)).unwrap();
        term.draw(|f| v.draw_tree(f, &mut Scene::default(), f.area())).unwrap();
        let frame = term.backend().buffer();
        for (name, estimate) in [("title", "~1"), ("request", "~4"), ("result", "~1")] {
            let (x, y) = locate(frame, name).unwrap();
            let tail: String = (x + name.len() as u16..23).map(|x| frame[(x,y)].symbol()).collect();
            assert_eq!(tail.trim(), estimate);
        }
    }

    fn mouse(v: &mut Inspector, at: (u16, u16), kind: MouseEventKind) {
        v.mouse(MouseEvent { kind, column: at.0, row: at.1, modifiers: KeyModifiers::NONE },
            &mut Clipboard::Memory(String::new()));
    }

    fn click_disclosure(v: &mut Inspector, frame: &ratatui::buffer::Buffer, label: &str) {
        let (left, y) = locate(frame, label).unwrap();
        let x = (0..left).find(|&x| matches!(v.hit_at(x, y), Some(Hit::Disclosure(_)))).unwrap();
        mouse(v, (x, y), MouseEventKind::Down(MouseButton::Left));
    }

    fn key(v: &mut Inspector, code: KeyCode) {
        v.key(KeyEvent::from(code), &mut Clipboard::Memory(String::new()));
    }

    #[test]
    fn tree_view_switch_selects_explicit_modes_at_both_sizes() {
        for (width, height) in [(180, 46), (40, 20)] {
            let mut v = inspector();
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            for next in [true, true, false, false] {
                term.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
                let [left, right] = [false, true].map(|mode|
                    v.hits.iter().find(|(_, hit)| *hit == Hit::TreeView(mode)).unwrap().0);
                assert_eq!(left.right(), right.x);
                for (rect, initial, label, mode) in [(left, "B", "Breakdown View", false), (right, "C", "Chronological View", true)] {
                    let y = rect.y + rect.height / 2;
                    let buffer = term.backend().buffer();
                    let x = (rect.x..rect.right()).find(|&x| buffer[(x, y)].symbol() == initial).unwrap();
                    let bg = crate::tui::menu::ButtonState::new(false, mode == v.chronological).style(true).bg.unwrap();
                    assert_eq!(buffer[(x,y)].bg, bg);
                    if width == 180 {
                        let text: String = (x..rect.right()).map(|x| buffer[(x,y)].symbol()).collect();
                        assert!(text.starts_with(label), "{text}");
                    }
                }
                let target = if next { right } else { left };
                mouse(&mut v, (target.x, target.y), MouseEventKind::Down(MouseButton::Left));
                assert_eq!(v.chronological, next);
                assert_eq!(v.rows.iter().any(|row| matches!(row, Node::Category(_))), !next);
            }
        }
    }

    #[test]
    fn tree_view_switch_arrows_focus_and_enter_commits_without_resetting_the_reader() {
        let mut v = inspector();
        v.select_tree_row(v.rows.iter().position(|n| *n == Node::Entry(1)).unwrap());
        let mut term = Terminal::new(TestBackend::new(140, 45)).unwrap();
        term.draw(|f| v.draw(f, &mut Scene::default())).unwrap();
        v.scroll = 4;
        for _ in 0..v.hits.len() {
            key(&mut v, KeyCode::Tab);
            if v.focus == 4 && !v.focused_chronological { break; }
        }
        assert_eq!(v.focus, 4);
        key(&mut v, KeyCode::Right);
        assert!(v.focused_chronological && !v.chronological);
        key(&mut v, KeyCode::Enter);
        key(&mut v, KeyCode::Enter);
        assert!(v.chronological);
        key(&mut v, KeyCode::Left);
        assert!(!v.focused_chronological && v.chronological);
        key(&mut v, KeyCode::Char(' '));
        assert!(!v.chronological);
        assert_eq!((v.selected_node(), v.scroll), (Some(Node::Entry(1)), 4));
        key(&mut v, KeyCode::Right);
        assert!(v.focused_chronological && !v.chronological);
    }

    #[test]
    fn category_and_context_breakdown_share_the_same_left_edge() {
        let mut v = inspector();
        for height in [12, 38] {
            let frame = render(&mut v, height);
            let (title_x, title_y) = locate(&frame, "CONTEXT BREAKDOWN").unwrap();
            let (header_x, header_y) = locate(&frame, "CATEGORY").unwrap();
            assert_eq!(title_x, header_x);
            assert!(title_y < header_y);
        }
    }

    #[test]
    fn disclosure_preserves_other_selected_document_and_nested_expansion() {
        let mut v = inspector();
        let frame = render(&mut v, 24);
        let item = locate(&frame, "Published checklist").unwrap();
        assert!(locate(&frame, "todo").unwrap().0 < item.0);
        mouse(&mut v, item, MouseEventKind::Down(MouseButton::Left));
        assert_eq!(v.selection_path(), "Tool Output / todo / Published checklist");
        v.scroll = 4;
        click_disclosure(&mut v, &frame, "User Messages");
        let frame = render(&mut v, 24);
        assert!(locate(&frame, "Task request").is_none());
        assert_eq!(frame[locate(&frame, "Published checklist").unwrap()].bg, ACTIVE);
        assert_eq!(v.copy_text(false), "public checklist");
        assert_eq!(v.scroll, 4);

        click_disclosure(&mut v, &frame, "todo");
        assert_eq!(v.selection_label(), "todo");
        assert_eq!(v.scroll, 0);
        let frame = render(&mut v, 24);
        assert!(locate(&frame, "Published checklist").is_none());
        click_disclosure(&mut v, &frame, "Tool Output");
        let frame = render(&mut v, 24);
        assert!(locate(&frame, "todo").is_none());
        click_disclosure(&mut v, &frame, "Tool Output");
        let frame = render(&mut v, 24);
        assert!(locate(&frame, "Published checklist").is_none());
        v.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT), &mut Clipboard::Memory(String::new()));
        assert_eq!(v.selection_label(), "todo");
        v.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT), &mut Clipboard::Memory(String::new()));
        render(&mut v, 24);
        v.focus = 0;
        key(&mut v, KeyCode::Down);
        assert_eq!(v.selection_label(), "todo");
        key(&mut v, KeyCode::Enter);
        assert_eq!(v.selection_label(), "Published checklist");
    }

    #[test]
    fn long_chronology_keeps_the_last_entry_addressable_without_moving_the_reader() {
        let mut v=inspector();
        for n in 0..1500 {
            v.entries.push(Entry { group: 6, tool:None, label:format!("Event {n}").into(),
                text:format!("synthetic payload {n}"), formatted:None, estimate:None,
                available:true, truncated:false, timestamp_ms:Some(n) });
        }
        v.chronological=true;
        v.rebuild();
        v.row=v.rows.len()-1;
        v.scroll=3;
        let _=render(&mut v,12);
        assert_eq!(v.items().next().unwrap().text,"synthetic payload 1499");
        assert_eq!(v.scroll,3);
    }

    #[test]
    fn wheel_pans_tree_and_only_enter_selects_a_focused_visible_row() {
        let mut v = inspector();
        let frame = render(&mut v, 5);
        let item = locate(&frame, "User Messages").unwrap();
        mouse(&mut v, item, MouseEventKind::Down(MouseButton::Left));
        v.scroll = 2;
        mouse(&mut v, item, MouseEventKind::ScrollDown);
        let frame = render(&mut v, 5);
        assert!(locate(&frame, "User Messages").is_none());
        assert_eq!(v.selection_label(), "User Messages");
        assert_eq!(v.scroll, 2);
        key(&mut v, KeyCode::Down);
        assert_eq!(v.selection_label(), "User Messages");
        assert_eq!(v.scroll, 2);
        assert_eq!(v.focus_row, Some(v.tree_offset));
        key(&mut v, KeyCode::Enter);
        assert_eq!(v.row, v.tree_offset);
        assert_eq!(v.scroll, 0);
        key(&mut v, KeyCode::End);
        let frame = render(&mut v, 5);
        assert_eq!(v.selection_label(), "Published checklist");
        assert_eq!(frame[locate(&frame, "Published checklist").unwrap()].bg, crate::tui::menu::FOCUSED_FILL);
    }

    #[test]
    fn down_reveals_the_next_tree_row_without_selecting_it() {
        let mut v = inspector();
        render(&mut v, 5);
        let last = v.tree_offset + v.tree_slots - 1;
        v.select_tree_row(last);
        let selected = v.row;
        v.scroll = 2;
        key(&mut v, KeyCode::Down);
        assert_eq!(v.focus_row, Some(last + 1));
        assert_eq!(v.row, selected);
        assert_eq!(v.scroll, 2);
        render(&mut v, 5);
        key(&mut v, KeyCode::Enter);
        assert_eq!(v.row, last + 1);
        assert_eq!(v.scroll, 0);
    }
}
