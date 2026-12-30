//! An unfocused editor keeps its input, undo history and original write guard.
//! Only a verified receipt can advance another draft's revision.
use super::*;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Drafts {
    parked: BTreeMap<Target, Draft>,
    // Number of confirmed writes, never the number submitted.
    saving: Option<usize>,
}

struct Draft {
    mode: Mode,
    form: Option<Form>,
    editor: Editor,
    blocked: bool,
}

impl Draft {
    fn writable(&self, panel: &Panel) -> bool {
        if self.blocked { return false; }
        match &self.mode {
            Mode::Edit(_) => !self.editor.input.text.trim().is_empty(),
            Mode::Request(d) => !panel.locked() && panel.doc.as_ref().is_some_and(|doc| d.current(doc)),
            Mode::Stored => !panel.stored_locked() && self.form.as_ref().zip(panel.doc.as_ref())
                .is_some_and(|(f,doc)| f.revision == doc.revision && f.scope == doc.live_scope && f.valid(doc, Some(&self.editor))),
            _ => false,
        }
    }
}

impl Panel {
    pub(in super::super) fn parked_text(&self, target: &Target) -> Option<&str> {
        self.drafts.parked.get(target).map(|d| d.editor.input.text.as_str())
    }
    pub(super) fn edited_descendant(&self, category: Uuid) -> bool {
        let Some(doc) = &self.doc else { return false };
        self.drafts.parked.keys().any(|target| {
            let Target::Entry(id) = target else { return false };
            let parent = doc.authored.entries.iter().find(|e| e.id == *id).and_then(|e| e.parent_id);
            std::iter::successors(parent, |id| doc.authored.categories.iter().find(|c| c.id == *id)?.parent_id)
                .any(|id| id == category)
        })
    }
    pub(super) fn edited_request_category(&self, category: &str) -> bool {
        self.drafts.parked.keys().any(|target| matches!(target, Target::Request(_,id)
            if self.request_row(id).is_some_and(|r| r.category == category)))
    }
    pub(in super::super) fn edit_count(&self) -> usize {
        self.drafts.parked.len() + usize::from(self.inline_changed())
    }
    pub(in super::super) fn saving_all(&self) -> bool { self.drafts.saving.is_some() }
    pub(in super::super) fn can_blur(&self) -> bool {
        self.inline() && !self.writing() && !self.saving_all() && !matches!(self.resolution, Resolution::Reading { .. } | Resolution::Choosing { .. })
    }
    pub(in super::super) fn park_inline(&mut self) -> bool {
        if !self.can_blur() { return false; }
        if !self.inline_changed() { self.leave_inline(); return true; }
        let target = match &self.mode {
            Mode::Request(d) => Target::Request(d.scope.epoch, d.id.clone()),
            Mode::Edit(t) => Target::Live(t.id.clone().expect("inline live entry")),
            Mode::Stored => self.form.as_ref().unwrap().target.clone(),
            _ => return false,
        };
        let draft = Draft {
            mode: std::mem::replace(&mut self.mode, Mode::Read), form: self.form.take(),
            editor: self.editor.take().unwrap(), blocked: std::mem::take(&mut self.draft_blocked),
        };
        self.drafts.parked.insert(target, draft);
        self.resolution = Resolution::Idle;
        self.focus = None;
        self.controls.clear(); self.hits.clear(); self.message.clear();
        true
    }
    pub(super) fn resume_draft(&mut self, target: &Target) -> bool {
        if !self.can_leave() { return false; }
        let Some(draft) = self.drafts.parked.remove(target) else { return false };
        self.mode = draft.mode;
        self.form = draft.form;
        self.editor = Some(draft.editor);
        self.draft_blocked = draft.blocked;
        self.focus = None;
        self.message.clear();
        if self.draft_blocked { self.message = "The original changed or the save wasn’t confirmed. Copy or discard your edit before reopening.".into(); }
        true
    }
    pub(in super::super) fn can_save_parked(&self, target: &Target) -> bool {
        self.can_leave() && self.drafts.parked.get(target).is_some_and(|d| d.writable(self))
    }
    pub(in super::super) fn save_parked(&mut self, target: &Target, formatted: bool) {
        if self.can_save_parked(target) && self.resume_draft(target) {
            self.formatted = formatted;
            self.save_text();
        }
    }
    pub(in super::super) fn discard_parked(&mut self, target: &Target) {
        if self.can_leave() { self.drafts.parked.remove(target); }
    }
    pub(in super::super) fn can_discard_all(&self) -> bool {
        (self.can_leave() || self.can_blur()) && self.edit_count() > 0
    }
    pub(in super::super) fn discard_all(&mut self) {
        if !self.can_discard_all() { return; }
        self.drafts.parked.clear();
        if self.inline() { self.leave_inline(); }
        self.message = "Discarded all unsaved context edits.".into();
    }
    pub(in super::super) fn can_save_all(&self) -> bool {
        self.can_discard_all() && (!self.inline_changed() || self.can_save_text())
            && self.drafts.parked.values().all(|d| d.writable(self))
    }
    pub(in super::super) fn save_all(&mut self, formatted: bool) {
        if !self.can_save_all() { return; }
        if self.inline() && !self.park_inline() { return; }
        self.formatted = formatted;
        self.drafts.saving = Some(0);
        self.next_edit();
    }
    fn next_edit(&mut self) {
        let Some(saved) = self.drafts.saving else { return };
        // Request inventory can change when editing a journal tip. Apply its
        // individually authorized rows before native and stored edits.
        let next = self.drafts.parked.keys().min_by_key(|t| match t {
            Target::Request(..) => 0, Target::Live(_) => 1, _ => 2,
        }).cloned();
        let Some(target) = next else {
            self.drafts.saving = None;
            self.message = format!("All context edits saved ({saved}).");
            return;
        };
        self.select_after = Some(target.clone());
        self.tree_dirty = true;
        if self.can_save_parked(&target) && self.resume_draft(&target) {
            self.save_text();
            if self.pending.is_some() { return; }
        }
        self.stop_batch();
    }
    pub(super) fn stop_batch(&mut self) {
        if let Some(saved) = self.drafts.saving.take() {
            self.message = format!("Save all stopped after {saved} confirmed saves. {}", self.message);
        }
    }
    pub(super) fn advance_batch(&mut self) {
        if let Some(saved) = &mut self.drafts.saving {
            *saved += 1;
            self.next_edit();
        }
    }
    pub(super) fn drop_request_drafts(&mut self) {
        self.drafts.parked.retain(|t,_| !matches!(t, Target::Request(..)));
    }
    /// Request grants expire on a new sample. A confirmed local mutation may
    /// advance the grant only for an identical, still-authorized sibling row.
    pub(super) fn reconcile_drafts(&mut self, doc: &OwnerDocument, write: bool, sampled: bool) -> bool {
        let Some(old) = self.doc.as_ref() else { return false };
        let stored_receipt = write && self.mode == Mode::Stored;
        let before = self.drafts.parked.len();
        self.drafts.parked.retain(|target, draft| {
            if old.live_scope != doc.live_scope { return false; }
            match &mut draft.mode {
                Mode::Request(d) => {
                    if !sampled || doc.request_observation.is_some() { return false; }
                    if d.current(doc) { return true; }
                    if !write || !d.current(old) || doc.connected != Some(true) { return false; }
                    let Some(live) = &doc.live else { return false };
                    let Some(inputs) = &live.request_inputs else { return false };
                    let prior = old.live.as_ref().and_then(|l| l.request_inputs.as_ref()).and_then(|i| i.row(&d.id));
                    if !inputs.row(&d.id).is_some_and(|r| Some(r) == prior && r.permits(d.action)) { return false; }
                    d.stamp.clone_from(&live.stamp);
                    d.revision.clone_from(&inputs.revision);
                }
                Mode::Stored => {
                    let f = draft.form.as_mut().unwrap();
                    if f.revision != doc.revision {
                        let unchanged = match target {
                            Target::Entry(id) => old.authored.entries.iter().find(|e| e.id == *id).is_some_and(|e|
                                doc.authored.entries.iter().any(|n| n.id == *id && e.text == n.text && e.effect == n.effect)),
                            Target::Note(id) => old.notes.iter().find(|e| e.id == *id).is_some_and(|e|
                                doc.notes.iter().any(|n| n.id == *id && e.text == n.text)),
                            _ => false,
                        };
                        if stored_receipt && f.revision == old.revision && unchanged {
                            f.revision = doc.revision;
                        } else { draft.blocked = true; }
                    }
                }
                Mode::Edit(t) => {
                    return doc.live.as_ref().is_some_and(|l| l.edit_guards.iter().any(|g| Some(&g.id) == t.id.as_ref() && g.fence == t.fence));
                }
                _ => unreachable!(),
            }
            true
        });
        before != self.drafts.parked.len()
    }
}
