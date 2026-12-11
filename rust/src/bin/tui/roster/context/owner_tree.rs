//! Owner-only branches share the reader's layout, not its measurements or authority.
//! Addresses are rebuilt from a single checked document. Native row ordinals are useful
//! only inside that document's explicit producer binding, never across samples.
use super::*;
use herdr_trackr::inspection::owner::authored::Effect;
use owner::Target;
use std::collections::HashMap;

pub(super) struct Selection { target: Target, fence: Option<String> }
#[derive(Default)]
pub(super) struct OwnerTree {
    start: Option<usize>,
    groups: Vec<Target>,
    leaves: Vec<(Target, &'static str)>,
    bound: HashMap<usize, Target>,
    fences: HashMap<String, String>,
    opened: Vec<String>,
    session_collapsed: bool,
}
impl OwnerTree {
    pub(super) fn is_private(&self, node: Option<Node>) -> bool {
        match node {
            Some(Node::Entry(i)) => self.start.is_some_and(|start| i >= start),
            Some(Node::Category(g)) => g >= GROUPS.len() && self.start.is_some(), _ => false,
        }
    }
    pub(super) fn target(&self, node: Node) -> Option<&Target> {
        match node {
            Node::Category(g) => self.groups.get(g.checked_sub(GROUPS.len())?),
            Node::Entry(i) => self.bound.get(&i).or_else(|| self.leaves.get(i.checked_sub(self.start?)?).map(|p| &p.0)),
            _ => None,
        }
    }
    pub(super) fn builtin_target(&self, node: Node) -> Option<Target> {
        let Node::Category(group) = node else { return None };
        self.start?;
        working::source_category_id(group).map(Target::BuiltinCategory)
    }
    pub(super) fn source(&self, node: Node) -> Option<&'static str> {
        match node {
            Node::Entry(i) => self.leaves.get(i.checked_sub(self.start?)?).map(|p| p.1),
            Node::Category(_) if self.target(node) == Some(&Target::Session) => Some("Agent session · context and conversation"),
            Node::Category(_) if matches!(self.target(node), Some(Target::RequestRoot | Target::RequestGroup)) => Some("Private request inventory · not an editable source"),
            Node::Category(_) if self.is_private(Some(node)) => Some("Private owner organization (not assembled text)"),
            _ => None,
        }
    }
}
impl Inspector {
    pub(super) fn owner_target(&self) -> Option<Target> {
        let node = *self.rows.get(self.row)?;
        self.owner_tree.target(node).cloned().or_else(|| self.owner_tree.builtin_target(node))
    }
    pub(super) fn owner_selection(&self) -> Option<Selection> {
        // Built-in rows already preserve reader position by node. Only a verified
        // rename receipt should restore one as a new owner destination.
        let target = self.owner_tree.target(*self.rows.get(self.row)?).cloned()?;
        let fence = match &target {
            Target::Live(id) => Some(self.owner_tree.fences.get(id)?.clone()),
            Target::Add => Some(self.owner_tree.fences.get("add")?.clone()),
            _ => None,
        };
        Some(Selection { target, fence })
    }
    pub(super) fn owner_command_allowed(&self, command: working::Command) -> bool {
        if self.selected().and_then(|Row(_,i)| i).is_some_and(|i| self.entries[i].local_source().is_some())
            && command != working::Command::New { return false; }
        let node = self.rows.get(self.row).copied();
        let fallback = node.and_then(|n| self.owner_tree.builtin_target(n)).unwrap_or(Target::Generated);
        let target = node.and_then(|n| self.owner_tree.target(n)).unwrap_or(&fallback);
        self.owner_panel.as_ref().is_some_and(|p| p.paper_allowed(target, command))
    }
    pub(super) fn without_owner_rows(&mut self) {
        if let Some(start) = self.owner_tree.start {
            let opened = (GROUPS.len()..self.expanded.len()).filter(|&g| self.expanded[g])
                .map(|g| self.grouping.id(g).to_owned()).collect();
            let session_collapsed = self.grouping.session.is_some_and(|g| !self.expanded[g]);
            // Removing the session parent can shift every assembled row. Keep the
            // selection by node rather than letting its ordinal name a different file.
            let selected = self.rows.get(self.row).copied();
            self.rows.retain(|&node| !self.owner_tree.is_private(Some(node)));
            self.row = selected.and_then(|node| self.rows.iter().position(|n| *n == node)).unwrap_or(self.rows.len());
            self.entries.truncate(start);
            self.expanded.truncate(GROUPS.len());
            self.grouping.clear_owner();
            self.owner_tree = owner_tree::OwnerTree { opened, session_collapsed, ..Default::default() };
        }
    }
    fn owner_group(&mut self, target: Target, id: String, name: String, parent: Option<usize>, opened: &[String]) -> usize {
        self.expanded.push(opened.iter().any(|s| s == &id));
        self.owner_tree.groups.push(target);
        self.grouping.add_owner(id, name, parent)
    }
    fn owner_leaf(&mut self, group: usize, target: Target, source: &'static str, label: String, body: Option<&str>) {
        self.owner_tree.leaves.push((target, source));
        self.entries.push(Entry { group, label: label.into(), text: body.unwrap_or_default().into(), available: body.is_some(),
            tool: None, formatted: None, estimate: None, truncated: false, timestamp_ms: None });
    }
    pub(super) fn sync_owner_tree(&mut self, panel: &mut owner::Panel, previous: Option<Selection>) {
        // A view opt-in never carries an editable path across an owner tree rebuild.
        self.reference_view = None;
        self.focus_field = None;
        let destination = panel.take_selection().or_else(|| {
            let Selection { target, fence } = previous?;
            if let Some(fence) = fence {
                let id = match &target { Target::Live(id) => id.as_str(), Target::Add => "add", _ => return None };
                if !panel.document()?.live.as_ref()?.edit_guards.iter().any(|g| g.id == id && g.fence == fence) { return None; }
            }
            Some(target)
        }).filter(|t| !matches!(t, Target::Generated | Target::RequestGroup));
        let selected = self.rows.get(self.row).copied().filter(|n| !self.owner_tree.is_private(Some(*n)));
        let private = self.owner_tree.is_private(self.rows.get(self.row).copied());
        self.without_owner_rows();
        let opened = std::mem::take(&mut self.owner_tree.opened);
        if let Some(d) = panel.document() {
            self.grouping.set_builtin_names(d);
            self.owner_tree.start = Some(self.entries.len());
            if d.live.is_some() {
                let session = self.owner_group(Target::Session, "owner:session".into(), "Agent context".into(), None, &opened);
                self.grouping.session = Some(session);
                self.expanded[session] = !self.owner_tree.session_collapsed;
            }
            let root = self.owner_group(Target::Root, "owner:authored".into(), "Authored context".into(), None, &opened);
            let groups: HashMap<_,_> = d.authored.categories.iter().enumerate().map(|(i,c)| (c.id, root + 1 + i)).collect();
            for c in &d.authored.categories {
                let parent = c.parent_id.map_or(root, |id| groups[&id]);
                self.owner_group(Target::Category(c.id), c.id.to_string(), c.name.clone(), Some(parent), &opened);
            }
            for e in &d.authored.entries {
                let parent = e.parent_id.map_or(root, |id| groups[&id]);
                let source = match e.effect { Effect::Reference => "Authored reference · not sent", Effect::NextRequest => "Authored policy · ordinary note on next full request" };
                self.owner_leaf(parent, Target::Entry(e.id), source, e.name.clone(), Some(&e.text));
            }
            if let Some((inputs,scope)) = panel.request_inputs().zip(d.live_scope.as_ref()) {
                let title = if panel.observing() { "In-flight request inputs" } else { "Request inputs" };
                let parent = self.owner_group(Target::RequestRoot, "owner:request".into(), title.into(), None, &opened);
                let mut categories = HashMap::new();
                for row in &inputs.rows {
                    let group = *categories.entry(row.category.as_str()).or_insert_with(|| self.owner_group(
                        Target::RequestGroup, format!("owner:request:{}", row.category), row.category.clone(), Some(parent), &opened));
                    self.owner_leaf(group, Target::Request(scope.epoch, row.id.clone()), match row.effect {
                        _ if panel.observing() => owner::IN_FLIGHT,
                        _ if row.expired => "Expired override · discard only; no source content or grant",
                        herdr_trackr::inspection::owner::RequestEffect::Protected => "Protected request input · no edit grant",
                        _ if row.category == "presentation" => "Owner presentation override · native description only; no dispatch or history change",
                        herdr_trackr::inspection::owner::RequestEffect::Excluded => "Excluded from eligible future requests · restorable",
                        _ => "Owner-authorized future request input · history preserved",
                    }, format!("{} · {}", row.label, row.effect.label()), row.text.as_deref());
                }
            } else if d.live.is_some() {
                self.owner_group(Target::RequestRoot, "owner:request".into(), "Request inputs unavailable".into(), None, &opened);
            }
            if let Some(live) = &d.live {
                self.owner_tree.fences.extend(live.edit_guards.iter().map(|g| (g.id.clone(), g.fence.clone())));
                for b in &live.leaf_bindings {
                    self.owner_tree.bound.insert(b.entry_index, Target::Live(b.target_id.clone()));
                }
                if !live.edit_guards.is_empty() || !live.entries.is_empty() {
                    let group = self.owner_group(Target::Generated, "owner:targets".into(), "OMP targets".into(), None, &opened);
                    if live.edit_guards.iter().any(|g| g.id == "add") {
                        self.owner_leaf(group, Target::Add, "OMP add destination · notebook or user message per host", "Add to current OMP".into(), None);
                    }
                    for e in &live.entries {
                        if live.leaf_bindings.iter().any(|b| b.target_id == e.id) { continue; }
                        if live.edit_guards.iter().any(|g| g.id == e.id) {
                            self.owner_leaf(group, Target::Live(e.id.clone()), "OMP writable target · not a loaded leaf", e.label.clone(), Some(&e.text));
                        } else {
                            self.owner_leaf(group, Target::Generated, "OMP supplied text · read-only; no live edit grant", e.label.clone(), Some(&e.text));
                        }
                    }
                }
            }
            if !d.notes.is_empty() || !d.origins.is_empty() || !d.exclusions.is_empty() {
                let group = self.owner_group(Target::Generated, "owner:policy".into(), "Future policy".into(), None, &opened);
                for n in &d.notes { self.owner_leaf(group, Target::Note(n.id), "Stored note · future full requests", format!("Note {}", n.id), Some(&n.text)); }
                for o in &d.origins { self.owner_leaf(group, Target::Origin(o.session_id.clone(),o.origin_id.clone()), "Approved origin · eligible for future exclusion", format!("Origin {}", o.origin_id), Some(&o.text)); }
                for x in &d.exclusions { self.owner_leaf(group, Target::Exclusion(x.session_id.clone(),x.origin_id.clone()), "Exclusion · future full requests only", format!("Excluded {}", x.origin_id), None); }
            }
        }
        let target = destination.as_ref().and_then(|t| {
            if let Target::BuiltinCategory(id) = t {
                return panel.document().and_then(|_| runtime::group(id)).map(Node::Category);
            }
            self.owner_tree.groups.iter().position(|x| x == t).map(|i| Node::Category(GROUPS.len()+i))
                .or_else(|| self.owner_tree.bound.iter().find(|(_,x)| *x == t).map(|(&i,_)| Node::Entry(i)))
                .or_else(|| self.owner_tree.leaves.iter().position(|(x,_)| x == t).map(|i| Node::Entry(self.owner_tree.start.unwrap()+i)))
        });
        // A disappeared authored branch must never fall through to row zero:
        // that may now be the destructive full-session preset destination.
        let target = target.or_else(|| {
            if !matches!(destination, Some(Target::Category(_))) { return None; }
            self.owner_tree.groups.iter().position(|t| t == &Target::RequestRoot).map(|i| Node::Category(GROUPS.len() + i))
        });
        if let Some(node) = target {
            let (group, skip) = match node { Node::Category(g) => (g,1), Node::Entry(i) => (self.entries[i].group,0), _ => unreachable!() };
            if self.owner_tree.is_private(Some(node)) || matches!(destination, Some(Target::BuiltinCategory(_))) {
                self.chronological = false;
            }
            for g in self.grouping.ancestors(group).skip(skip) { self.expanded[g] = true; }
        }
        if private || target.is_some() { self.paper = Default::default(); }
        if private || target.is_some() || self.tab == 2 { self.document = Default::default(); }
        if let Some(find) = &mut self.find { find.invalidate(); }
        self.rebuild_at(target.or(selected), None);
        self.reveal_tree_selection();
    }
    pub(super) fn owner_point(&mut self, index: usize, scalar: usize) -> bool {
        let Some(target) = self.owner_tree.target(Node::Entry(index)) else { return false };
        let Some(panel) = &mut self.owner_panel else { return false };
        match target {
            Target::Entry(_) | Target::Note(_) => (),
            Target::Request(_, id) if panel.request_row(id).is_some_and(|r| r.text.as_deref() == Some(&self.entries[index].text)
                && r.permits(herdr_trackr::inspection::owner::RequestAction::Replace)) => (),
            Target::Live(id) if panel.document().and_then(|d| d.live.as_ref()).is_some_and(|l|
                l.entries.iter().any(|e| &e.id == id && e.text == self.entries[index].text)) => (),
            _ => return false,
        }
        panel.paper_view(self.tab == 0);
        panel.paper_point(target.clone(), scalar);
        if !panel.paper_active() { return false; }
        if self.rows.get(self.row) != Some(&Node::Entry(index)) {
            for g in self.grouping.ancestors(self.entries[index].group) { self.expanded[g] = true; }
            if let Some(t) = self.entries[index].tool {
                self.collapsed_tools.retain(|pair| *pair != (self.entries[index].group,t));
            }
            self.rebuild_at(Some(Node::Entry(index)), None);
            self.reveal_tree_selection();
        }
        true
    }
}
