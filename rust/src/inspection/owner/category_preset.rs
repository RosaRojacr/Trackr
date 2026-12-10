//! A category archive is exactly one authored subtree. Unlike a session preset it has
//! no native payload, owner policy, session identifier, or conversation import path.
use std::collections::{HashMap, HashSet};

use sha2::{Digest, Sha256};

use super::{authored::Authored, *};
use crate::inspection::presets;

#[derive(Serialize, Deserialize)]
#[serde(tag = "format", deny_unknown_fields)]
enum CategoryPreset {
    #[serde(rename = "trackr.category-preset/1")]
    V1 { authored: Authored },
}

impl CategoryPreset {
    fn capture(mut authored: Authored, root: Uuid) -> Result<Self, Error> {
        // The storage reader already validated the tree (including acyclicity and depth).
        let selected = authored.categories.iter_mut().find(|c| c.id == root).ok_or(Error::Conflict)?;
        selected.parent_id = None;
        let mut selected = HashSet::from([root]);
        loop {
            let before = selected.len();
            for c in &authored.categories {
                if c.parent_id.is_some_and(|p| selected.contains(&p)) { selected.insert(c.id); }
            }
            if before == selected.len() { break; }
        }
        authored.categories.retain(|c| selected.contains(&c.id));
        authored.entries.retain(|e| e.parent_id.is_some_and(|p| selected.contains(&p)));
        Ok(Self::V1 { authored })
    }

    fn merge(self, mut doc: OwnerDocument, project: Uuid, owner: &OwnerKey, destination: CategoryDestination) -> Result<Option<OwnerDocument>, Error> {
        let Self::V1 { mut authored } = self;
        if !authored.valid() || authored.entries.iter().any(|e| e.parent_id.is_none()) { return Err(Error::Invalid); }
        let mut roots = authored.categories.iter().filter(|c| c.parent_id.is_none());
        let root = roots.next().ok_or(Error::Invalid)?.id;
        if roots.next().is_some() { return Err(Error::Invalid); }
        let parent = match destination {
            CategoryDestination::Root => None,
            CategoryDestination::Category { id } if doc.authored.categories.iter().any(|c| c.id == id) => Some(id),
            CategoryDestination::Category { .. } => return Err(Error::Conflict),
        };
        // Repeats use the same identities even after a ZIP rename. Scope the namespace
        // to the selected owner: importing into two agents must not share node selectors.
        let prefix = Sha256::new().chain_update(b"trackr.category-import/1\0")
            .chain_update(project.as_bytes()).chain_update(root.as_bytes()).chain_update(parent.unwrap_or(Uuid::nil()).as_bytes());
        let prefix = match owner {
            OwnerKey::Managed { agent_id } => prefix.chain_update(b"managed\0").chain_update(agent_id.as_bytes()),
            OwnerKey::Native { agent_id, occupancy_id } => prefix.chain_update(b"native\0").chain_update(occupancy_id.as_bytes()).chain_update(agent_id),
        };
        let mapped = |id: Uuid| {
            let hash = prefix.clone().chain_update(id.as_bytes()).finalize();
            let mut bytes = [0; 16];
            bytes.copy_from_slice(&hash[..16]);
            bytes[6] = (bytes[6] & 0x0f) | 0x80; // UUIDv8, RFC 9562 application-defined name hash
            bytes[8] = (bytes[8] & 0x3f) | 0x80;
            Uuid::from_bytes(bytes)
        };
        for c in &mut authored.categories {
            c.id = mapped(c.id);
            c.parent_id = c.parent_id.map(mapped).or(parent);
        }
        for e in &mut authored.entries {
            e.id = mapped(e.id);
            e.parent_id = e.parent_id.map(mapped);
        }
        #[derive(PartialEq)]
        enum Node<'a> { Category(&'a authored::Category), Entry(&'a authored::Entry), IndependentNote }
        fn nodes(tree: &Authored) -> impl Iterator<Item = (Uuid, Node<'_>)> {
            tree.categories.iter().map(|c| (c.id, Node::Category(c))).chain(tree.entries.iter().map(|e| (e.id, Node::Entry(e))))
        }
        let existing: HashMap<_, _> = nodes(&doc.authored).chain(doc.notes.iter().map(|n| (n.id, Node::IndependentNote))).collect();
        let mut found = 0;
        for (id, node) in nodes(&authored) {
            if let Some(old) = existing.get(&id) {
                if *old != node { return Err(Error::Conflict); }
                found += 1;
            }
        }
        if found > 0 {
            // A partial prior import can mean a local deletion. Never restore it, edit over
            // it, or create another copy. Additional local children are left alone.
            return if found == authored.categories.len() + authored.entries.len() { Ok(None) } else { Err(Error::Conflict) };
        }
        doc.revision = doc.revision.checked_add(1).ok_or(Error::Invalid)?;
        if authored.future_notes().next().is_some() { doc.policy_revision = doc.revision; }
        doc.authored.categories.append(&mut authored.categories);
        doc.authored.entries.append(&mut authored.entries);
        if !doc.authored.valid() || !doc.counts_fit() { return Err(Error::Invalid); }
        Ok(Some(doc))
    }
}

pub(super) async fn apply(database: &Path, workdir: &Path, request: OwnerRequest) -> Result<OwnerDocument, Error> {
    let OwnerRequest { project_id, owner, expected_revision, expected_scope, action } = request;
    enum Task { Save(Uuid), Load(CategoryDestination) }
    let (task, name, session, stamp) = match action {
        Operation::SaveCategoryPreset { name, category_id, session_id, stamp } if !category_id.is_nil() =>
            (Task::Save(category_id), name, session_id, stamp),
        Operation::LoadCategoryPreset { name, destination, session_id, stamp } => (Task::Load(destination), name, session_id, stamp),
        _ => return Err(Error::Invalid),
    };
    let expected = expected_revision.ok_or(Error::Invalid)?;
    let scope = expected_scope.filter(|s| !s.epoch.is_nil() && s.session_id == session).ok_or(Error::Invalid)?;
    if !valid_id(&session) || !valid_id(&stamp) || !presets::valid_name(&name) { return Err(Error::Invalid); }
    let pin = async || {
        // A positive unchanged reply is required. A replacement, a read-only cursor,
        // unavailable root, or a newly returned paper never rebinds the selection.
        let (proof, _, _, live) = seats::follow(database, project_id, &owner, &session, &stamp, scope.epoch,
            OperatorProjection::RequestInputs).await?;
        if !live.unchanged || live.scope.as_ref() != Some(&scope) { return Err(Error::Conflict); }
        Ok(proof)
    };
    let proof = pin().await?;
    let doc = transact(database, project_id, &owner, None, Operation::Read, Some(&proof))?;
    if doc.revision != expected { return Err(Error::Conflict); }
    let filename = format!("{name}.zip");
    let dir = workdir.to_owned();
    match task {
        Task::Save(id) => {
            let category = CategoryPreset::capture(doc.authored, id)?;
            let staged = tokio::task::spawn_blocking(move || presets::stage(&dir, Collection::Category, &name, &category))
                .await.map_err(|_| Error::Unavailable)??;
            let proof = pin().await?;
            at_preset_revision(database, &proof, expected, |tx, _, _| {
                staged.publish()?;
                tx.commit().map_err(|_| Error::Unknown)
            })?;
        }
        Task::Load(destination) => {
            drop(doc);
            let category = tokio::task::spawn_blocking(move || presets::load::<CategoryPreset>(&dir, Collection::Category, &name))
                .await.map_err(|_| Error::Unavailable)??;
            let proof = pin().await?;
            at_preset_revision(database, &proof, expected, |tx, scope, doc| {
                if let Some(merged) = category.merge(doc, project_id, &owner, destination)? { store_policy(&tx, scope, &merged)?; }
                if !proof.uniquely_current() { return Err(Error::Denied); }
                tx.commit().map_err(|_| Error::Unknown)
            })?;
        }
    }
    Ok(OwnerDocument { preset: Some(filename), ..OwnerDocument::default() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tree() -> Authored {
        // A parent may follow its child in stored order. Equal names and bodies are legal.
        serde_json::from_value(json!({"version":1, "categories":[
            {"id":id(3),"parent_id":id(2),"name":"Leaf"}, {"id":id(1),"parent_id":null,"name":"Do not export"},
            {"id":id(2),"parent_id":id(1),"name":"Selected"}, {"id":id(4),"parent_id":id(1),"name":"Selected"}
        ], "entries":[
            {"id":id(5),"parent_id":id(3),"name":"Twin","text":"\tβ\r\n","effect":"next_request"},
            {"id":id(6),"parent_id":id(2),"name":"Twin","text":"\tβ\r\n","effect":"reference"},
            {"id":id(7),"parent_id":id(4),"name":"Outside","text":"private sibling","effect":"next_request"},
            {"id":id(8),"parent_id":null,"name":"Independent","text":"not in category","effect":"reference"}
        ]})).unwrap()
    }
    fn id(n: u128) -> Uuid { Uuid::from_u128(n) }
    fn archive() -> CategoryPreset { CategoryPreset::capture(tree(), id(2)).unwrap() }
    fn owner() -> OwnerKey { OwnerKey::Managed { agent_id: id(20) } }
    fn merge(doc: OwnerDocument, dest: CategoryDestination) -> Result<Option<OwnerDocument>, Error> {
        archive().merge(doc, id(21), &owner(), dest)
    }

    #[test]
    fn category_zip_only_contains_selected_nodes_and_never_overwrites() {
        let p = tempfile::tempdir().unwrap();
        assert!(matches!(CategoryPreset::capture(tree(), id(5)), Err(Error::Conflict)));
        assert!(matches!(CategoryPreset::capture(tree(), id(99)), Err(Error::Conflict)));
        let save = || presets::stage(p.path(), Collection::Category, "Twins", &archive());
        let first = save().unwrap();
        let racing = save().unwrap();
        first.publish().unwrap();
        assert_eq!(racing.publish(), Err(Error::Conflict));
        assert!(matches!(save(), Err(Error::Conflict)));
        let value: serde_json::Value = presets::load(p.path(), Collection::Category, "Twins").unwrap();
        let original = serde_json::to_value(tree()).unwrap();
        assert_eq!(value, json!({"format":"trackr.category-preset/1","authored":{"version":1,
            "categories":[original["categories"][0],{"id":id(2),"parent_id":null,"name":"Selected"}],
            "entries":[original["entries"][0],original["entries"][1]]}}));
        // A correct member in the wrong folder remains the wrong ZIP profile in both directions.
        presets::stage(p.path(), Collection::Session, "Twins", &json!({"native":{"history":["private"]}})).unwrap().publish().unwrap();
        let path = |c: Collection, name: &str| p.path().join(c.dirname()).join(name);
        for (src, dst) in [(Collection::Category,Collection::Session), (Collection::Session,Collection::Category)] {
            std::fs::copy(path(src,"Twins.zip"), path(dst,"Foreign.zip")).unwrap();
            assert!(matches!(presets::load::<serde_json::Value>(p.path(), dst, "Foreign"), Err(Error::Invalid)));
        }
    }

    #[test]
    fn merge_scopes_copies_preserves_policy_and_refuses_partial_or_locally_edited_duplicates() {
        let mut dest = OwnerDocument { revision: 12, policy_revision: 9,
            notes: vec![Note { id: id(11), text:"independent".into() }],
            exclusions: vec![Exclusion { session_id:"original".into(), origin_id:"untouched".into() }],
            ..OwnerDocument::default() };
        dest.authored.categories.push(authored::Category { id:id(12), name:"Destination".into(), parent_id:None });
        let nested = CategoryDestination::Category { id:id(12) };
        let first = merge(dest, nested).unwrap().unwrap();
        assert_eq!((first.revision,first.policy_revision), (13,13));
        assert_eq!((first.notes[0].text.as_str(),first.exclusions[0].origin_id.as_str()), ("independent","untouched"));
        let (leaf, imported) = (&first.authored.categories[1], &first.authored.categories[2]);
        assert_ne!(imported.id, id(2));
        assert_eq!((leaf.parent_id, imported.parent_id), (Some(imported.id),Some(id(12))));
        assert!(first.authored.future_notes().eq([(first.authored.entries[0].id,"\tβ\r\n")]));
        assert!(merge(first.clone(), nested).unwrap().is_none());
        let mut edited = first.clone();
        edited.authored.entries[0].text = "local edit".into();
        assert!(matches!(merge(edited.clone(), nested), Err(Error::Conflict)));
        let other = merge(edited, CategoryDestination::Root).unwrap().unwrap();
        assert_ne!(other.authored.categories.last().unwrap().id, imported.id);
        assert_eq!(other.authored.entries[0].text, "local edit");
        let mut deleted = first.clone();
        deleted.authored.entries.remove(1);
        assert!(matches!(merge(deleted, nested), Err(Error::Conflict)));
        let mut extended = first.clone();
        extended.authored.entries.push(authored::Entry { id:id(40), parent_id:Some(leaf.id), name:"Local".into(),
            text:"still here".into(), effect:authored::Effect::Reference });
        assert!(merge(extended, nested).unwrap().is_none());
        for id in [id(99),first.authored.entries[0].id] {
            assert!(matches!(merge(first.clone(),CategoryDestination::Category { id }), Err(Error::Conflict)));
        }
        let second = OwnerKey::Managed { agent_id:id(30) };
        let other_owner = archive().merge(OwnerDocument::default(), id(21), &second, CategoryDestination::Root).unwrap().unwrap();
        assert_ne!(other_owner.authored.categories.last().unwrap().id,other.authored.categories.last().unwrap().id);
    }

    #[test]
    fn invalid_payloads_limits_and_reference_only_policy() {
        let raw = serde_json::to_value(archive()).unwrap();
        for extra in [json!({"format":"trackr.context-preset/2"}), json!({"native":{"history":[]}}), json!({"notes":[]})] {
            let mut v = raw.clone();
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            assert!(serde_json::from_value::<CategoryPreset>(v).is_err());
        }
        for (path,bad) in [("/authored/version",json!(2)), ("/authored/categories/0/parent_id",json!(null)),
            ("/authored/categories/1/parent_id",json!(id(3))), ("/authored/entries/0/parent_id",json!(null)),
            ("/authored/entries/0/id",json!(id(3))), ("/authored/entries/0/text",json!("x".repeat(MAX_NOTE_BYTES+1)))] {
            let mut v = raw.clone();
            *v.pointer_mut(path).unwrap() = bad;
            let archive: CategoryPreset = serde_json::from_value(v).unwrap();
            assert!(matches!(archive.merge(OwnerDocument::default(),id(21),&owner(),CategoryDestination::Root),Err(Error::Invalid)));
        }
        let mut doc = OwnerDocument::default();
        for n in 1..=8 {
            doc.authored.categories.push(authored::Category { id:id(n), parent_id:(n > 1).then(|| id(n-1)), name:"nested".into() });
        }
        assert!(matches!(merge(doc,CategoryDestination::Category{id:id(8)}),Err(Error::Invalid)));
        let doc = OwnerDocument { revision:8, policy_revision:5, ..OwnerDocument::default() };
        let mut references = raw;
        references["authored"]["entries"][0]["effect"] = json!("reference");
        let archive: CategoryPreset = serde_json::from_value(references).unwrap();
        let merged = archive.merge(doc,id(21),&owner(),CategoryDestination::Root).unwrap().unwrap();
        assert_eq!((merged.revision,merged.policy_revision),(9,5));
    }

    #[test]
    fn category_load_enforces_combined_limits_before_persisting_anything() {
        let bounded = OwnerDocument { notes:(0..MAX_NOTES).map(|n| Note { id:id(100+n as u128),text:"existing".into() }).collect(),
            ..OwnerDocument::default() };
        assert!(matches!(merge(bounded,CategoryDestination::Root), Err(Error::Invalid)));
        let mut almost_full = OwnerDocument::default();
        for n in 0..127 {
            almost_full.authored.categories.push(authored::Category { id:id(100+n),parent_id:None,name:"existing".into() });
        }
        assert!(matches!(merge(almost_full,CategoryDestination::Root),Err(Error::Invalid)));
        // Both trees fit individually, but the serialized owner row would exceed 48 KiB.
        let mut large = OwnerDocument::default();
        for n in 0..11 {
            large.authored.entries.push(authored::Entry { id:id(100+n),parent_id:None,name:"large".into(),
                text:"x".repeat(MAX_NOTE_BYTES),effect:authored::Effect::Reference });
        }
        assert!(large.policy_fits());
        let CategoryPreset::V1 { mut authored } = archive();
        authored.entries[0].text = "y".repeat(MAX_NOTE_BYTES);
        let expanded = CategoryPreset::V1 { authored }.merge(large,id(21),&owner(),CategoryDestination::Root).unwrap().unwrap();
        let db = Connection::open_in_memory().unwrap();
        let scope = Scope { project:"project".into(), agent:"agent".into(), occupancy:String::new(),
            endpoint:"",durable:String::new(),tab:"",file:"" };
        assert_eq!(store_policy(&db,&scope,&expanded),Err(Error::Invalid));
    }
}
