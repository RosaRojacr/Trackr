use std::{borrow::Cow, collections::HashSet};

use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use herdr_trackr::inspection::owner::{
    EditGuard, LiveContext, LiveEntry, Note, RequestAction, RequestEffect, RequestRow,
    authored::{Effect, Entry},
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::target::Selection;

pub(super) struct Row<'a> {
    pub id: Cow<'a, str>,
    pub item: Item<'a>,
}

#[derive(Clone, Copy, Serialize)]
pub(super) enum Item<'a> {
    Request(&'a RequestRow),
    Live(&'a LiveEntry, &'a EditGuard),
    LiveAdd(&'a EditGuard),
    Note(&'a Note),
    NoteAdd,
    Authored(&'a Entry),
    Origin { id: &'a str, text: Option<&'a str> },
}

impl Selection {
    pub(super) fn writable(&self) -> Option<&LiveContext> {
        self.document.live.as_ref().filter(|l| !l.stamp.starts_with("read:"))
    }

    pub(super) fn rows(&self) -> Result<Vec<Row<'_>>> {
        let mut rows = Vec::new();
        if let Some(live) = self.writable() {
            // Only the live projection can grant edits. Never join these rows
            // to the loaded snapshot or to a historical request_observation.
            if let Some(inputs) = &live.request_inputs {
                for row in &inputs.rows {
                    if row.effect != RequestEffect::Protected {
                        rows.push(Row { id: Cow::Borrowed(&row.id), item: Item::Request(row) });
                    }
                }
            }
            for guard in &live.edit_guards {
                let item = if guard.id == "add" {
                    Item::LiveAdd(guard)
                } else if let Some(entry) = live.entries.iter().find(|e| e.id == guard.id) {
                    Item::Live(entry, guard)
                } else {
                    continue;
                };
                rows.push(Row { id: format!("live:{}", guard.id).into(), item });
            }
        }
        rows.push(Row { id: Cow::Borrowed("note:add"), item: Item::NoteAdd });
        for note in &self.document.notes {
            rows.push(Row { id: format!("note:{}", note.id).into(), item: Item::Note(note) });
        }
        for entry in &self.document.authored.entries {
            if entry.effect == Effect::NextRequest {
                rows.push(Row { id: format!("authored:{}", entry.id).into(), item: Item::Authored(entry) });
            }
        }
        let mut excluded = HashSet::new();
        for exclusion in &self.document.exclusions {
            if exclusion.session_id != self.scope.session_id { continue; }
            let id = exclusion.origin_id.as_str();
            excluded.insert(id);
            rows.push(Row { id: format!("origin:{id}").into(), item: Item::Origin { id, text: None } });
        }
        for origin in &self.document.origins {
            if origin.session_id != self.scope.session_id || excluded.contains(origin.origin_id.as_str()) { continue; }
            let id = origin.origin_id.as_str();
            rows.push(Row { id: format!("origin:{id}").into(), item: Item::Origin { id, text: Some(&origin.text) } });
        }
        let mut seen = HashSet::with_capacity(rows.len());
        ensure!(rows.iter().all(|r| seen.insert(r.id.as_ref())), "Ambiguous input IDs; no operation permitted");
        Ok(rows)
    }
}

impl Row<'_> {
    // An agent's next tool call itself changes the request inventory. Bind
    // the exact host-issued target and its complete state, not unrelated rows.
    // The broker still CASes the sampled stamp + request revision at dispatch.
    // The digest is an equality witness only, never a credential or selector.
    pub fn guard(&self, selection: &Selection) -> Result<String> {
        let revision = match self.item {
            Item::Request(_) | Item::Live(..) | Item::LiveAdd(_) => None,
            _ => Some(selection.document.revision),
        };
        let mut digest = Sha256::new();
        serde_json::to_writer(&mut digest, &("trackr.inputs/1", &selection.origin, selection.project,
            &selection.owner, &selection.scope, revision, &self.id, self.item))?;
        Ok(URL_SAFE_NO_PAD.encode(digest.finalize()))
    }

    pub fn describe(&self, selection: &Selection) -> Result<Value> {
        let mut result = match self.item {
            Item::Request(r) => {
                let mut actions = Vec::with_capacity(4);
                if r.text.is_some() || r.media.is_some() { actions.push("show"); }
                if r.permits(RequestAction::Replace) { actions.push("replace"); }
                if r.permits(RequestAction::Exclude) { actions.push("exclude"); }
                if r.permits(RequestAction::Restore) { actions.push("restore"); }
                json!({"source":"request", "category":r.category, "label":r.label, "kind":r.kind,
                    "effect":r.effect, "expired":r.expired, "actions":actions})
            }
            Item::Live(entry, _) => json!({"source":"live", "label":entry.label, "actions":["show","replace","remove"]}),
            Item::LiveAdd(_) => json!({"source":"live", "actions":["add"]}),
            Item::Note(_) => json!({"source":"note", "actions":["show","replace","remove"]}),
            Item::NoteAdd => json!({"source":"note", "actions":["add"]}),
            Item::Authored(entry) => json!({"source":"authored", "label":entry.name, "actions":["show","replace","remove"]}),
            Item::Origin { text: Some(_), .. } => json!({"source":"origin", "actions":["show","exclude"]}),
            Item::Origin { text: None, .. } => json!({"source":"origin", "actions":["restore"]}),
        };
        result["id"] = json!(self.id);
        result["guard"] = json!(self.guard(selection)?);
        Ok(result)
    }

    pub fn show(&self) -> Result<Value> {
        let text = match self.item {
            Item::Request(r) => {
                if let Some(media) = &r.media { return Ok(json!({"id":self.id, "media":media})); }
                r.text.as_deref()
            }
            Item::Live(entry, _) => Some(entry.text.as_str()),
            Item::Note(note) => Some(note.text.as_str()),
            Item::Authored(entry) => Some(entry.text.as_str()),
            Item::Origin { text, .. } => text,
            _ => None,
        };
        ensure!(text.is_some(), "This input has no readable body");
        Ok(json!({"id":self.id, "text":text}))
    }
}
