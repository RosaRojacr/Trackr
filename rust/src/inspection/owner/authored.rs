//! Private, owner-scoped user content. Only opted-in entry bodies are policy notes.
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Error;

const VERSION: u8 = 1;
const MAX_NODES: usize = 128;
const MAX_DEPTH: usize = 8;
const MAX_NAME_BYTES: usize = 128;

// No Debug: names and entry bodies belong to the private owner.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Authored {
    pub version: u8,
    pub categories: Vec<Category>,
    pub entries: Vec<Entry>,
}

impl Default for Authored {
    fn default() -> Self {
        Self { version: VERSION, categories: Vec::new(), entries: Vec::new() }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Category {
    pub id: Uuid,
    #[serde(deserialize_with = "Option::deserialize")]
    pub parent_id: Option<Uuid>,
    pub name: String,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: Uuid,
    #[serde(deserialize_with = "Option::deserialize")]
    pub parent_id: Option<Uuid>,
    pub name: String,
    pub text: String,
    pub effect: Effect,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect { Reference, NextRequest }

impl<'de> Deserialize<'de> for Effect {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Only a string is legal, not an externally tagged {"reference":null}.
        struct EffectName;
        impl serde::de::Visitor<'_> for EffectName {
            type Value = Effect;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("reference or next_request")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Effect, E> {
                match value {
                    "reference" => Ok(Effect::Reference),
                    "next_request" => Ok(Effect::NextRequest),
                    _ => Err(E::custom("invalid authored effect")),
                }
            }
        }
        d.deserialize_str(EffectName)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    CreateCategory {
        #[serde(deserialize_with = "Option::deserialize")]
        parent_id: Option<Uuid>,
        name: String,
    },
    CreateEntry {
        #[serde(deserialize_with = "Option::deserialize")]
        parent_id: Option<Uuid>,
        name: String,
        text: String,
        effect: Effect,
    },
    Rename { id: Uuid, name: String },
    Move {
        id: Uuid,
        #[serde(deserialize_with = "Option::deserialize")]
        parent_id: Option<Uuid>,
    },
    EditEntry { id: Uuid, text: String, effect: Effect },
    Delete { id: Uuid },
    DeleteSubtree { id: Uuid },
    Import { document: Authored },
}

pub(super) fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES && !name.trim().is_empty()
        && !name.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

// Count categories, not the virtual root or entry leaves. A walk longer than
// the depth budget also rejects every cycle without unbounded recursion.
fn depth(mut id: Option<Uuid>, parent: impl Fn(Uuid) -> Option<Option<Uuid>>) -> Option<usize> {
    let mut count = 0;
    while let Some(current) = id {
        if count == MAX_DEPTH { return None; }
        id = parent(current)?;
        count += 1;
    }
    Some(count)
}

fn valid_chains(index: &HashMap<Uuid, Option<Uuid>>) -> bool {
    index.keys().all(|&id| depth(Some(id), |id| index.get(&id).copied()).is_some())
}

impl Authored {
    fn len(&self) -> usize { self.categories.len() + self.entries.len() }

    fn ids(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.categories.iter().map(|c| c.id).chain(self.entries.iter().map(|e| e.id))
    }

    pub fn valid(&self) -> bool {
        if self.version != VERSION || self.len() > MAX_NODES { return false; }
        let mut index = HashMap::with_capacity(self.len());
        for c in &self.categories {
            if c.id.is_nil() || !valid_name(&c.name) || index.insert(c.id, c.parent_id).is_some() {
                return false;
            }
        }
        if !valid_chains(&index) { return false; }
        // Check parents against only categories; then reuse the index to reject
        // duplicate entry IDs, including collisions between node kinds.
        if self.entries.iter().any(|e| e.parent_id.is_some_and(|p| !index.contains_key(&p))) {
            return false;
        }
        self.entries.iter().all(|e| !e.id.is_nil() && valid_name(&e.name) && super::valid_text(&e.text)
            && index.insert(e.id, None).is_none())
    }

    pub fn future_notes(&self) -> impl Iterator<Item = (Uuid, &str)> {
        self.entries.iter().filter(|e| e.effect == Effect::NextRequest).map(|e| (e.id, e.text.as_str()))
    }

    /// Category IDs in a validated subtree. Stored children can precede their
    /// parents, so each pass discovers at least one more level until complete.
    pub(super) fn subtree_ids(&self, root: Uuid) -> Option<HashSet<Uuid>> {
        if !self.categories.iter().any(|c| c.id == root) { return None; }
        let mut selected = HashSet::from([root]);
        loop {
            let before = selected.len();
            for c in &self.categories {
                if c.parent_id.is_some_and(|p| selected.contains(&p)) { selected.insert(c.id); }
            }
            if before == selected.len() { return Some(selected); }
        }
    }

    /// Compare validated owner snapshots, accepting only the requested removal
    /// with every surviving node unchanged and in its original order.
    pub fn confirms_subtree_removal(&self, id: Uuid, after: &Authored) -> bool {
        let Some(removed) = self.subtree_ids(id) else { return false; };
        self.version == after.version
            && self.categories.iter().filter(|c| !removed.contains(&c.id)).eq(&after.categories)
            && self.entries.iter().filter(|e| !e.parent_id.is_some_and(|p| removed.contains(&p))).eq(&after.entries)
    }

    fn fresh_id(&self) -> Uuid {
        loop {
            let id = Uuid::new_v4();
            if !self.ids().any(|used| used == id) { return id; }
        }
    }

    fn has_parent(&self, parent_id: Option<Uuid>) -> bool {
        parent_id.is_none_or(|id| self.categories.iter().any(|c| c.id == id))
    }

    /// Apply one change to a validated owner row, reporting whether the ordered
    /// (id, text) policy notes changed. Refusals leave the row untouched.
    pub(super) fn apply(&mut self, change: Change) -> Result<bool, Error> {
        let mut policy_changed = false;
        match change {
            Change::CreateCategory { parent_id, name } => {
                if self.len() >= MAX_NODES || !valid_name(&name) { return Err(Error::Invalid); }
                let parent_depth = depth(parent_id, |id| self.categories.iter().find(|c| c.id == id).map(|c| c.parent_id));
                if !parent_depth.is_some_and(|d| d < MAX_DEPTH) { return Err(Error::Invalid); }
                self.categories.push(Category { id: self.fresh_id(), parent_id, name });
            }
            Change::CreateEntry { parent_id, name, text, effect } => {
                if self.len() >= MAX_NODES || !valid_name(&name) || !super::valid_text(&text) || !self.has_parent(parent_id) {
                    return Err(Error::Invalid);
                }
                self.entries.push(Entry { id: self.fresh_id(), parent_id, name, text, effect });
                policy_changed = effect == Effect::NextRequest;
            }
            Change::Rename { id, name } => {
                if !valid_name(&name) { return Err(Error::Invalid); }
                if let Some(c) = self.categories.iter_mut().find(|c| c.id == id) { c.name = name; }
                else { self.entries.iter_mut().find(|e| e.id == id).ok_or(Error::Invalid)?.name = name; }
            }
            Change::Move { id, parent_id } => {
                if !self.has_parent(parent_id) { return Err(Error::Invalid); }
                if let Some(i) = self.categories.iter().position(|c| c.id == id) {
                    let mut parents: HashMap<_, _> = self.categories.iter().map(|c| (c.id, c.parent_id)).collect();
                    parents.insert(id, parent_id);
                    // Recheck descendants as well as the moved node: an otherwise
                    // shallow move can exceed the depth bound several levels down.
                    if !valid_chains(&parents) { return Err(Error::Invalid); }
                    self.categories[i].parent_id = parent_id;
                } else {
                    self.entries.iter_mut().find(|e| e.id == id).ok_or(Error::Invalid)?.parent_id = parent_id;
                }
            }
            Change::EditEntry { id, text, effect } => {
                if !super::valid_text(&text) { return Err(Error::Invalid); }
                let entry = self.entries.iter_mut().find(|e| e.id == id).ok_or(Error::Invalid)?;
                policy_changed = entry.effect != effect || (effect == Effect::NextRequest && entry.text != text);
                entry.text = text;
                entry.effect = effect;
            }
            Change::Delete { id } => {
                if let Some(i) = self.categories.iter().position(|c| c.id == id) {
                    if self.categories.iter().any(|c| c.parent_id == Some(id)) || self.entries.iter().any(|e| e.parent_id == Some(id)) {
                        return Err(Error::Invalid);
                    }
                    self.categories.remove(i);
                } else {
                    let i = self.entries.iter().position(|e| e.id == id).ok_or(Error::Invalid)?;
                    policy_changed = self.entries.remove(i).effect == Effect::NextRequest;
                }
            }
            Change::DeleteSubtree { id } => {
                let removed = self.subtree_ids(id).ok_or(Error::Invalid)?;
                self.categories.retain(|c| !removed.contains(&c.id));
                self.entries.retain(|e| {
                    let remove = e.parent_id.is_some_and(|p| removed.contains(&p));
                    policy_changed |= remove && e.effect == Effect::NextRequest;
                    !remove
                });
            }
            Change::Import { document } => {
                if self.len() + document.len() > MAX_NODES { return Err(Error::Invalid); }
                let mut imported = document.remap_avoiding(self.ids())?;
                policy_changed = imported.future_notes().next().is_some();
                self.categories.append(&mut imported.categories);
                self.entries.append(&mut imported.entries);
            }
        }
        Ok(policy_changed)
    }

    /// Full-preset loads have no surviving destination hierarchy.
    pub(crate) fn remap(self) -> Result<Self, Error> {
        self.remap_avoiding(std::iter::empty())
    }

    fn remap_avoiding(mut self, destination_ids: impl Iterator<Item = Uuid>) -> Result<Self, Error> {
        if !self.valid() { return Err(Error::Invalid); }
        let mut reserved: HashSet<_> = self.ids().chain(destination_ids).collect();
        let mut mapping = HashMap::with_capacity(self.len());
        for old in self.ids() {
            let new = loop {
                let id = Uuid::new_v4();
                if reserved.insert(id) { break id; }
            };
            mapping.insert(old, new);
        }
        // Build the complete map first: categories need not precede their parents.
        for c in &mut self.categories {
            c.id = mapping[&c.id];
            c.parent_id = c.parent_id.map(|p| mapping[&p]);
        }
        for e in &mut self.entries {
            e.id = mapping[&e.id];
            e.parent_id = e.parent_id.map(|p| mapping[&p]);
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn category(doc: &mut Authored, parent_id: Option<Uuid>) -> Uuid {
        doc.apply(Change::CreateCategory { parent_id, name: "same".into() }).unwrap();
        doc.categories.last().unwrap().id
    }

    fn entry(doc: &mut Authored, parent_id: Option<Uuid>, effect: Effect) -> Uuid {
        doc.apply(Change::CreateEntry { parent_id, name: "same".into(), text: "body".into(), effect }).unwrap();
        doc.entries.last().unwrap().id
    }

    fn refused(doc: &mut Authored, change: Change) {
        let before = serde_json::to_vec(doc).unwrap();
        assert_eq!(doc.apply(change), Err(Error::Invalid));
        assert!(before == serde_json::to_vec(doc).unwrap());
    }

    #[test]
    fn explicit_nullable_parent_and_exact_wire_fields() {
        let id = Uuid::new_v4();
        for change in [
            json!({"action":"create_category", "name":"a"}),
            json!({"action":"create_entry", "name":"a", "text":"b", "effect":"reference"}),
            json!({"action":"move", "id":id}),
            json!({"action":"create_category", "parent_id":null, "name":"a", "id":id}),
            json!({"action":"edit_entry", "id":id, "text":"b", "effect":"future"}),
            json!({"action":"edit_entry", "id":id, "text":"b", "effect":{"reference":null}}),
            json!({"action":"delete", "id":id, "recursive":true}),
            json!({"action":"delete_subtree"}),
            json!({"action":"delete_subtree", "id":id, "recursive":true}),
        ] { assert!(serde_json::from_value::<Change>(change).is_err()); }
        assert!(serde_json::from_value::<Change>(json!({"action":"move", "id":id, "parent_id":null})).is_ok());
        for value in [
            json!({"version":1,"categories":[{"id":id,"name":"a"}],"entries":[]}),
            json!({"version":1,"categories":[],"entries":[{"id":id,"name":"a","text":"b","effect":"reference"}]}),
            json!({"version":1,"categories":[],"entries":[],"revision":0}),
        ] { assert!(serde_json::from_value::<Authored>(value).is_err()); }
        let default = serde_json::to_value(Authored::default()).unwrap();
        assert!(default == json!({"version":1,"categories":[],"entries":[]}));
    }

    #[test]
    fn category_depth_move_and_nonempty_delete_are_atomic() {
        let mut doc = Authored::default();
        let root = category(&mut doc, None);
        let mut leaf = root;
        for _ in 1..MAX_DEPTH { leaf = category(&mut doc, Some(leaf)); }
        let e = entry(&mut doc, Some(leaf), Effect::NextRequest);
        let sibling = category(&mut doc, None);
        refused(&mut doc, Change::CreateCategory { parent_id: Some(leaf), name: "too deep".into() });
        refused(&mut doc, Change::Move { id: root, parent_id: Some(sibling) });
        refused(&mut doc, Change::Move { id: root, parent_id: Some(leaf) });
        refused(&mut doc, Change::Move { id: sibling, parent_id: Some(e) });
        refused(&mut doc, Change::Delete { id: leaf });
        refused(&mut doc, Change::Delete { id: root });
        doc.apply(Change::Move { id: e, parent_id: None }).unwrap();
        doc.apply(Change::Delete { id: leaf }).unwrap();
        doc.apply(Change::Move { id: root, parent_id: Some(sibling) }).unwrap();
        assert!(doc.valid());
    }

    #[test]
    fn subtree_delete_requires_a_category_and_preserves_unrelated_nodes_in_order() {
        let mut doc = Authored::default();
        let root = category(&mut doc, None);
        let sibling = category(&mut doc, Some(root));
        let target = category(&mut doc, Some(root));
        let child = category(&mut doc, Some(target));
        let leaf = category(&mut doc, Some(child));
        doc.categories.reverse();
        let first = entry(&mut doc, Some(sibling), Effect::NextRequest);
        entry(&mut doc, Some(target), Effect::Reference);
        let nested = entry(&mut doc, Some(leaf), Effect::NextRequest);
        let last = entry(&mut doc, None, Effect::NextRequest);
        for id in [nested, Uuid::nil(), Uuid::new_v4()] {
            refused(&mut doc, Change::DeleteSubtree { id });
        }
        refused(&mut doc, Change::Delete { id: target });
        let change = serde_json::from_value(json!({"action":"delete_subtree","id":target})).unwrap();
        let before = doc.clone();
        assert!(doc.apply(change).unwrap());
        assert!(before.confirms_subtree_removal(target, &doc));
        assert!(!before.confirms_subtree_removal(target, &before));
        assert!(!doc.confirms_subtree_removal(target, &doc));
        assert!(doc.valid());
        assert!(doc.categories.iter().map(|c| (c.id, c.parent_id)).eq([(sibling, Some(root)), (root, None)]));
        assert!(doc.entries.iter().map(|e| (e.id, e.parent_id)).eq([(first, Some(sibling)), (last, None)]));
        assert!(doc.future_notes().eq([(first, "body"), (last, "body")]));
        refused(&mut doc, Change::DeleteSubtree { id: target });
        doc.entries.reverse();
        assert!(!before.confirms_subtree_removal(target, &doc));
        doc.entries.reverse();
        doc.entries[0].text.push(' ');
        assert!(!before.confirms_subtree_removal(target, &doc));
        doc.entries[0].text.pop();
        doc.categories[0].name.push(' ');
        assert!(!before.confirms_subtree_removal(target, &doc));
    }

    #[test]
    fn policy_change_depends_only_on_contributing_identity_and_bytes() {
        let mut doc = Authored::default();
        let folder = category(&mut doc, None);
        let reference = entry(&mut doc, None, Effect::Reference);
        let first = entry(&mut doc, None, Effect::NextRequest);
        let create = |effect| Change::CreateEntry { parent_id: None, name: "same".into(), text: "body".into(), effect };
        let edit = |id, text: &str, effect| Change::EditEntry { id, text: text.into(), effect };
        let changes_policy = |change| doc.clone().apply(change).unwrap();
        assert!(!changes_policy(Change::CreateCategory { parent_id: None, name: "f".into() }));
        assert!(!changes_policy(create(Effect::Reference)));
        assert!(changes_policy(create(Effect::NextRequest)));
        assert!(!changes_policy(Change::Move { id: first, parent_id: Some(folder) }));
        assert!(!changes_policy(Change::Rename { id: first, name: "new".into() }));
        assert!(!changes_policy(edit(reference, "different", Effect::Reference)));
        assert!(!changes_policy(edit(first, "body", Effect::NextRequest)));
        assert!(changes_policy(edit(first, "body ", Effect::NextRequest)));
        assert!(changes_policy(edit(reference, "body", Effect::NextRequest)));
        assert!(changes_policy(edit(first, "body", Effect::Reference)));
        assert!(!changes_policy(Change::Delete { id: folder }));
        assert!(!changes_policy(Change::Delete { id: reference }));
        assert!(changes_policy(Change::Delete { id: first }));
        let mut imported = Authored::default();
        entry(&mut imported, None, Effect::Reference);
        assert!(!changes_policy(Change::Import { document: imported.clone() }));
        entry(&mut imported, None, Effect::NextRequest);
        assert!(changes_policy(Change::Import { document: imported }));
    }

    #[test]
    fn edits_preserve_exact_bytes_order_and_sibling_identity() {
        let mut doc = Authored::default();
        let a = entry(&mut doc, None, Effect::Reference);
        let b = entry(&mut doc, None, Effect::NextRequest);
        let c = entry(&mut doc, None, Effect::NextRequest);
        let text = "\t β\r\n末尾  \n";
        doc.apply(Change::EditEntry { id: a, text: text.into(), effect: Effect::NextRequest }).unwrap();
        doc.apply(Change::EditEntry { id: b, text: "private".into(), effect: Effect::Reference }).unwrap();
        doc.apply(Change::Rename { id: a, name: "é".repeat(64) }).unwrap();
        for name in ["é".repeat(65), "  \t".into(), "a\nb".into(), "a\u{2028}b".into()] {
            refused(&mut doc, Change::Rename { id: a, name });
        }
        let limit = "β".repeat(2048);
        doc.apply(Change::EditEntry { id: b, text: limit.clone(), effect: Effect::Reference }).unwrap();
        for bad in [limit + "x", " \r\n".into()] {
            refused(&mut doc, Change::EditEntry { id: b, text: bad, effect: Effect::NextRequest });
        }
        let reloaded: Authored = serde_json::from_slice(&serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(reloaded.valid());
        assert!(reloaded.future_notes().eq([(a, text), (c, "body")]));
        doc.apply(Change::Delete { id: a }).unwrap();
        assert!(doc.entries.iter().map(|e| e.id).eq([b, c]));
    }

    #[test]
    fn guarded_import_rejects_invalid_graph_and_total_overflow() {
        let mut dest = Authored::default();
        let mut source = Authored::default();
        let c = category(&mut source, None);
        let e = entry(&mut source, Some(c), Effect::Reference);
        let value = serde_json::to_value(&source).unwrap();
        for (path, bad) in [
            ("/version", json!(2)), ("/entries/0/id", json!(Uuid::nil())), ("/entries/0/id", json!(c)),
            ("/categories/0/parent_id", json!(c)), ("/categories/0/parent_id", json!(e)),
            ("/entries/0/parent_id", json!(e)), ("/entries/0/parent_id", json!(Uuid::new_v4())),
        ] {
            let mut invalid: Value = value.clone();
            *invalid.pointer_mut(path).unwrap() = bad;
            let document: Authored = serde_json::from_value(invalid).unwrap();
            assert!(!document.valid());
            refused(&mut dest, Change::Import { document });
        }
        for _ in 0..MAX_NODES - 1 { category(&mut dest, None); }
        refused(&mut dest, Change::Import { document: source });
        entry(&mut dest, None, Effect::Reference);
        assert!(dest.valid());
        refused(&mut dest, Change::CreateEntry { parent_id: None, name: "x".into(), text: "y".into(), effect: Effect::Reference });
    }

    #[test]
    fn importing_same_document_copies_edges_even_for_equal_content() {
        let mut dest = Authored::default();
        let root = category(&mut dest, None);
        let nested = category(&mut dest, Some(root));
        let first = entry(&mut dest, Some(nested), Effect::NextRequest);
        let second = entry(&mut dest, Some(root), Effect::NextRequest);
        dest.categories.reverse(); // forward parent reference in stored order
        let source = dest.clone();
        dest.apply(Change::Import { document: source.clone() }).unwrap();
        assert!(dest.valid());
        let new_nested = dest.categories[2].id;
        let new_root = dest.categories[3].id;
        assert_eq!(dest.categories[2].parent_id, Some(new_root));
        assert_eq!(dest.categories[3].parent_id, None);
        assert!(dest.entries.iter().map(|e| e.parent_id).eq([Some(nested), Some(root), Some(new_nested), Some(new_root)]));
        assert_eq!((dest.entries[0].id, dest.entries[1].id), (first, second));
        assert_eq!(dest.future_notes().count(), 4);
        let preset = source.clone().remap().unwrap();
        assert!(preset.valid() && !preset.ids().any(|id| source.ids().any(|old| old == id)));
        assert_eq!(preset.entries[0].parent_id, Some(preset.categories[0].id));
        assert_eq!(preset.categories[0].parent_id, Some(preset.categories[1].id));
    }
}
