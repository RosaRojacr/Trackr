//! Ephemeral, private projection from the selected producer. No row or receipt is a stored policy.
use super::{present, valid_id};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const MAX_REQUEST_TEXT: usize = 256 * 1024;
pub const MAX_REQUEST_MEDIA: usize = 1024 * 1024;

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind { Text, Json, Image, Invariant }
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestEffect { Original, Replaced, Excluded, Protected }
impl RequestEffect {
    pub fn label(self) -> &'static str {
        match self { Self::Original => "original", Self::Replaced => "replaced", Self::Excluded => "excluded", Self::Protected => "protected" }
    }
}
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestAction { Replace, Exclude, Restore }

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Media { pub mime: String, pub data: String }
impl Media {
    pub fn bytes(&self) -> Option<Vec<u8>> {
        if self.byte_len()? > MAX_REQUEST_MEDIA { return None; }
        // STANDARD rejects missing/excess padding, noncanonical tail bits and whitespace.
        let bytes = STANDARD.decode(&self.data).ok()?;
        (crate::task_images::image_mime(&bytes) == Some(self.mime.as_str())).then_some(bytes)
    }
    pub fn byte_len(&self) -> Option<usize> {
        let s = self.data.as_bytes();
        if s.is_empty() || !s.len().is_multiple_of(4) { return None; }
        let pad = usize::from(s.ends_with(b"=")) + usize::from(s.ends_with(b"=="));
        Some(s.len() / 4 * 3 - pad)
    }
    // Frame validation does not need an allocated copy of every attachment. Decode only
    // the signature and padded tail; intermediate complete quartets are pure base64 digits.
    fn valid(&self) -> bool {
        if self.byte_len().is_none_or(|n| n > MAX_REQUEST_MEDIA) { return false; }
        let data = self.data.as_bytes();
        let tail = data.len() - 4;
        if !data[..tail].iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/')) { return false; }
        let mut signature = [0u8;12];
        if STANDARD.decode_slice(&data[tail..], &mut signature).is_err() { return false; }
        STANDARD.decode_slice(&data[..data.len().min(16)], &mut signature).ok()
            .is_some_and(|len| crate::task_images::image_mime(&signature[..len]) == Some(self.mime.as_str()))
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRow {
    pub id: String, pub category: String, pub label: String, pub kind: RequestKind, pub effect: RequestEffect,
    #[serde(default, deserialize_with="present", skip_serializing_if="Option::is_none")] pub text: Option<String>,
    #[serde(default, deserialize_with="present", skip_serializing_if="Option::is_none")] pub media: Option<Media>,
    #[serde(default, deserialize_with="present", skip_serializing_if="Option::is_none")] pub reason: Option<String>,
    /// Content-free, expired override. Restore only discards it; no source is revived.
    #[serde(default, skip_serializing_if="std::ops::Not::not")] pub expired: bool,
}
fn text_ok(s: &str) -> bool {
    s.len() <= MAX_REQUEST_TEXT && !s.chars().any(|c| c.is_control() && !matches!(c,'\n'|'\t'|'\r'))
}
impl RequestRow {
    fn valid(&self) -> bool {
        if !valid_id(&self.id) || !valid_id(&self.category) || !valid_id(&self.label)
            || self.reason.as_deref().is_some_and(|s| !text_ok(s)) { return false; }
        if self.expired {
            // Only fixed public metadata is meaningful after revocation. A stale title/body is not a tombstone.
            return self.kind == RequestKind::Text && self.effect == RequestEffect::Excluded && self.text.is_none() && self.media.is_none()
                && self.category == "request" && self.label == "Expired request edit"
                && self.reason.as_deref() == Some("Restore to discard this expired override");
        }
        if self.effect == RequestEffect::Protected || self.kind == RequestKind::Invariant {
            return self.kind == RequestKind::Invariant && self.effect == RequestEffect::Protected
                && self.reason.as_deref().is_some_and(|s| !s.is_empty()) && self.media.is_none() && self.text.is_none();
        }
        if self.effect == RequestEffect::Excluded { return self.text.is_none() && self.media.is_none(); }
        match self.kind {
            RequestKind::Text | RequestKind::Json => self.media.is_none() && self.text.as_deref().is_some_and(text_ok),
            RequestKind::Image => self.text.is_none() && self.media.as_ref().is_some_and(Media::valid),
            RequestKind::Invariant => false,
        }
    }
    pub fn permits(&self, action: RequestAction) -> bool {
        if self.kind == RequestKind::Invariant { return false; }
        match action {
            RequestAction::Replace | RequestAction::Exclude => matches!(self.effect, RequestEffect::Original | RequestEffect::Replaced),
            RequestAction::Restore => matches!(self.effect, RequestEffect::Excluded | RequestEffect::Replaced),
        }
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptBinding {
    pub path: String, pub row: String,
    #[serde(default, deserialize_with="present", skip_serializing_if="Option::is_none")] pub start: Option<u32>,
    #[serde(default, deserialize_with="present", skip_serializing_if="Option::is_none")] pub end: Option<u32>,
}
impl ReceiptBinding {
    pub fn location(&self) -> std::borrow::Cow<'_,str> {
        match (self.start,self.end) {
            (Some(start),Some(end)) => format!("{} [{start}..{end} UTF-16]",self.path).into(),
            _ => self.path.as_str().into(),
        }
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestReceipt {
    pub id: String,
    pub bindings: Vec<ReceiptBinding>,
    /// Hash of the local final serialization, not a remote acceptance receipt or a write capability.
    #[serde(default, deserialize_with="present", skip_serializing_if="Option::is_none")] pub sha256: Option<String>,
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestInputs {
    pub revision: String, pub rows: Vec<RequestRow>,
    #[serde(default, deserialize_with="present", skip_serializing_if="Option::is_none")] pub receipt: Option<RequestReceipt>,
}
impl RequestInputs {
    pub fn row(&self, id: &str) -> Option<&RequestRow> { self.rows.iter().find(|r| r.id == id) }
    pub(super) fn valid(&self) -> bool { self.valid_rows(false) }
    pub(super) fn valid_observation(&self) -> bool { self.valid_rows(true) }
    fn valid_rows(&self, observed: bool) -> bool {
        if !valid_id(&self.revision) || self.rows.len() > 4096 { return false; }
        let mut rows = HashMap::with_capacity(self.rows.len());
        for row in &self.rows {
            if !row.valid() || observed && row.effect == RequestEffect::Excluded
                || rows.insert(&row.id, (row, false, None)).is_some() { return false; }
        }
        let Some(r) = &self.receipt else { return !observed };
        if !valid_id(&r.id) || r.sha256.as_ref().is_some_and(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
            || observed && (r.sha256.is_none() || r.bindings.is_empty() || r.bindings.len() > 16384) { return false; }
        let mut bound = 0;
        for b in &r.bindings {
            let Some((row, seen, utf16_len)) = rows.get_mut(&b.row) else { return false };
            if b.path.len() > 4096 || b.path.chars().any(char::is_control)
                || !(b.start.is_none() && b.end.is_none() || b.start.zip(b.end).is_some_and(|(s,e)| s <= e)) { return false; }
            if observed {
                if !b.path.starts_with('/') { return false; }
                if let Some((start,end)) = b.start.zip(b.end) {
                    // Offsets are relative to the emitted field, not the source.
                    // Protected spans carry no bytes against which to check length.
                    match row.kind {
                        RequestKind::Text => {
                            let Some(text) = &row.text else { return false };
                            if (end-start) as usize != *utf16_len.get_or_insert_with(|| text.encode_utf16().count()) { return false; }
                        }
                        RequestKind::Invariant => (),
                        _ => return false,
                    }
                }
                if !*seen { *seen = true; bound += 1; }
            }
        }
        !observed || bound == rows.len()
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestEdit {
    pub revision: String, pub id: String, pub action: RequestAction,
    #[serde(default, deserialize_with="present", skip_serializing_if="Option::is_none")] pub text: Option<String>,
    #[serde(default, deserialize_with="present", skip_serializing_if="Option::is_none")] pub media: Option<Media>,
}
impl RequestEdit {
    pub(super) fn valid(&self) -> bool {
        valid_id(&self.id) && valid_id(&self.revision) && match (self.action, &self.text, &self.media) {
            (RequestAction::Replace, Some(s), None) => text_ok(s),
            (RequestAction::Replace, None, Some(m)) => m.valid(),
            (RequestAction::Exclude | RequestAction::Restore, None, None) => true,
            _ => false,
        }
    }
    /// Native scope, stamp and revision are independently checked on both sides of the socket.
    pub fn allowed(&self, inputs: &RequestInputs) -> bool {
        self.revision == inputs.revision && inputs.row(&self.id).is_some_and(|r| r.permits(self.action) && match self.action {
            RequestAction::Replace if r.kind == RequestKind::Image => self.media.is_some() && self.media != r.media && self.text.is_none(),
            RequestAction::Replace => self.text.is_some() && self.text != r.text && self.media.is_none(),
            _ => self.media.is_none() && self.text.is_none(),
        })
    }
    pub fn confirmed(&self, before: &RequestInputs, after: &RequestInputs) -> bool {
        if !self.allowed(before) || before.revision == after.revision { return false; }
        if before.row(&self.id).is_some_and(|r| r.expired) {
            return self.action == RequestAction::Restore && after.row(&self.id).is_none();
        }
        before.row(&self.id).zip(after.row(&self.id)).is_some_and(|(a,b)| !b.expired && a.kind == b.kind && match self.action {
            RequestAction::Replace => b.effect == RequestEffect::Replaced && b.media == self.media && b.text == self.text,
            RequestAction::Exclude => b.effect == RequestEffect::Excluded && b.media.is_none() && b.text.is_none(),
            RequestAction::Restore => b.effect == RequestEffect::Original,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_override_has_no_old_source_and_only_its_disappearance_confirms_restore() {
        let mut old: RequestInputs = serde_json::from_value(serde_json::json!({"revision":"before","rows":[{
            "id":"origin","kind":"text","effect":"excluded","expired":true,"category":"request","label":"Expired request edit",
            "reason":"Restore to discard this expired override"
        }]})).unwrap();
        let mut after = RequestInputs { revision:"before".into(), rows:vec![], receipt:None };
        let restore = RequestEdit { revision:"before".into(), id:"origin".into(), action:RequestAction::Restore, media:None,text:None };
        assert!(old.valid() && restore.allowed(&old));
        assert!(!restore.confirmed(&old,&after)); // no revision advance
        after.revision = "after".into();
        assert!(restore.confirmed(&old,&after));
        after.rows = old.rows.clone();
        assert!(!restore.confirmed(&old,&after)); // tombstone still exists
        for action in [RequestAction::Replace, RequestAction::Exclude] {
            assert!(!old.rows[0].permits(action));
        }
        old.rows[0].label = "Revoked title".into();
        assert!(!old.valid());
    }
}
