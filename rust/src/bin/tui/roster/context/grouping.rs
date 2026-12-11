//! Local presentation only. A snapshot document keeps public entry indices stable;
//! regrouping changes the display index, not an entry's original text or owner.
use super::*;
use herdr_trackr::inspection::owner::OwnerDocument;

#[derive(Default)]
pub(super) struct Grouping {
    revision: i64,
    categories: Vec<Category>,
    builtin_names: [Option<String>; GROUPS.len()],
    owner_categories: Vec<Category>,
    pub(super) session: Option<usize>,
}

struct Category {
    id: String,
    name: String,
    symbol: String,
    ink: Color,
    parent: Option<usize>,
    user_created: bool,
}

pub(super) fn builtin_label<'a>(doc: &'a OwnerDocument, id: &str) -> Option<&'a str> {
    let group = runtime::group(id)?;
    Some(doc.category_names.get(id).map_or(GROUPS[group].1, String::as_str))
}

impl Grouping {
    fn get(&self, group: usize) -> Option<&Category> {
        self.categories.get(group).or_else(|| self.owner_categories.get(group.checked_sub(GROUPS.len())?))
    }
    pub(super) fn clear_owner(&mut self) {
        self.builtin_names.fill_with(|| None);
        self.owner_categories.clear();
        self.session = None;
    }
    pub(super) fn set_builtin_names(&mut self, doc: &OwnerDocument) {
        for (id, name) in &doc.category_names {
            if let Some(group) = runtime::group(id) { self.builtin_names[group] = Some(name.clone()); }
        }
    }
    pub(super) fn add_owner(&mut self, id: String, name: String, parent: Option<usize>) -> usize {
        let index = GROUPS.len() + self.owner_categories.len();
        self.owner_categories.push(Category { id, name, parent, symbol: "▤".into(), ink: LILAC, user_created: true });
        index
    }
    pub(super) fn parent(&self, group: usize) -> Option<usize> {
        self.get(group).and_then(|c| c.parent).or_else(|| (group < GROUPS.len()).then_some(self.session).flatten())
    }
    pub(super) fn ancestors(&self, group: usize) -> impl Iterator<Item = usize> + '_ {
        std::iter::successors(Some(group), |&g| self.parent(g))
    }
    pub(super) fn user_created(&self, group: usize) -> bool {
        self.get(group).is_some_and(|c| c.user_created)
    }
    pub(super) fn path(&self, group: usize, into: &mut String) {
        if let Some(parent) = self.parent(group) {
            self.path(parent, into);
            into.push_str(" / ");
        }
        into.push_str(self.label(group));
    }
    pub(super) fn id(&self, group: usize) -> &str {
        self.get(group).map(|c| c.id.as_str())
            .or_else(|| working::source_category_id(group)).expect("visible category has an identity")
    }
    pub(super) fn label(&self, group: usize) -> &str {
        if let Some(c) = self.get(group) { return &c.name; }
        self.builtin_names[group].as_deref().unwrap_or(GROUPS[group].1)
    }
    pub(super) fn ink(&self, group: usize) -> Color {
        self.get(group).map_or_else(|| group_ink(group), |c| c.ink)
    }
    pub(super) fn icon(&self, group: usize) -> (Option<IconKind>, &str) {
        match self.get(group) {
            Some(c) => (GROUPS.iter().position(|&(symbol, _)| symbol == c.symbol).map(|i| CATEGORY_ICONS[i]), &c.symbol),
            None => (Some(CATEGORY_ICONS[group]), GROUPS[group].0),
        }
    }
    pub(super) fn local(&self) -> bool { !self.categories.is_empty() }
}

impl Inspector {
    pub(super) fn sync_grouping(&mut self) {
        if let Some(message) = self.working.take_root_notice() { self.notice = message; }
        let selected = self.working.take_snapshot_selection();
        let revision = self.working.paper_version().0;
        let mut remapped = None;
        if self.grouping.revision != revision && let Some((categories, entries)) = self.working.snapshot_layout() {
            let mut expanded = Vec::with_capacity(categories.len());
            let mut groups = Vec::with_capacity(categories.len());
            let indices: std::collections::HashMap<_,_> = categories.iter().enumerate().map(|(i,c)| (c.id.as_str(),i)).collect();
            let remap = |node| match node {
                Node::Category(g) => indices.get(self.grouping.id(g)).copied().map(Node::Category),
                Node::Tool(g, t) => indices.get(self.grouping.id(g)).map(|&next| Node::Tool(next, t)),
                Node::Entry(_) => Some(node),
            };
            let prior = self.rows.get(self.row).copied();
            let cursor = self.focus_row.and_then(|i| self.rows.get(i).copied()).and_then(remap);
            let target = prior.and_then(remap);
            if target.is_none() {
                self.scroll = 0;
                self.horizontal = 0;
            }
            remapped = Some((target, cursor));
            for c in categories {
                let previous = (0..self.expanded.len()).find(|&i| self.grouping.id(i) == c.id);
                expanded.push(previous.is_some_and(|i| self.expanded[i]));
                groups.push(Category { id: c.id.clone(), name: c.presentation.name.clone(),
                    parent: c.parent_id.as_deref().map(|id| indices[id]),
                    user_created: working::user_created_category(&c.id),
                    symbol: c.presentation.symbol.clone(), ink: c.presentation.color.parse().unwrap_or(LILAC) });
            }
            // Preserve branch disclosure across a deletion that shifts the following indices.
            self.collapsed_tools.retain_mut(|(g, _)| {
                if let Some(&next) = indices.get(self.grouping.id(*g)) { *g = next; true } else { false }
            });
            self.captured = composition::CapturedText::default();
            for (original, draft) in self.entries.iter_mut().zip(entries) {
                original.group = indices[draft.category_id.as_str()];
                if original.available {
                    let bytes = draft.markdown.as_ref().map_or(original.text.len(), String::len);
                    original.estimate = Some(bytes.div_ceil(4));
                    self.captured.add_bytes(original.group, bytes);
                }
            }
            self.expanded = expanded;
            self.grouping = Grouping { revision, categories: groups, ..Default::default() };
        } else if selected.is_none() { return; }
        if let Some(id) = &selected && let Some(group) = self.grouping.categories.iter().position(|c| c.id == *id) {
            for ancestor in self.grouping.ancestors(group).skip(1) { self.expanded[ancestor] = true; }
            self.chronological = false;
        }
        if let Some((target, cursor)) = remapped {
            self.rebuild_at(target, cursor);
            self.reveal_tree_row(self.focus_row.unwrap_or(self.row));
        } else { self.rebuild(); }
        if let Some(id) = selected && let Some(group) = self.grouping.categories.iter().position(|c| c.id == id) {
            if let Some(row) = self.rows.iter().position(|r| *r == Node::Category(group)) {
                self.select_tree_row(row);
                self.horizontal = 0;
                self.focus = 0;
                self.focus_row = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_custom_and_its_ancestors_survive_when_entries_move_away() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "owner".into());
        // The renamed built-in "custom" is not itself a user-created category.
        for (id, parent) in [("skills".into(), None), ("custom".into(), None),
            (Uuid::new_v4().to_string(), Some(0)), ("uncategorized".into(), None)] {
            v.grouping.categories.push(Category { name: "Renamed".into(), symbol: "x".into(), ink: LILAC,
                user_created: working::user_created_category(&id), id, parent });
        }
        v.expanded = vec![true; 4];
        v.entries.push(Entry { group: 1, tool: None, label: "Entry".into(), text: "text".into(),
            formatted: None, estimate: None, available: true, truncated: false, timestamp_ms: None });
        v.rebuild();
        assert_eq!(v.rows, [Node::Category(0), Node::Category(2), Node::Category(1), Node::Entry(0)]);
        v.select_tree_row(2);
        v.entries[0].group = 3;
        v.rebuild();
        assert_eq!(v.rows, [Node::Category(0), Node::Category(2), Node::Category(3), Node::Entry(0)]);
        assert_eq!(v.row, 0);
        assert!(v.is_branch(Node::Category(0)) && !v.is_branch(Node::Category(2)));
    }
}
