//! Owner-scoped authoring in the Context paper. Native and durable writes have
//! different identities, different CAS guards, and different readback receipts.
use super::*;
use herdr_trackr::{context_client::{OwnerFailure, configured_owner_request}, inspection::owner::{
    LiveContext, MAX_LIVE_BYTES, Operation, OwnerDocument, OwnerKey, OwnerRequest,
}};
use std::{sync::mpsc::{self, Receiver, TryRecvError}, time::{Duration, Instant}};
use working::editor::{Editor, control};
use herdr_trackr::inspection::owner::{LiveScope, MAX_NOTE_BYTES, authored::{Change, Effect}};
use herdr_trackr::inspection::owner::{Media, RequestAction, RequestEdit, RequestEffect, RequestKind, RequestRow, MAX_REQUEST_MEDIA, MAX_REQUEST_TEXT};

mod surface;
mod drafts;
mod dialog;
mod paper;
mod request;
use request::RequestDraft;
pub(super) use request::kind_label;
use paper::{Form, Intent};
#[cfg(test)] mod tests;
#[cfg(test)] mod recovery;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Target {
    Session, Root, BuiltinCategory(&'static str), Category(Uuid), Entry(Uuid), Live(String), Add, Note(Uuid),
    Request(Uuid, String),
    RequestRoot, RequestGroup,
    Origin(String, String), Exclusion(String, String), Generated,
}

#[derive(PartialEq)]
struct LiveTarget { session_id: String, stamp: String, id: Option<String>, category_stamp: String, fence: String }
impl LiveTarget {
    fn new(live: &LiveContext, id: Option<&str>) -> Option<Self> {
        let guard = live.edit_guards.iter().find(|g| g.id == id.unwrap_or("add"))?;
        Some(Self { session_id: live.session_id.clone(), stamp: live.stamp.clone(), id: id.map(str::to_owned),
            category_stamp: guard.category_stamp.clone(), fence: guard.fence.clone() })
    }
    fn change(&self, text: Option<&str>) -> Operation {
        Operation::SaveLive { session_id: self.session_id.clone(), stamp: self.stamp.clone(),
            id: self.id.clone(), text: text.map(str::to_owned) }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Action { Save, Cancel, Confirm, Overwrite, DiscardConflict }
#[derive(PartialEq)]
enum Mode { Read, Edit(LiveTarget), RemoveLive(LiveTarget), Request(RequestDraft), Stored }

// Only a definite CAS rejection can arm a second write. A transport error never does.
#[derive(Default)]
enum Resolution {
    #[default]
    Idle,
    Reading { next: Submission },
    Retried,
    Choosing { shown_category: String },
}

#[derive(Clone, Copy)]
enum Submission { Save, Overwrite, AfterRejection { retry: bool } }

struct Pending { reply: Reply, write: bool }

const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Default)]
struct ReadRecovery {
    misses: u8,
    // The projection itself moves into the inspector, so the empty snapshot
    // left in Panel::doc cannot tell us whether the reader received any rows.
    empty_projection: bool,
}

pub(super) type Reply = Receiver<anyhow::Result<OwnerDocument>>;

fn dispatch(api: &str, request: impl std::borrow::Borrow<OwnerRequest> + Send + 'static) -> Reply {
    let api = api.to_owned();
    let (tx, reply) = mpsc::sync_channel(1);
    std::thread::spawn(move || { let _ = tx.send(configured_owner_request(&api, request.borrow())); });
    reply
}

#[derive(PartialEq)]
pub(super) struct PresetGuard {
    pub(super) target: PresetTarget,
    project: Uuid, owner: OwnerKey, epoch: Uuid, session: String, stamp: String, revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PresetTarget { Session, Root, Category(Uuid) }
impl PresetTarget {
    pub(super) fn category(self) -> bool { self != Self::Session }
    pub(super) fn collection(self) -> &'static str { if self.category() { "CategoryPresets" } else { "ContextPresets" } }
}

pub(super) enum PresetCommand { List, Save(String), Load(String) }

pub(super) const IN_FLIGHT: &str = "In-flight request · read-only · no provider acknowledgement";
const OBSERVED_READ_ONLY: &str = "This request is read-only. Wait until the agent is idle to edit its inputs.";

pub(super) struct Panel {
    api: String,
    trusted_login: bool,
    target: Option<(Uuid, OwnerKey)>,
    // Every receiver belongs to one panel. Switching owner/occupancy drops the receiver and its contents.
    pending: Option<Pending>,
    refresh_at: Option<Instant>,
    recovery: ReadRecovery,
    doc: Option<OwnerDocument>,
    mode: Mode,
    stale: bool,
    owner_stale: bool,
    draft_blocked: bool,
    resolution: Resolution,
    fresh_snapshot: bool,
    reset_observation_reader: bool,
    verified_ms: Option<u64>,
    read_status: String,
    message: String,
    tree_dirty: bool,
    select_after: Option<Target>,
    form: Option<Form>,
    formatted: bool,
    editor: Option<Editor>,
    drafts: drafts::Drafts,
    hits: Vec<(Rect, Action)>,
    preview: Option<request::Preview>,
    submitted: Option<std::sync::Arc<OwnerRequest>>,
    focus: Option<Action>,
    controls: Vec<(Rect, paper::Control)>,
}

impl Panel {
    pub(super) fn new(owner: &Owner, api: &str) -> Self {
        let target = match owner {
            Owner::Managed(p, id) => Some((*p, OwnerKey::Managed { agent_id: *id })),
            Owner::Native(k) if k.durable_id.is_some() && !k.agent_id.is_empty() => k.occupancy_id.filter(|id| !id.is_nil())
                .map(|occupancy_id| (k.project, OwnerKey::Native { agent_id: k.agent_id.clone(), occupancy_id })),
            _ => None,
        };
        Self { api: api.into(), target, pending: None, refresh_at: Some(Instant::now()), doc: None,
            recovery: ReadRecovery::default(),
            trusted_login: std::env::var_os("TRACKR_CONTEXT_TRUSTED_LOCAL_SOCKET").is_some(),
            mode: Mode::Read, stale: false, draft_blocked: false, fresh_snapshot: false, verified_ms: None,
            owner_stale: false,
            reset_observation_reader: false,
            resolution: Resolution::Idle,
            read_status: "Checking for live context…".into(), message: String::new(),
            tree_dirty: true, select_after: None, form: None, formatted: false,
            editor: None, drafts: drafts::Drafts::default(), preview: None, submitted: None, hits: Vec::new(), controls: Vec::new(), focus: None }
    }
    pub(super) fn clear(&mut self) {
        self.pending = None;
        self.drafts = drafts::Drafts::default();
        self.recovery = ReadRecovery::default();
        self.reset_observation_reader |= self.observing();
        self.doc = None;
        self.editor = None;
        self.preview = None;
        self.submitted = None;
        self.tree_dirty = true;
        self.select_after = None;
        self.form = None;
        self.controls.clear();
        self.mode = Mode::Read;
        self.stale = false;
        self.owner_stale = false;
        self.draft_blocked = false;
        self.resolution = Resolution::Idle;
        self.fresh_snapshot = false;
        self.verified_ms = None;
        self.read_status = "Live context unavailable".into();
        self.focus = None;
        self.hits.clear();
        self.message.clear();
        self.refresh_at = Some(Instant::now());
    }
    pub(super) fn kind(&self) -> &'static str {
        if matches!(self.target, Some((_, OwnerKey::Managed { .. }))) { "Managed agent" } else { "Native session" }
    }
    pub(super) fn connection(&self) -> &'static str {
        if self.observing() { return "Request in flight"; }
        if self.stale { return "Last verified"; }
        if self.future_only() { return "Busy · future inputs"; }
        match self.doc.as_ref() {
            Some(d) if d.live.is_some() => "Live · idle",
            Some(_) => "No live context", None => "Unknown",
        }
    }
    pub(super) fn revision(&self) -> Option<u64> { Some(self.doc.as_ref()?.revision) }
    pub(super) fn policy_revision(&self) -> Option<u64> { Some(self.doc.as_ref()?.policy_revision) }
    pub(super) fn applied_revision(&self) -> Option<u64> { self.doc.as_ref()?.applied_revision }
    pub(super) fn document(&self) -> Option<&OwnerDocument> { self.doc.as_ref() }
    pub(super) fn observing(&self) -> bool { self.doc.as_ref().is_some_and(|d| d.request_observation.is_some()) }
    pub(super) fn future_only(&self) -> bool {
        self.live().and_then(|l| l.request_inputs.as_ref()).is_some_and(|i| i.revision.starts_with("future:"))
    }
    pub(super) fn feedback(&self) -> &str { &self.message }
    pub(super) fn take_selection(&mut self) -> Option<Target> { self.select_after.take() }
    pub(super) fn can_leave(&self) -> bool { self.mode == Mode::Read && !self.pending.as_ref().is_some_and(|p| p.write) }
    fn writable_sample(&self) -> Option<(&OwnerKey, Uuid, Uuid, &LiveContext)> {
        if self.api.is_empty() || self.stale || self.observing() { return None; }
        let (project, owner) = self.target.as_ref()?;
        let document = self.doc.as_ref()?;
        let scope = document.live_scope.as_ref()?;
        let live = document.live.as_ref()?;
        (document.connected == Some(true) && !scope.epoch.is_nil() && !live.stamp.is_empty() && !live.stamp.starts_with("read:")
            && !live.session_id.is_empty() && scope.session_id == live.session_id)
            .then_some((owner, *project, scope.epoch, live))
    }
    pub(super) fn editable_inputs(&self) -> Option<&herdr_trackr::inspection::owner::RequestInputs> {
        self.writable_sample()?.3.request_inputs.as_ref()
    }
    fn preset_sample(&self) -> Option<(&OwnerKey, Uuid, Uuid, &LiveContext)> {
        if self.future_only() || !self.can_leave() || self.draft_blocked { return None; }
        self.writable_sample()
    }
    fn preset_present(&self, target: PresetTarget) -> bool {
        match target {
            PresetTarget::Category(id) => self.doc.as_ref().is_some_and(|d| d.authored.categories.iter().any(|c| c.id == id)),
            _ => true,
        }
    }
    pub(super) fn preset_available(&self, target: PresetTarget) -> bool {
        self.preset_sample().is_some() && self.preset_present(target)
    }
    pub(super) fn pin_preset(&self, target: PresetTarget) -> Option<PresetGuard> {
        let (owner, project, epoch, live) = self.preset_sample()?;
        if !self.preset_present(target) { return None; }
        Some(PresetGuard { target, project, owner: owner.clone(), epoch, session: live.session_id.clone(), stamp: live.stamp.clone(), revision: self.revision()? })
    }
    pub(super) fn preset_current(&self, guard: &PresetGuard) -> bool {
        self.preset_sample().is_some_and(|(owner, project, epoch, live)| owner == &guard.owner
            && project == guard.project && epoch == guard.epoch && live.session_id == guard.session && live.stamp == guard.stamp)
            && self.revision() == Some(guard.revision) && self.preset_present(guard.target)
    }
    fn preset_envelope(&self, guard: &PresetGuard, command: PresetCommand) -> anyhow::Result<OwnerRequest> {
        use herdr_trackr::inspection::owner::CategoryDestination;
        use PresetTarget::{Category, Root, Session};
        if !self.preset_current(guard) { return Err(OwnerFailure::Conflict.into()); }
        let mutating = !matches!(command, PresetCommand::List);
        let action = match (guard.target, command) {
            (Session, PresetCommand::List) => Operation::ListPresets,
            (_, PresetCommand::List) => Operation::ListCategoryPresets,
            (Session, PresetCommand::Save(name)) => Operation::SavePreset { name, session_id: guard.session.clone(), stamp: guard.stamp.clone() },
            (Session, PresetCommand::Load(name)) => Operation::LoadPreset { name, session_id: guard.session.clone(), stamp: guard.stamp.clone() },
            (Category(category_id), PresetCommand::Save(name)) => Operation::SaveCategoryPreset { name, category_id, session_id: guard.session.clone(), stamp: guard.stamp.clone() },
            (Root, PresetCommand::Save(_)) => return Err(OwnerFailure::Invalid.into()),
            (target, PresetCommand::Load(name)) => Operation::LoadCategoryPreset {
                name, destination: match target { Category(id) => CategoryDestination::Category { id }, Root => CategoryDestination::Root, Session => unreachable!() },
                session_id: guard.session.clone(), stamp: guard.stamp.clone(),
            },
        };
        let expected_scope = (mutating && guard.target.category()).then(|| LiveScope { epoch: guard.epoch, session_id: guard.session.clone() });
        Ok(OwnerRequest { project_id: guard.project, owner: guard.owner.clone(), expected_revision: mutating.then_some(guard.revision), expected_scope, action })
    }
    pub(super) fn preset_request(&self, guard: &PresetGuard, command: PresetCommand) -> anyhow::Result<Reply> {
        Ok(dispatch(&self.api, self.preset_envelope(guard, command)?))
    }
    pub(super) fn reread_preset(&mut self, denied: bool) {
        if denied { self.clear(); }
        // Drop a pre-operation read. Neither a preset receipt nor a cached "unchanged"
        // confirmation is a readback of the context now loaded in OMP.
        self.pending = None;
        self.stale = true;
        self.update_status();
        self.request(Operation::Read);
    }
    pub(super) fn due(&self) -> bool {
        self.pending.is_some() || self.refresh_at.is_some_and(|at| Instant::now() >= at)
    }
    fn retry_sample(&mut self) {
        // The first C read can race an outstanding one-shot sample or an
        // active turn. Back off to the normal cadence if it stays unavailable.
        let delay = Duration::from_millis(500 << self.recovery.misses.min(4));
        self.recovery.misses = self.recovery.misses.saturating_add(1);
        self.refresh_at = Some(Instant::now() + delay.min(SAMPLE_INTERVAL));
    }
    fn next_read(&self) -> Operation {
        // A failed conditional read needs a fresh owner-checked projection,
        // not another confirmation of a cursor the reader cannot use.
        if self.recovery.misses == 0 && !self.recovery.empty_projection
            && let Some(live) = self.live() && let Some(scope) = self.doc.as_ref().and_then(|d| d.live_scope.as_ref()) {
            Operation::ReadSince { session_id: live.session_id.clone(), stamp: live.stamp.clone(), epoch: scope.epoch }
        } else { Operation::Read }
    }
    pub(super) fn refresh(&mut self) { self.request(self.next_read()); }
    fn writing(&self) -> bool { self.pending.as_ref().is_some_and(|p| p.write) }
    fn locked(&self) -> bool { self.stale || self.draft_blocked || self.observing() }
    pub(super) fn stored_locked(&self) -> bool { self.owner_stale || self.draft_blocked }
    fn paper_locked(&self) -> bool {
        if self.mode == Mode::Stored {
            self.stored_locked() || self.locked() && self.form.as_ref().is_some_and(|f| f.intent.origin_scoped())
        } else {
            self.locked()
        }
    }
    pub(super) fn conflict_open(&self) -> bool { matches!(self.resolution, Resolution::Choosing { .. }) }
    pub(super) fn status(&self) -> &str { &self.read_status }
    fn request(&mut self, action: Operation) {
        let write = !matches!(action, Operation::Read | Operation::ReadSince { .. });
        if self.writing() || (!write && self.pending.is_some()) || (write && self.paper_locked()) { return; }
        // A CAS edit may supersede an in-flight read, never another write.
        if write { self.pending = None; }
        let expected_revision = match &action {
            Operation::Read | Operation::ReadSince { .. } | Operation::SaveLive { .. } | Operation::EditRequestInput { .. } => None,
            _ => { let Some(form) = self.form.as_ref() else { return; }; Some(form.revision) }
        };
        self.refresh_at = None;
        let Some((project_id, owner)) = &self.target else {
            self.read_status = "Live context unavailable. Trackr couldn’t verify the workspace and agent pane.".into();
            self.message.clone_from(&self.read_status); return;
        };
        if self.api.is_empty() {
            self.read_status = "Live context unavailable. The operator backend isn’t configured.".into();
            self.message.clone_from(&self.read_status); return;
        }
        let expected_scope = if matches!(action, Operation::EditRequestInput { .. }) {
            match &self.mode { Mode::Request(d) => Some(d.scope.clone()), _ => return }
        } else { expected_revision.and_then(|_| self.form.as_ref()?.scope.clone()) };
        let request = OwnerRequest { project_id: *project_id, owner: owner.clone(), expected_revision, expected_scope, action };
        let reply = if matches!(request.action, Operation::EditRequestInput { .. }) {
            let shared = std::sync::Arc::new(request);
            self.submitted = Some(shared.clone());
            dispatch(&self.api, shared)
        } else { dispatch(&self.api, request) };
        self.pending = Some(Pending { reply, write });
    }
    pub(super) fn poll(&mut self) {
        let Some(pending) = &self.pending else {
            if self.due() { self.refresh(); }
            return;
        };
        let result = match pending.reply.try_recv() {
            Ok(r) => r, Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("Operator request interrupted")),
        };
        let write = pending.write;
        self.pending = None;
        self.finish(result, write);
    }
    fn finish(&mut self, result: anyhow::Result<OwnerDocument>, write: bool) {
        self.refresh_at = Some(Instant::now() + SAMPLE_INTERVAL);
        let submitted = self.submitted.take();
        let old_scope = self.doc.as_ref().and_then(|d| d.live_scope.as_ref());
        let result = result.and_then(|doc| {
            let scope = doc.live_scope.as_ref();
            let same = scope.zip(old_scope).is_some_and(|(a,b)| a.epoch == b.epoch && a.session_id == b.session_id);
            if (write && old_scope.is_some() && scope.is_some() && !same)
                || doc.live.as_ref().is_some_and(|l| !scope.is_some_and(|s| s.session_id == l.session_id))
                || doc.request_observation.as_ref().is_some_and(|o| write || doc.live.is_some() || doc.live_unchanged
                    || doc.connected != Some(true) || !scope.is_some_and(|s| !s.epoch.is_nil()
                        && !s.session_id.is_empty() && s.session_id == o.session_id) || o.request_inputs.receipt.is_none())
                || (doc.live_unchanged && (!same || write || self.live().is_none() || doc.live.is_some())) {
                return Err(OwnerFailure::Denied.into());
            }
            if doc.live.as_ref().is_some_and(|live|
                live.snapshot.entries.iter().any(|e| e.truncated || runtime::group(&e.category).is_none())
                || live.snapshot.categories.iter().any(|c| runtime::group(&c.id).is_none())
                || live.snapshot.local_sources.iter().any(|s| runtime::group(&s.category).is_none())) {
                let error = if old_scope.is_some() && !same { OwnerFailure::Denied } else { OwnerFailure::Unavailable };
                return Err(error.into());
            }
            let selected = if write {
                match &self.mode {
                    Mode::Edit(t) | Mode::RemoveLive(t) => {
                        if !same || !doc.live.as_ref().is_some_and(|l| {
                            if l.session_id != t.session_id || l.stamp == t.stamp { return false; }
                            let Some(id) = &t.id else { return true }; // Add has no returned target ID.
                            let row = l.entries.iter().find(|e| e.id == *id);
                            match &self.mode {
                                Mode::Edit(_) => row.zip(self.editor.as_ref()).is_some_and(|(r,e)| r.text == e.input.text),
                                Mode::RemoveLive(_) => row.is_none(),
                                _ => false,
                            }
                        }) { return Err(OwnerFailure::Unknown.into()); }
                        Some(if matches!(self.mode, Mode::RemoveLive(_)) { Target::Add }
                            else { t.id.clone().map_or(Target::Add, Target::Live) })
                    }
                    Mode::Request(d) => {
                        let old = self.live().and_then(|l| l.request_inputs.as_ref()).ok_or(OwnerFailure::Unknown)?;
                        let new = doc.live.as_ref().filter(|l| l.stamp != d.stamp).and_then(|l| l.request_inputs.as_ref());
                        let expected = submitted.as_ref().and_then(|op| match &op.action {
                            Operation::EditRequestInput { request_edit, .. } => Some(request_edit), _ => None,
                        });
                        if !same || !expected.zip(new).is_some_and(|(edit,new)| edit.confirmed(old,new)) {
                            return Err(OwnerFailure::Unknown.into());
                        }
                        Some(if d.expired { Target::RequestRoot } else { Target::Request(d.scope.epoch, d.id.clone()) })
                    }
                    Mode::Stored => Some(self.form.as_ref().filter(|f| f.scope == doc.live_scope)
                        .and_then(|form| form.receipt(self.doc.as_ref()?, &doc, self.editor.as_ref()))
                        .ok_or(OwnerFailure::Unknown)?),
                    _ => return Err(OwnerFailure::Unknown.into()),
                }
            } else { None };
            Ok((doc, same, selected))
        });
        let had_scope = old_scope.is_some();
        let result = result.and_then(|(doc,same,selected)| {
            let more = write && self.advance_removal(&doc)?;
            Ok((doc,same,selected,more))
        });
        match result {
            Ok((mut doc, same, selected, more)) => {
                if more {
                    self.doc = Some(doc);
                    self.submit_request();
                    return;
                }
                let has_sample = doc.live.is_some() || doc.live_unchanged;
                let observed = doc.request_observation.is_some();
                let observation_changed = self.doc.as_ref().and_then(|d| d.request_observation.as_ref()) != doc.request_observation.as_ref();
                self.reset_observation_reader |= observation_changed;
                let retain = same && doc.live.is_none();
                if !write && self.mode == Mode::Read && (self.owner_stale || self.doc.is_none()) {
                    self.message.clear();
                }
                self.owner_stale = false;
                let live_save = write && matches!(self.mode, Mode::Edit(_) | Mode::RemoveLive(_));
                let request_save = write && matches!(self.mode, Mode::Request(_));
                let deleted_group = write && matches!(&self.mode, Mode::Request(d) if d.group.is_some());
                let saved_effect = self.form.as_ref().map(Form::saved_effect);
                if write { self.select_after = selected; }
                let scope_changed = self.doc.as_ref().is_some_and(|old| old.live_scope != doc.live_scope);
                let lost_scope = scope_changed && (had_scope || self.mode != Mode::Read);
                self.tree_dirty |= write || scope_changed || self.doc.as_ref().is_none_or(|old|
                    old.revision != doc.revision || old.origins.len() != doc.origins.len()
                    || !old.origins.iter().zip(&doc.origins).all(|(a,b)|
                        a.session_id == b.session_id && a.origin_id == b.origin_id && a.text == b.text));
                let empty = doc.live.as_ref().is_some_and(|l|
                    l.snapshot.entries.is_empty() && l.snapshot.local_sources.is_empty()
                        && l.request_inputs.as_ref().is_none_or(|i| i.rows.is_empty()));
                let changed = doc.live.as_ref().is_some_and(|next|
                    !same || self.recovery.empty_projection != empty || self.live().is_none_or(|old| old.stamp != next.stamp));
                if !retain { self.recovery.empty_projection = empty; }
                let mut keep_draft = !write && match &self.mode {
                    Mode::Edit(_) | Mode::RemoveLive(_) if same => true,
                    Mode::Request(_) if same && !observed => true,
                    Mode::Stored if !scope_changed => true,
                    _ => false,
                };
                self.fresh_snapshot |= changed;
                if changed || observation_changed || scope_changed { self.preview = None; }
                if !self.fresh_snapshot && let Some(live) = &mut doc.live { live.snapshot = Default::default(); }
                if retain { doc.live = self.doc.as_mut().and_then(|d| d.live.take()); }
                if doc.live.is_none() { self.fresh_snapshot = false; self.verified_ms = None; }
                if !write && !observed && doc.live.is_none() {
                    self.retry_sample();
                } else {
                    self.recovery.misses = 0;
                }
                if has_sample {
                    self.verified_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                        .ok().and_then(|d| d.as_millis().try_into().ok());
                }
                let was_stale = self.stale;
                self.stale = !has_sample && doc.live.is_some();
                if was_stale != self.stale && doc.live.as_ref().is_some_and(|l| l.request_inputs.is_some()) {
                    self.tree_dirty = true;
                    self.preview = None;
                }
                if let Mode::Request(draft) = &self.mode && keep_draft && (!has_sample || !draft.current(&doc)) {
                    // An expired source does not grant continued display of an earlier body, even as a blocked draft.
                    keep_draft = false;
                    self.message = "The request changed. Your draft was cleared. Select an editable input.".into();
                }
                if keep_draft && self.form.as_ref().is_some_and(|f| f.revision != doc.revision) {
                    self.draft_blocked = true;
                    self.message = "Context changed. Your draft wasn’t saved. Copy it or discard it and reopen the entry.".into();
                }
                let expired = self.reconcile_drafts(&doc, write, has_sample);
                self.doc = Some(doc);
                if !keep_draft {
                    self.mode = Mode::Read;
                    self.draft_blocked = false;
                    self.resolution = Resolution::Idle;
                    self.editor = None;
                    self.form = None;
                }
                self.update_status();
                if !keep_draft && (write || scope_changed || observation_changed) { self.message.clear(); }
                if live_save { self.message = "Applied to the current OMP context.".into(); }
                else if deleted_group { self.message = "Category removed from future requests. Source files unchanged.".into(); }
                else if request_save { self.message = "Input updated and verified for future requests.".into(); }
                else if write { self.message = saved_effect.unwrap_or("Saved for this agent.").into(); }
                else if lost_scope && !observed { self.message = "The session changed. Your selection and draft were cleared.".into(); }
                if keep_draft && let Resolution::Reading { next } = self.resolution {
                    self.resolution = Resolution::Idle;
                    if has_sample && !self.locked() { self.commit_live(next); }
                    else { self.message = "Couldn’t verify the current context. Your draft is still here, but it wasn’t saved.".into(); }
                }
                if expired {
                    self.message.push_str(" Some edits were cleared because access to their sources expired.");
                    self.stop_batch();
                } else if write {
                    self.advance_batch();
                } else if self.saving_all() && !self.writing() {
                    self.stop_batch();
                }
            }
            Err(e) => {
                let cause = e.downcast_ref::<OwnerFailure>();
                self.drop_request_drafts();
                let removed = match &self.mode {
                    Mode::Request(d) if write => d.group.as_ref().map(|g| g.removed),
                    _ => None,
                };
                self.owner_stale = true;
                // A failed refresh cannot attest that the same source or turn is still authorized.
                if self.doc.as_mut().and_then(|d| d.request_observation.take()).is_some() {
                    self.reset_observation_reader = true;
                    self.preview = None;
                }
                if self.live().is_some_and(|live| live.request_inputs.is_some()) {
                    self.tree_dirty = true;
                    self.preview = None;
                    if matches!(self.mode, Mode::Request(_)) {
                        self.mode = Mode::Read;
                        self.editor = None;
                        self.hits.clear();
                        self.controls.clear();
                    }
                }
                if write && matches!(self.mode, Mode::Edit(_) | Mode::RemoveLive(_)) && matches!(cause, Some(OwnerFailure::Conflict)) {
                    let retry = !self.saving_all() && !matches!(self.resolution, Resolution::Retried);
                    self.stop_batch();
                    self.resolution = Resolution::Reading { next: Submission::AfterRejection { retry } };
                    self.stale = true;
                    self.message = "Checking which category changed…".into();
                    self.refresh();
                    return;
                }
                if matches!(self.resolution, Resolution::Reading { .. } | Resolution::Retried) { self.resolution = Resolution::Idle; }
                if write && matches!(self.mode, Mode::Edit(_) | Mode::RemoveLive(_)) && !matches!(cause, Some(OwnerFailure::Denied)) {
                    self.draft_blocked = !matches!(cause, Some(OwnerFailure::Invalid)) || !self.editing();
                    self.stale = self.draft_blocked;
                    self.message = match cause {
                        Some(OwnerFailure::Unavailable) => "OMP is busy or unavailable. Esc to reload.",
                        Some(OwnerFailure::Invalid) if !self.draft_blocked => "OMP rejected this text. Edit your draft and save again.",
                        Some(OwnerFailure::Invalid) => "OMP rejected this removal. Esc to reload.",
                        _ => "Save not confirmed. Press Esc to reload the current context.",
                    }.into();
                } else {
                    if matches!(cause, Some(OwnerFailure::Denied)) { self.clear(); }
                    else { self.stale = true; }
                    if write && matches!(self.mode, Mode::Stored | Mode::Request(_)) { self.draft_blocked = true; }
                    self.message = match cause {
                        Some(OwnerFailure::Conflict) => "Context changed. Nothing was saved. Refresh before editing.",
                        Some(OwnerFailure::Invalid) if !write => "Couldn’t read the agent’s context. Waiting for an update.",
                        Some(OwnerFailure::Invalid) => "The context service rejected this change. Refresh before editing.",
                        Some(OwnerFailure::Denied) => "You don’t have permission to access this agent’s context.",
                        Some(OwnerFailure::Unavailable) => "Can’t verify the agent’s connection or its current pane.",
                        Some(OwnerFailure::Nonportable) => "Protected or incompatible context cannot be transferred.",
                        Some(OwnerFailure::Unknown) => "Save not confirmed. Refresh to check what changed.",
                        None if self.trusted_login => "Editor unavailable. The backend and dashboard must share the same trusted-login socket.",
                        None => "Operator service unavailable. Check the private socket, backend identity and operator policy.",
                    }.into();
                    if !write && (matches!(cause, None | Some(OwnerFailure::Unavailable))
                        || matches!(cause, Some(OwnerFailure::Invalid)) && self.live().is_some()) {
                        self.retry_sample();
                    } else {
                        self.refresh_at = Some(Instant::now() + SAMPLE_INTERVAL);
                    }
                }
                if let Some(n) = removed {
                    self.message = format!("Removal stopped · {n} confirmed. Refresh before continuing. {}",self.message);
                }
                self.stop_batch();
                self.update_status();
            }
        }
    }
    fn update_status(&mut self) {
        self.read_status = match (self.live(), self.verified_ms) {
            (Some(_), Some(ms)) if self.observing() => format!("Request in flight · context last verified {ms} ms UTC"),
            _ if self.observing() => IN_FLIGHT.into(),
            (Some(_), Some(ms)) if self.stale => format!("Read-only · last verified {ms} ms UTC · reconnecting"),
            (Some(_), _) if self.future_only() => "Agent busy · edit future requests only · current turn and journal unchanged".into(),
            (Some(_), Some(ms)) if self.trusted_login => format!("Live OMP context · trusted login · verified {ms} ms UTC"),
            (Some(_), Some(ms)) => format!("Live OMP context · verified {ms} ms UTC"),
            _ if !self.owner_stale && self.doc.as_ref().is_some_and(|d| d.live_scope.is_some()) =>
                "Connected · waiting for the agent to be idle · F2: refresh now".into(),
            _ if self.doc.is_some() =>
                "No verified session · retrying automatically · F2: refresh now".into(),
            _ => "Waiting for Trackr to verify the live context…".into(),
        };
    }
    pub(super) fn inline(&self) -> bool { self.editor.as_ref().is_some_and(|e| e.inline) }
    fn inline_changed(&self) -> bool {
        let Some(e) = self.editor.as_ref().filter(|e| e.inline) else { return false };
        // F4 changes how an authored entry is used, not its text generation.
        if self.mode == Mode::Stored && let Some(form) = &self.form
            && let Target::Entry(id) = form.target
            && self.doc.as_ref().is_some_and(|d| d.authored.entries.iter().any(|r| r.id == id && r.effect != form.effect))
        {
            return true;
        }
        if e.generation == 0 { return false; }
        // Undo and manual reversion both advance generation. Compare with the
        // bound source, not the selected tree row or the validity of the draft.
        let original = match &self.mode {
            Mode::Request(d) => self.request_row(&d.id).and_then(|r| r.text.as_deref()),
            Mode::Edit(t) => self.live().and_then(|l| l.entries.iter().find(|r| Some(&r.id) == t.id.as_ref())).map(|r| r.text.as_str()),
            Mode::Stored => self.doc.as_ref().zip(self.form.as_ref()).and_then(|(doc, f)| match &f.target {
                Target::Entry(id) => doc.authored.entries.iter().find(|r| r.id == *id).map(|r| r.text.as_str()),
                Target::Note(id) => doc.notes.iter().find(|r| r.id == *id).map(|r| r.text.as_str()),
                _ => None,
            }),
            _ => None,
        };
        original != Some(e.input.text.as_str())
    }
    pub(super) fn can_discard_text(&self) -> bool { self.action_allowed(Action::Cancel) && self.inline_changed() }
    pub(super) fn leave_inline(&mut self) { self.act(Action::Cancel); }
    pub(super) fn can_save_text(&self) -> bool { self.inline() && self.action_allowed(Action::Save) }
    pub(super) fn save_text(&mut self) { if self.inline() { self.act(Action::Save); } }
    pub(super) fn inline_origin(&mut self, first: usize, horizontal: usize) {
        if let Some(editor) = &mut self.editor { editor.open_inline(first,horizontal); }
    }
    pub(super) fn draw_inline(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect, wrap: bool, focused: bool) {
        let focus = focused && !self.conflict_open() && !self.writing();
        if let Some(editor) = &mut self.editor {
            editor.draw(f,scene,area,self.formatted,focus,wrap);
            scene.native_text = area;
        }
    }
    fn editing(&self) -> bool { matches!(self.mode, Mode::Edit(_)) || matches!(&self.mode, Mode::Request(d) if d.action == RequestAction::Replace) }
    fn live(&self) -> Option<&LiveContext> { self.doc.as_ref()?.live.as_ref() }
    fn action_allowed(&self, a: Action) -> bool {
        if self.writing() { return false; }
        if self.conflict_open() {
            return match a {
                Action::Overwrite => !self.locked() && self.current_target_guard().is_some(),
                Action::DiscardConflict => true,
                _ => false,
            };
        }
        if a == Action::Cancel { return self.mode != Mode::Read; }
        if self.draft_blocked || matches!(self.resolution, Resolution::Reading { .. }) { return false; }
        match (&self.mode, a) {
            (Mode::RemoveLive(_), Action::Confirm) => true,
            (Mode::Edit(t), Action::Save) => self.editor.as_ref().is_some_and(|e|
                e.generation != 0 && !e.input.text.trim().is_empty() && (t.id.is_none() ||
                    !self.live().is_some_and(|l| l.entries.iter().any(|r| Some(&r.id) == t.id.as_ref() && r.text == e.input.text)))),
            (Mode::Request(d), action) => !self.stale && self.submitted.is_none() && self.doc.as_ref().is_some_and(|doc| d.current(doc))
                && match (d.action, action) {
                    (RequestAction::Replace, Action::Save) => self.editor.as_ref().is_some_and(|e|
                        e.generation != 0 && (!d.image || !e.input.text.is_empty()) && (!e.inline || self.inline_changed())),
                    (RequestAction::Restore | RequestAction::Exclude, Action::Confirm) => true,
                    _ => false,
                },
            (Mode::Stored, Action::Save | Action::Confirm) => !self.paper_locked() && self.form.as_ref().is_some_and(|f|
                self.doc.as_ref().is_some_and(|d| d.revision == f.revision && d.live_scope == f.scope
                    && f.valid(d,self.editor.as_ref()))),
            _ => false,
        }
    }
    fn current_target_guard(&self) -> Option<(&LiveContext, &herdr_trackr::inspection::owner::EditGuard)> {
        let target = match &self.mode { Mode::Edit(t) | Mode::RemoveLive(t) => t, _ => return None };
        let live = self.live().filter(|l| l.session_id == target.session_id)?;
        let guard = live.edit_guards.iter().find(|g| g.id == target.id.as_deref().unwrap_or("add") && g.fence == target.fence)?;
        Some((live, guard))
    }
    fn commit_live(&mut self, intent: Submission) {
        if self.stale || self.pending.is_some() {
            // Never write from stale bytes or contend with our own one-shot sample socket.
            // Complete one scoped read for this click. Failure cancels the intent, not the draft.
            if matches!(intent, Submission::Overwrite) {
                // A second change during the read must prompt again; record only what was shown.
                if let Resolution::Choosing { shown_category } = &self.resolution
                    && let Mode::Edit(t) | Mode::RemoveLive(t) = &mut self.mode {
                    t.category_stamp.clone_from(shown_category);
                }
            }
            self.stale = true;
            self.resolution = Resolution::Reading { next: Submission::Save };
            self.refresh();
            return;
        }
        let Some((live, guard)) = self.current_target_guard() else {
            self.resolution = Resolution::Idle;
            self.draft_blocked = true;
            self.message = "This entry is no longer available. Nothing changed.".into();
            return;
        };
        let target = match &self.mode { Mode::Edit(t) | Mode::RemoveLive(t) => t, _ => return };
        let confirmed = matches!(intent, Submission::Overwrite)
            && matches!(&self.resolution, Resolution::Choosing { shown_category } if shown_category == &guard.category_stamp);
        if guard.category_stamp != target.category_stamp && !confirmed {
            self.resolution = Resolution::Choosing { shown_category: guard.category_stamp.clone() };
            self.focus = Some(Action::DiscardConflict);
            self.hits.clear();
            return;
        }
        if matches!(intent, Submission::AfterRejection { retry: false }) {
            self.message = "Context changed again. Your draft is still here. Save again when ready.".into();
            return;
        }
        let stamp = live.stamp.clone();
        let category_stamp = guard.category_stamp.clone();
        let target = match &mut self.mode { Mode::Edit(t) | Mode::RemoveLive(t) => t, _ => return };
        target.stamp = stamp;
        target.category_stamp = category_stamp;
        self.resolution = if matches!(intent, Submission::AfterRejection { .. }) { Resolution::Retried } else { Resolution::Idle };
        let op = match &self.mode {
            Mode::Edit(_) => self.save_change(),
            Mode::RemoveLive(t) => Some(t.change(None)),
            _ => None,
        };
        if let Some(op) = op { self.request(op); }
    }
    fn save_change(&self) -> Option<Operation> {
        let Mode::Edit(target) = &self.mode else { return None; };
        Some(target.change(Some(&self.editor.as_ref()?.input.text)))
    }
    fn act(&mut self, a: Action) {
        if !self.action_allowed(a) { return; }
        self.focus = None;
        match a {
            Action::Cancel | Action::DiscardConflict => {
                let reload = self.locked();
                self.resolution = Resolution::Idle;
                self.mode = Mode::Read;
                self.draft_blocked = false;
                self.editor = None;
                self.form = None;
                self.controls.clear();
                self.message.clear();
                if reload { self.refresh(); }
            }
            Action::Confirm | Action::Save if self.mode == Mode::Stored => {
                if let Some(op) = self.form.as_ref().and_then(|f| f.operation(self.editor.as_ref())) { self.request(op); }
            }
            Action::Save | Action::Confirm if matches!(self.mode, Mode::Request(_)) => self.submit_request(),
            Action::Save | Action::Confirm => self.commit_live(Submission::Save),
            Action::Overwrite => self.commit_live(Submission::Overwrite),
        }
    }
    pub(super) fn paste(&mut self, text: &str) {
        if self.saving_all() { return; }
        if self.form.as_ref().is_some_and(|f| f.intent == Intent::Rename)
            && (!self.name_focus() || text.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))) { return; }
        if self.writing() || self.conflict_open() || match self.mode {
            Mode::Edit(_) => self.owner_stale || self.draft_blocked,
            _ => self.paper_locked(),
        } { return; }
        if let Some(editor) = self.field_editor() && let Err(err) = editor.replace_selection(text) {
            self.message = err.into();
        }
    }
    pub(super) fn paper_key(&mut self, k: KeyEvent, clipboard: &mut Clipboard) {
        if self.saving_all() { return; }
        if self.category_dialog() { self.category_dialog_key(k,clipboard); return; }
        if self.conflict_open() {
            match k.code {
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                    self.focus = Some(if self.focus == Some(Action::DiscardConflict) && self.action_allowed(Action::Overwrite) {
                        Action::Overwrite
                    } else { Action::DiscardConflict });
                }
                KeyCode::Enter => return self.act(self.focus.unwrap_or(Action::DiscardConflict)),
                KeyCode::Esc => { self.resolution = Resolution::Idle; self.focus = None; self.hits.clear(); }
                _ => {}
            }
            return;
        }
        if k.code == KeyCode::Esc { self.act(Action::Cancel); return; }
        if let KeyCode::F(n @ 5..=6) = k.code {
            self.formatted = n == 5 && !self.form.as_ref().is_some_and(|f| f.intent == Intent::ToolField);
            return;
        }
        if self.mode == Mode::Stored { self.form_key(k, clipboard); return; }
        if self.editing() {
            if control(k) == Some('s') { return self.act(Action::Save); }
            if control(k) == Some('d') { return self.act(Action::Cancel); }
            let draft_editable = matches!(self.mode, Mode::Edit(_)) && !self.owner_stale && !self.draft_blocked;
            if !self.writing() && (draft_editable || !self.locked() || matches!(control(k), Some('a' | 'c')))
                && let Some(e) = &mut self.editor && let Err(err) = e.key(k, self.formatted, clipboard) { self.message = err; }
        } else if k.code == KeyCode::Enter { self.act(Action::Confirm); }
    }
    pub(super) fn paper_mouse(&mut self, m: MouseEvent) {
        if self.saving_all() { return; }
        if self.category_dialog() { self.category_dialog_mouse(m); return; }
        if m.kind == MouseEventKind::Down(MouseButton::Left) && let Some((_,a)) = self.hits.iter().find(|(r,_)| view::contains(*r,m.column,m.row)) {
            self.act(*a); return;
        }
        if self.conflict_open() || self.writing() { return; }
        if self.control_mouse(m) { return; }
        let formatted = self.formatted && !self.name_focus();
        if let Some(edit) = self.field_editor() { edit.mouse(m, formatted); }
    }
    pub(super) fn hint(&self) -> &'static str {
        if self.saving_all() { return "Saving context edits · waiting for the agent to confirm…"; }
        if self.writing() { return "Saving · waiting for the agent to confirm…"; }
        if self.conflict_open() { return "Tab: choose · Enter: confirm · Esc: keep editing"; }
        match &self.mode {
            Mode::Edit(_) if self.stale && !self.draft_blocked => "Draft · Ctrl+S: check if the agent is idle and save · Esc: discard",
            Mode::Edit(_) if self.locked() => "Draft kept · Ctrl+A then Ctrl+C: copy text · Esc: discard and reload",
            Mode::RemoveLive(_) if self.locked() => "Removal disabled · Esc: reload current OMP context",
            Mode::Edit(_) => "Ctrl+S: apply to current OMP context · Esc: discard",
            Mode::Request(_) if self.locked() => "Request changed or save not confirmed · Esc: cancel and reload",
            Mode::RemoveLive(_) | Mode::Request(RequestDraft { action: RequestAction::Exclude, .. }) =>
                "←/→ or Tab: choose · Enter: activate · Esc: cancel",
            Mode::Request(d) if d.action == RequestAction::Replace && d.image => "Enter a local image path · Ctrl+S: replace image · Esc: cancel",
            Mode::Request(d) if d.action == RequestAction::Replace => "Ctrl+S: update future requests · history stays intact · Esc: cancel",
            Mode::Request(_) => "Enter: confirm future request change · Esc: cancel",
            Mode::Stored if self.paper_locked() => "Can’t save · Ctrl+A then Ctrl+C: copy · Esc: discard and reload",
            Mode::Stored if self.form.as_ref().is_some_and(|form| form.intent == Intent::Delete) =>
                "←/→ or Tab: choose · Enter: activate · Esc: cancel",
            Mode::Stored if self.inline() => match self.form.as_ref() {
                Some(form) if form.intent == Intent::Body && form.effect == Effect::Reference => "Private reference · not sent · Ctrl+S: save · Esc: discard",
                _ => "Next request · Ctrl+S: save · Esc: discard",
            },
            Mode::Stored => self.form.as_ref().and_then(|f| f.field.as_ref()).zip(self.editor.as_ref())
                .and_then(|(f,e)| f.problem(&e.input.text, e.generation, MAX_NOTE_BYTES))
                .unwrap_or("Ctrl+S: save · Esc: cancel"),
            Mode::Read => "N: new · E: rename or replace · M: move · Del: remove",
        }
    }
}

impl Inspector {
    pub(super) fn poll_owner(&mut self) {
        let mut panel = self.owner_panel.take().expect("roster inspector has a scoped owner panel");
        // Request receipts come and go between tool calls. Keep a public
        // history cursor across that reset, never the old request or its grants.
        let history = if self.history_replies && self.rows.get(self.row) == Some(&Node::Category(6)) {
            panel.document().and_then(|d| d.live_scope.as_ref()).map(|s| (s.epoch, self.scroll, self.horizontal))
        } else { None };
        panel.poll();
        let history = history.filter(|(epoch, _, _)| panel.select_after.is_none()
            && panel.document().and_then(|d| d.live_scope.as_ref()).is_some_and(|s| s.epoch == *epoch));
        let scope = panel.doc.as_ref().filter(|d| d.live.is_some() || d.request_observation.is_some()).and_then(|d| d.live_scope.as_ref());
        let observation_changed = std::mem::take(&mut panel.reset_observation_reader);
        let reset = self.runtime.owner_epoch != scope.map(|s| s.epoch)
            || self.runtime.session_id.as_deref() != scope.map(|s| s.session_id.as_str());
        let update_tree = reset || observation_changed || panel.tree_dirty || panel.fresh_snapshot;
        // A cold in-flight read selects the request index. On the first idle
        // projection that index may be empty; open the loaded body instead.
        let first_idle = panel.fresh_snapshot && self.runtime.sampled_at_ms.is_none();
        let request_selection = observation_changed && self.rows.get(self.row)
            .and_then(|&node| self.owner_tree.target(node)).is_some_and(|target|
                matches!(target, Target::Request(..)) || first_idle && matches!(target, Target::RequestRoot | Target::RequestGroup));
        let previous = if update_tree && !reset && !request_selection {
            self.owner_selection()
        } else { None };
        if reset {
            let was_choosing = self.preset.is_some();
            self.reset_sample();
            self.runtime.owner_epoch = scope.map(|s| s.epoch);
            self.runtime.session_id = scope.map(|s| s.session_id.clone());
            if was_choosing { self.notice = "The session changed, so the preset dialog closed.".into(); }
        } else if observation_changed {
            // Clear request-derived state without dropping verified context or moving a context selection.
            self.find = None;
            self.return_view = None;
            self.document = viewer::Document::default();
        }
        if history.is_none() && panel.select_after.is_none()
            && observation_changed && panel.observing() && panel.live().is_none() {
            panel.select_after = Some(Target::RequestRoot);
        }
        self.loaded = true;
        let basis = if panel.stale && panel.live().is_some() { "Read-only · last verified" }
            else if panel.observing() { IN_FLIGHT } else if scope.is_none() || panel.live().is_none() { UNKNOWN }
            else if panel.future_only() { "Future request inputs · agent busy" }
            else { "Live OMP context" };
        if self.runtime.basis != Some(basis) || (self.tab == 2 && self.runtime.sampled_at_ms != panel.verified_ms) {
            // A retained projection isn't evidence that a file still has these bytes. An
            // unchanged, re-attested projection can restore the fresh label without rebuilding.
            if !panel.fresh_snapshot && self.runtime.basis != Some(basis) {
                let (from, to) = if panel.stale { ("Current file: ", "Last verified file: ") }
                    else { ("Last verified file: ", "Current file: ") };
                for entry in self.entries.iter_mut().filter(|e| matches!(e.local_source(), Some((LocalSourceKind::CurrentFile, _)))) {
                    if entry.label.starts_with(from) { entry.label.to_mut().replace_range(..from.len(), to); }
                }
            }
            self.document = viewer::Document::default();
        }
        self.runtime.basis = Some(basis);
        self.runtime.sampled_at_ms = panel.verified_ms;
        let new_sample = std::mem::take(&mut panel.fresh_snapshot);
        if new_sample {
            let keep_timeline = self.chronological && panel.future_only() && panel.editable_inputs().is_some_and(|inputs|
                inputs.rows.iter().any(|row| row.permits(RequestAction::Replace)));
            // Move the immutable projection into the reader once. Only the session,
            // CAS stamp and editable targets are retained in the panel's document.
            let sample = std::mem::take(&mut panel.doc.as_mut().unwrap().live.as_mut().unwrap().snapshot);
            self.replace_contents(sample.window, sample.categories, sample.entries, sample.local_sources);
            self.chronological |= keep_timeline;
        }
        if update_tree {
            panel.tree_dirty = false;
            if history.is_some() { self.history_replies = panel.live().is_none() || panel.future_only(); }
            self.sync_owner_tree(&mut panel, previous);
            if let Some((_, scroll, horizontal)) = history
                && let Some(row) = self.rows.iter().position(|&node| node == Node::Category(6)) {
                self.select_tree_row(row);
                if self.history_replies { self.scroll = scroll; self.horizontal = horizontal; }
            }
        }
        self.owner_panel = Some(panel);
    }
}
