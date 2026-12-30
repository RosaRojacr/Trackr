use anyhow::{Context, Result, bail, ensure};
use herdr_trackr::{
    context_client::{OwnerFailure, configured_owner_request},
    inspection::owner::{
        LiveContext, Operation, OwnerDocument, OwnerRequest, RequestAction, RequestEdit,
        authored::{Change, Effect},
    },
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Command, image_file, rows::{Item, Row}, target::Selection, text_file};

fn operation(selection: &Selection, item: Item<'_>, command: Command) -> Result<Operation> {
    let sample = || selection.writable().context("No writable live projection");
    let journal = |id: Option<&str>, text: Option<String>| -> Result<Operation> {
        let live = sample()?;
        Ok(Operation::SaveLive { session_id: live.session_id.clone(), stamp: live.stamp.clone(),
            id: id.map(str::to_owned), text })
    };
    let session = || selection.scope.session_id.clone();
    Ok(match (item, command) {
        (Item::Request(row), command) => {
            let live = sample()?;
            let inputs = live.request_inputs.as_ref().context("No writable request inputs")?;
            let (action, text, media) = match command {
                Command::Replace { file, image, .. } => (RequestAction::Replace,
                    file.as_deref().map(text_file).transpose()?, image.as_deref().map(image_file).transpose()?),
                Command::Exclude(_) => (RequestAction::Exclude, None, None),
                Command::Restore(_) => (RequestAction::Restore, None, None),
                _ => bail!("Use replace, exclude or restore for a request input"),
            };
            let request_edit = RequestEdit { revision: inputs.revision.clone(), id: row.id.clone(), action, text, media };
            ensure!(request_edit.allowed(inputs), "Action, body type or unchanged value not allowed for this request input");
            Operation::EditRequestInput { session_id: session(), stamp: live.stamp.clone(), request_edit }
        }
        (Item::LiveAdd(_), Command::Add { file, .. }) => journal(None, Some(text_file(&file)?))?,
        (Item::Live(entry, _), Command::Replace { file: Some(file), image: None, .. }) =>
            journal(Some(&entry.id), Some(text_file(&file)?))?,
        (Item::Live(entry, _), Command::Remove(_)) => journal(Some(&entry.id), None)?,
        (Item::NoteAdd, Command::Add { file, .. }) => Operation::Add { text: text_file(&file)? },
        (Item::Note(note), Command::Replace { file: Some(file), image: None, .. }) =>
            Operation::Replace { id: note.id, text: text_file(&file)? },
        (Item::Note(note), Command::Remove(_)) => Operation::Remove { id: note.id },
        (Item::Authored(entry), Command::Replace { file: Some(file), image: None, .. }) => Operation::Author {
            change: Change::EditEntry { id: entry.id, text: text_file(&file)?, effect: Effect::NextRequest },
        },
        (Item::Authored(entry), Command::Remove(_)) => Operation::Author { change: Change::Delete { id: entry.id } },
        (Item::Origin { id, text: Some(_) }, Command::Exclude(_)) =>
            Operation::Exclude { session_id: session(), origin_id: id.into() },
        (Item::Origin { id, text: None }, Command::Restore(_)) =>
            Operation::Restore { session_id: session(), origin_id: id.into() },
        _ => bail!("Action or body type not permitted for this ID; check list"),
    })
}

fn body<'a>(live: &'a LiveContext, id: &str) -> Option<&'a str> {
    live.entries.iter().find(|e| e.id == id).map(|e| e.text.as_str())
}

fn journal_changed(before: &LiveContext, after: &LiveContext, id: Option<&str>, text: Option<&str>) -> bool {
    if before.stamp == after.stamp { return false; }
    if let Some(id) = id { return body(after, id) == text; }
    // The host appends either to the context notebook or to the journal as a
    // message. Verify the addressed destination, including all prior bytes.
    let Some(text) = text else { return false };
    match (body(before, "context_notes"), body(after, "context_notes")) {
        (Some(old), Some(new)) => new.strip_prefix(old).and_then(|s| s.strip_prefix("\n\n")) == Some(text),
        (Some(_), None) => false,
        (None, Some(new)) => new == text,
        (None, None) => body(after, "message_tip") == Some(text),
    }
}

// Both the mutation receipt and an independent private read must attest the
// result in the same session. A lost or inconsistent reply never causes a retry.
fn verify(before: &OwnerDocument, action: &Operation, after: &OwnerDocument) -> Result<Option<Uuid>> {
    ensure!(before.live_scope.is_some() && before.live_scope == after.live_scope, OwnerFailure::Unknown);
    let ok = match action {
        Operation::EditRequestInput { request_edit, .. } => {
            let old = before.live.as_ref().and_then(|l| l.request_inputs.as_ref()).ok_or(OwnerFailure::Unknown)?;
            let new = after.live.as_ref().and_then(|l| l.request_inputs.as_ref()).ok_or(OwnerFailure::Unknown)?;
            request_edit.confirmed(old, new)
        }
        Operation::SaveLive { id, text, .. } => before.live.as_ref().zip(after.live.as_ref())
            .is_some_and(|(a, b)| journal_changed(a, b, id.as_deref(), text.as_deref())),
        _ if before.revision.checked_add(1) != Some(after.revision) => false,
        Operation::Add { text } => {
            let (added, previous) = after.notes.split_last().ok_or(OwnerFailure::Unknown)?;
            ensure!(added.text == *text && !added.id.is_nil() && previous.len() == before.notes.len()
                && previous.iter().zip(&before.notes).all(|(a,b)| a.id != added.id && a.id == b.id && a.text == b.text),
                OwnerFailure::Unknown);
            return Ok(Some(added.id));
        }
        Operation::Replace { id, text } => after.notes.iter().any(|n| n.id == *id && n.text == *text),
        Operation::Remove { id } => after.notes.iter().all(|n| n.id != *id),
        Operation::Author { change: Change::EditEntry { id, text, .. } } => after.authored.entries.iter()
            .any(|e| e.id == *id && e.effect == Effect::NextRequest && e.text == *text),
        Operation::Author { change: Change::Delete { id } } => after.authored.entries.iter().all(|e| e.id != *id),
        Operation::Exclude { session_id, origin_id } | Operation::Restore { session_id, origin_id } => {
            let excluded = after.exclusions.iter().any(|e| e.session_id == *session_id && e.origin_id == *origin_id);
            excluded == matches!(action, Operation::Exclude { .. })
        }
        _ => false,
    };
    ensure!(ok, OwnerFailure::Unknown);
    Ok(None)
}

pub(super) fn execute(selection: &Selection, row: &Row<'_>, command: Command) -> Result<Value> {
    let action = operation(selection, row.item, command)?;
    // save_live accepts only the session and the broker's epoch-bound stamp.
    let journal = matches!(action, Operation::SaveLive { .. });
    let request_input = matches!(action, Operation::EditRequestInput { .. });
    let request = OwnerRequest {
        project_id: selection.project, owner: selection.owner.clone(),
        expected_scope: (!journal).then(|| selection.scope.clone()),
        expected_revision: (!journal && !request_input).then_some(selection.document.revision),
        action,
    };
    let receipt = configured_owner_request(&selection.origin, &request)?;
    let added = verify(&selection.document, &request.action, &receipt)?;
    let current = selection.reread().map_err(|_| OwnerFailure::Unknown)?;
    ensure!(verify(&selection.document, &request.action, &current)? == added, OwnerFailure::Unknown);
    if journal {
        ensure!(receipt.live.as_ref().zip(current.live.as_ref()).is_some_and(|(a,b)| a.stamp == b.stamp),
            OwnerFailure::Unknown);
    }
    let mut result = json!({"confirmed":true, "project_id":selection.project, "owner":selection.owner,
        "session_id":selection.scope.session_id, "id":row.id});
    if let Some(id) = added { result["added_id"] = json!(format!("note:{id}")); }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use herdr_trackr::inspection::owner::{LiveEntry, LiveScope, Note};

    #[test]
    fn notebook_append_must_preserve_the_prior_body() {
        let sample = |stamp: &str, text: &str| LiveContext::from_projection(
            "s".into(), stamp.into(), Default::default(),
            vec![LiveEntry { id: "context_notes".into(), label: "notes".into(), text: text.into() }],
            vec![], vec![],
        );
        let old = sample("old", "prior");
        assert!(!journal_changed(&old, &sample("new", "text"), None, Some("text")));
        assert!(!journal_changed(&old, &sample("old", "prior\n\ntext"), None, Some("text")));
        assert!(journal_changed(&old, &sample("new", "prior\n\ntext"), None, Some("text")));
    }

    #[test]
    fn an_added_note_needs_a_new_id_in_the_same_scope_and_revision() {
        let note = Note { id: Uuid::new_v4(), text: "identical".into() };
        let action = Operation::Add { text: note.text.clone() };
        let old = OwnerDocument {
            live_scope: Some(LiveScope { session_id: "s".into(), epoch: Uuid::new_v4() }),
            notes: vec![note.clone()], ..Default::default()
        };
        let mut after = old.clone();
        after.revision += 1;
        after.notes.push(note);
        assert!(verify(&old, &action, &after).is_err());
        let added = Uuid::new_v4();
        after.notes[1].id = added;
        assert_eq!(verify(&old, &action, &after).unwrap(), Some(added));
        after.live_scope.as_mut().unwrap().epoch = Uuid::new_v4();
        assert!(verify(&old, &action, &after).is_err());
    }
}
