//! Private roster editor. Live edits bind to one OMP session and its sampled context.
//! Legacy notes, origins and exclusions are separate future-request policy, not live text.
use super::*;
use herdr_trackr::{context_client::{OwnerFailure, configured_owner_request}, inspection::owner::{
    Exclusion, LiveContext, LiveEntry, MAX_LIVE_BYTES, Note, Operation, OwnerDocument, OwnerKey, OwnerOrigin, OwnerRequest,
}};
use std::{sync::mpsc::{self, Receiver, TryRecvError}, time::{Duration, Instant}};
use working::editor::{Editor, control};

mod surface;
#[cfg(test)] mod tests;

#[derive(Clone, Copy)]
enum Item<'a> { Live(&'a str, &'a LiveEntry), Note(&'a Note), Origin(&'a OwnerOrigin), Excluded(&'a Exclusion) }
impl Item<'_> {
    fn same(self, other: Item<'_>) -> bool {
        match (self, other) {
            (Self::Live(sa, a), Item::Live(sb, b)) => sa == sb && a.id == b.id,
            (Self::Note(a), Item::Note(b)) => a.id == b.id,
            (Self::Origin(a), Item::Origin(b)) => a.origin_id == b.origin_id && a.session_id == b.session_id,
            (Self::Excluded(a), Item::Excluded(b)) => a.origin_id == b.origin_id && a.session_id == b.session_id,
            _ => false,
        }
    }
}
fn item(doc: &OwnerDocument, i: usize) -> Option<Item<'_>> {
    item_with_live(doc, doc.live.as_ref(), i)
}
fn item_with_live<'a>(doc: &'a OwnerDocument, live: Option<&'a LiveContext>, i: usize) -> Option<Item<'a>> {
    if let Some((session, e)) = live.and_then(|l| l.entries.get(i).map(|e| (l.session_id.as_str(), e))) {
        return Some(Item::Live(session, e));
    }
    let i = i.checked_sub(live.map_or(0, |l| l.entries.len()))?;
    if let Some(n) = doc.notes.get(i) { return Some(Item::Note(n)); }
    let i = i.checked_sub(doc.notes.len())?;
    if let Some(o) = doc.origins.get(i) { return Some(Item::Origin(o)); }
    doc.exclusions.get(i.checked_sub(doc.origins.len())?).map(Item::Excluded)
}
fn len(doc: &OwnerDocument) -> usize {
    doc.live.as_ref().map_or(0, |l| l.entries.len()) + doc.notes.len() + doc.origins.len() + doc.exclusions.len()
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
enum Action { Select(usize), Tab(usize), Add, Edit, Remove, Restore, Save, Cancel, Confirm, Refresh, Close, Overwrite, DiscardConflict }
#[derive(PartialEq)]
enum Mode { Read, Edit(LiveTarget), RemoveLive(LiveTarget), ConfirmPolicy(Action) }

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

pub(super) type Reply = Receiver<anyhow::Result<OwnerDocument>>;

fn dispatch(api: &str, request: OwnerRequest) -> Reply {
    let api = api.to_owned();
    let (tx, reply) = mpsc::sync_channel(1);
    std::thread::spawn(move || { let _ = tx.send(configured_owner_request(&api, &request)); });
    reply
}

#[derive(PartialEq)]
pub(super) struct PresetGuard {
    project: Uuid, owner: OwnerKey, epoch: Uuid, session: String, stamp: String,
}

pub(super) enum PresetCommand { List, Save(String), Load(String) }

pub(super) struct Panel {
    api: String,
    trusted_login: bool,
    target: Option<(Uuid, OwnerKey)>,
    // Every receiver belongs to one panel. Switching owner/occupancy drops the receiver and its contents.
    pending: Option<Pending>,
    refresh_at: Option<Instant>,
    doc: Option<OwnerDocument>,
    mode: Mode,
    stale: bool,
    draft_blocked: bool,
    resolution: Resolution,
    fresh_snapshot: bool,
    verified_ms: Option<u64>,
    read_status: String,
    message: String,
    row: usize,
    tab: usize,
    editor: Option<Editor>,
    hits: Vec<(Rect, Action)>,
    focus: Option<Action>,
    slots: usize,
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
            trusted_login: std::env::var_os("TRACKR_CONTEXT_TRUSTED_LOCAL_SOCKET").is_some(),
            mode: Mode::Read, stale: false, draft_blocked: false, fresh_snapshot: false, verified_ms: None,
            resolution: Resolution::Idle,
            read_status: "Live context unavailable · requesting owner sample…".into(), message: String::new(), row: 0, tab: 1,
            editor: None, hits: Vec::new(), focus: None, slots: 0 }
    }
    pub(super) fn clear(&mut self) {
        self.pending = None;
        self.doc = None;
        self.editor = None;
        self.row = 0;
        self.mode = Mode::Read;
        self.stale = false;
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
        if matches!(self.target, Some((_, OwnerKey::Managed { .. }))) { "Managed agent" } else { "Native occupancy" }
    }
    pub(super) fn connection(&self) -> &'static str {
        if self.stale { return "Read-only"; }
        match self.doc.as_ref() {
            Some(d) if d.live.is_some() => "Live · idle",
            Some(_) => "Live unavailable", None => "Unknown",
        }
    }
    pub(super) fn revision(&self) -> Option<u64> { Some(self.doc.as_ref()?.revision) }
    pub(super) fn applied_revision(&self) -> Option<u64> { self.doc.as_ref()?.applied_revision }
    fn count(&self) -> usize { self.doc.as_ref().map_or(0, len) }
    fn selected(&self) -> Option<Item<'_>> { item(self.doc.as_ref()?, self.row) }
    pub(super) fn can_leave(&self) -> bool { self.mode == Mode::Read && !self.pending.as_ref().is_some_and(|p| p.write) }
    fn preset_sample(&self) -> Option<(&OwnerKey, Uuid, Uuid, &LiveContext)> {
        if self.api.is_empty() || self.locked() || !self.can_leave() { return None; }
        let (project, owner) = self.target.as_ref()?;
        let document = self.doc.as_ref()?;
        let scope = document.live_scope.as_ref()?;
        let live = document.live.as_ref()?;
        (document.connected == Some(true) && !scope.epoch.is_nil() && !live.stamp.is_empty()
            && !live.session_id.is_empty() && scope.session_id == live.session_id)
            .then_some((owner, *project, scope.epoch, live))
    }
    pub(super) fn presets_available(&self) -> bool { self.preset_sample().is_some() }
    pub(super) fn pin_preset(&self) -> Option<PresetGuard> {
        let (owner, project, epoch, live) = self.preset_sample()?;
        Some(PresetGuard { project, owner: owner.clone(), epoch, session: live.session_id.clone(), stamp: live.stamp.clone() })
    }
    fn preset_envelope(&self, guard: &PresetGuard, command: PresetCommand) -> anyhow::Result<OwnerRequest> {
        let valid = self.preset_sample().is_some_and(|(owner, project, epoch, live)| owner == &guard.owner
            && project == guard.project && epoch == guard.epoch && live.session_id == guard.session && live.stamp == guard.stamp);
        if !valid { return Err(OwnerFailure::Conflict.into()); }
        let action = match command {
            PresetCommand::List => Operation::ListPresets,
            PresetCommand::Save(name) => Operation::SavePreset { name, session_id: guard.session.clone(), stamp: guard.stamp.clone() },
            PresetCommand::Load(name) => Operation::LoadPreset { name, session_id: guard.session.clone(), stamp: guard.stamp.clone() },
        };
        Ok(OwnerRequest { project_id: guard.project, owner: guard.owner.clone(), expected_revision: None, action })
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
    fn next_read(&self) -> Operation {
        if let Some(live) = self.live() && let Some(scope) = self.doc.as_ref().and_then(|d| d.live_scope.as_ref()) {
            Operation::ReadSince { session_id: live.session_id.clone(), stamp: live.stamp.clone(), epoch: scope.epoch }
        } else { Operation::Read }
    }
    pub(super) fn refresh(&mut self) { self.request(self.next_read()); }
    fn writing(&self) -> bool { self.pending.as_ref().is_some_and(|p| p.write) }
    fn locked(&self) -> bool { self.stale || self.draft_blocked }
    pub(super) fn conflict_open(&self) -> bool { matches!(self.resolution, Resolution::Choosing { .. }) }
    pub(super) fn status(&self) -> &str { &self.read_status }
    fn request(&mut self, action: Operation) {
        let write = !matches!(action, Operation::Read | Operation::ReadSince { .. });
        if self.writing() || (!write && self.pending.is_some()) || (write && self.locked()) { return; }
        // A CAS edit may supersede an in-flight read, never another write.
        if write { self.pending = None; }
        let expected_revision = match &action {
            Operation::Read | Operation::ReadSince { .. } | Operation::SaveLive { .. } => None,
            _ => { let Some(rev) = self.revision() else { return; }; Some(rev) }
        };
        self.refresh_at = None;
        let Some((project_id, owner)) = &self.target else {
            self.read_status = "Live context unavailable: no verified workspace and pane occupancy.".into();
            self.message.clone_from(&self.read_status); return;
        };
        if self.api.is_empty() {
            self.read_status = "Live context unavailable: operator backend is not configured.".into();
            self.message.clone_from(&self.read_status); return;
        }
        let request = OwnerRequest { project_id: *project_id, owner: owner.clone(), expected_revision, action };
        self.pending = Some(Pending { reply: dispatch(&self.api, request), write });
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
        self.refresh_at = Some(Instant::now() + Duration::from_secs(5));
        let old_scope = self.doc.as_ref().and_then(|d| d.live_scope.as_ref());
        let result = result.and_then(|doc| {
            let scope = doc.live_scope.as_ref();
            let same = scope.zip(old_scope).is_some_and(|(a,b)| a.epoch == b.epoch && a.session_id == b.session_id);
            if (write && old_scope.is_some() && scope.is_some() && !same)
                || doc.live.as_ref().is_some_and(|l| !scope.is_some_and(|s| s.session_id == l.session_id))
                || (doc.live_unchanged && (!same || write || self.live().is_none() || doc.live.is_some())) {
                return Err(OwnerFailure::Denied.into());
            }
            if doc.live.as_ref().is_some_and(|live|
                live.snapshot.entries.iter().any(|e| e.truncated || runtime::group(&e.category).is_none())
                || live.snapshot.categories.iter().any(|c| runtime::group(&c.id).is_none())) {
                let error = if old_scope.is_some() && !same { OwnerFailure::Denied } else { OwnerFailure::Unavailable };
                return Err(error.into());
            }
            if let Mode::Edit(t) | Mode::RemoveLive(t) = &self.mode && write
                && (!same || !doc.live.as_ref().is_some_and(|l| l.session_id == t.session_id && l.stamp != t.stamp)) {
                return Err(OwnerFailure::Unknown.into());
            }
            Ok((doc, same))
        });
        match result {
            Ok((mut doc, same)) => {
                let has_sample = doc.live.is_some() || doc.live_unchanged;
                let retain = same && doc.live.is_none();
                let live = doc.live.as_ref().or_else(|| if retain { self.live() } else { None });
                let previous = self.selected();
                let live_save = write && matches!(self.mode, Mode::Edit(_) | Mode::RemoveLive(_));
                let selected = if write && let Mode::Edit(target) = &self.mode {
                    // OMP returns the add destination last (including an append to an existing notebook).
                    doc.live.as_ref().filter(|l| l.session_id == target.session_id).and_then(|l| match &target.id {
                        Some(id) => l.entries.iter().position(|e| e.id == *id),
                        None => l.entries.len().checked_sub(1),
                    })
                } else {
                    previous.and_then(|old| {
                        let total = len(&doc) + if retain { live.map_or(0, |l| l.entries.len()) } else { 0 };
                        (0..total).find(|&i| item_with_live(&doc, live, i).is_some_and(|v| v.same(old)))
                    })
                };
                let changed = doc.live.as_ref().is_some_and(|next|
                    !same || self.live().is_none_or(|old| old.stamp != next.stamp));
                let keep_draft = !write && match &self.mode {
                    Mode::Edit(_) | Mode::RemoveLive(_) if same => true,
                    Mode::ConfirmPolicy(_) => self.revision() == Some(doc.revision) && selected.is_some()
                        && (same || old_scope.is_none() && doc.live_scope.is_none()),
                    _ => false,
                };
                self.fresh_snapshot |= changed;
                if !self.fresh_snapshot && let Some(live) = &mut doc.live { live.snapshot = Default::default(); }
                if retain { doc.live = self.doc.as_mut().and_then(|d| d.live.take()); }
                if doc.live.is_none() { self.fresh_snapshot = false; self.verified_ms = None; }
                if has_sample {
                    self.verified_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                        .ok().and_then(|d| d.as_millis().try_into().ok());
                }
                self.stale = !has_sample && doc.live.is_some();
                self.row = selected.unwrap_or_else(|| self.row.min(len(&doc).saturating_sub(1)));
                self.doc = Some(doc);
                if !keep_draft {
                    self.mode = Mode::Read;
                    self.draft_blocked = false;
                    self.resolution = Resolution::Idle;
                    if write || !same || selected.is_none() { self.editor = None; }
                    self.sync_text();
                }
                self.update_status();
                if !keep_draft { self.message.clear(); }
                if live_save { self.message.push_str("Applied to the current OMP context."); }
                else if write { self.message.push_str("Saved future-request policy. Current OMP context was not edited."); }
                if keep_draft && let Resolution::Reading { next } = self.resolution {
                    self.resolution = Resolution::Idle;
                    if has_sample && !self.locked() { self.commit_live(next); }
                    else { self.message = "No current sample. Draft kept; nothing was saved.".into(); }
                }
            }
            Err(e) => {
                let cause = e.downcast_ref::<OwnerFailure>();
                if write && matches!(self.mode, Mode::Edit(_) | Mode::RemoveLive(_)) && matches!(cause, Some(OwnerFailure::Conflict)) {
                    let retry = !matches!(self.resolution, Resolution::Retried);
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
                        Some(OwnerFailure::Invalid) if !self.draft_blocked => "OMP rejected this text. Draft kept; revise before saving.",
                        Some(OwnerFailure::Invalid) => "OMP rejected this removal. Esc to reload.",
                        _ => "Save not confirmed. Esc to read current OMP context.",
                    }.into();
                } else {
                    if matches!(cause, Some(OwnerFailure::Denied)) { self.clear(); }
                    else { self.stale = true; }
                    self.message = match cause {
                        Some(OwnerFailure::Conflict) => "Revision conflict. No change made; refresh before editing.",
                        Some(OwnerFailure::Invalid) => "The operator rejected this change. Refresh before editing.",
                        Some(OwnerFailure::Denied) => "Operator access denied for this owner.",
                        Some(OwnerFailure::Unavailable) => "Owner unavailable. A compatible connection or current occupancy could not be verified.",
                        Some(OwnerFailure::Nonportable) => "Protected or incompatible context cannot be transferred.",
                        Some(OwnerFailure::Unknown) => "Save not confirmed. Refresh to check current state.",
                        None if self.trusted_login => "Local context editor unavailable. The running backend and dashboard must use the same trusted-login socket.",
                        None => "Operator service unavailable. Check the private socket, backend identity and operator policy.",
                    }.into();
                    self.refresh_at = Some(Instant::now() + Duration::from_secs(5));
                }
                self.update_status();
            }
        }
    }
    fn update_status(&mut self) {
        self.read_status = match (self.live(), self.verified_ms) {
            (Some(_), Some(ms)) if self.stale => format!("Read-only · last verified {ms} ms UTC · reconnecting"),
            (Some(_), Some(ms)) if self.trusted_login => format!("Live OMP context · trusted login · verified {ms} ms UTC"),
            (Some(_), Some(ms)) => format!("Live OMP context · verified {ms} ms UTC"),
            _ => "Live context unavailable · waiting for a verified sample".into(),
        };
    }
    fn sync_text(&mut self) {
        let content = match self.selected() {
            Some(Item::Live(_, e)) => Some((Uuid::nil(), e.text.as_str())),
            Some(Item::Note(n)) => Some((n.id, n.text.as_str())),
            Some(Item::Origin(o)) => Some((Uuid::nil(), o.text.as_str())),
            _ => None,
        };
        if let Some((id, text)) = content {
            if self.editor.as_ref().is_none_or(|e| e.entry != id || e.input.text != text) {
                self.editor = Some(Editor::new(id, Some(text), MAX_LIVE_BYTES.max(text.len())));
            }
        } else { self.editor = None; }
    }
    fn editing(&self) -> bool { matches!(self.mode, Mode::Edit(_)) }
    fn live(&self) -> Option<&LiveContext> { self.doc.as_ref()?.live.as_ref() }
    fn action_allowed(&self, a: Action) -> bool {
        if self.conflict_open() {
            return match a {
                Action::Overwrite => !self.locked() && self.current_target_guard().is_some(),
                Action::DiscardConflict => true,
                _ => false,
            };
        }
        if matches!(self.resolution, Resolution::Reading { .. }) { return a == Action::Cancel; }
        match a {
            Action::Overwrite | Action::DiscardConflict => false,
            Action::Tab(_) => true,
            Action::Close => self.can_leave(),
            _ if self.writing() => false,
            Action::Cancel => self.mode != Mode::Read,
            Action::Confirm => !self.draft_blocked && (matches!(self.mode, Mode::RemoveLive(_))
                || (!self.stale && matches!(self.mode, Mode::ConfirmPolicy(_)))),
            Action::Save => matches!((&self.mode, &self.editor), (Mode::Edit(t), Some(e))
                if !self.draft_blocked && e.generation != 0 && !e.input.text.trim().is_empty()
                    && (t.id.is_none() || !matches!(self.selected(), Some(Item::Live(_, v)) if v.text == e.input.text))),
            _ if self.mode != Mode::Read => false,
            Action::Refresh => self.target.is_some() && self.pending.is_none(),
            Action::Select(i) => i < self.count(),
            _ if self.locked() => false,
            Action::Add => self.live().is_some_and(|l| l.edit_guards.iter().any(|g| g.id == "add")),
            Action::Edit => matches!(self.selected(), Some(Item::Live(_, e)) if self.live().is_some_and(|l| l.edit_guards.iter().any(|g| g.id == e.id))),
            Action::Restore => matches!(self.selected(), Some(Item::Excluded(e)) if !e.session_id.is_empty() && !e.origin_id.is_empty()),
            Action::Remove => match self.selected() {
                Some(Item::Live(..)) => self.action_allowed(Action::Edit),
                Some(Item::Note(_)) => true,
                Some(Item::Origin(o)) => !o.session_id.is_empty() && !o.origin_id.is_empty() && self.doc.as_ref().is_some_and(|d| !d.exclusions.iter().any(|x| x.session_id == o.session_id && x.origin_id == o.origin_id)),
                _ => false,
            },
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
            self.message = "The original edit target is no longer available. No change made.".into();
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
            self.message = "Context changed again before Save. Your draft is intact; save again when ready.".into();
            return;
        }
        let stamp = live.stamp.clone();
        let category_stamp = guard.category_stamp.clone();
        let target = match &mut self.mode { Mode::Edit(t) | Mode::RemoveLive(t) => t, _ => return };
        target.stamp = stamp;
        target.category_stamp = category_stamp;
        self.resolution = if matches!(intent, Submission::AfterRejection { .. }) { Resolution::Retried } else { Resolution::Idle };
        let op = if self.editing() { self.save_change() } else { self.confirmed_change(Action::Remove) };
        if let Some(op) = op { self.request(op); }
    }
    fn save_change(&self) -> Option<Operation> {
        let Mode::Edit(target) = &self.mode else { return None; };
        Some(target.change(Some(&self.editor.as_ref()?.input.text)))
    }
    fn confirmed_change(&self, a: Action) -> Option<Operation> {
        if let Mode::RemoveLive(target) = &self.mode {
            return (a == Action::Remove).then(|| target.change(None));
        }
        match (a, self.selected()?) {
            (Action::Remove, Item::Note(n)) => Some(Operation::Remove { id: n.id }),
            (Action::Remove, Item::Origin(o)) => Some(Operation::Exclude { session_id: o.session_id.clone(), origin_id: o.origin_id.clone() }),
            (Action::Restore, Item::Excluded(e)) => Some(Operation::Restore { session_id: e.session_id.clone(), origin_id: e.origin_id.clone() }),
            _ => None,
        }
    }
    fn act(&mut self, a: Action) -> Exit {
        if !self.action_allowed(a) { return Exit::Stay; }
        self.focus = None;
        match a {
            Action::Close => return Exit::Close,
            Action::Tab(i) => self.tab = i,
            Action::Refresh => self.refresh(),
            Action::Select(i) if i != self.row => { self.row = i; self.editor = None; self.sync_text(); }
            Action::Select(_) => {}
            Action::Add => {
                let Some(live) = self.live() else { return Exit::Stay; };
                let Some(target) = LiveTarget::new(live, None) else { return Exit::Stay; };
                self.mode = Mode::Edit(target);
                self.editor = Some(Editor::new(Uuid::nil(), None, MAX_LIVE_BYTES));
                self.tab = self.tab.min(1); self.message.clear();
            }
            Action::Edit => if let (Some(live), Some(Item::Live(_, entry))) = (self.live(), self.selected()) {
                let Some(target) = LiveTarget::new(live, Some(&entry.id)) else { return Exit::Stay; };
                self.mode = Mode::Edit(target);
                self.tab = self.tab.min(1); self.message.clear();
            },
            Action::Remove | Action::Restore => {
                // Identical text can occur in different executions. Put the exact
                // disclosed session and origin in front of the operator before commit.
                if !matches!(self.selected(), Some(Item::Note(_))) { self.tab = 2; }
                self.mode = match (self.live(), self.selected()) {
                    (Some(live), Some(Item::Live(_, entry))) => {
                        let Some(target) = LiveTarget::new(live, Some(&entry.id)) else { return Exit::Stay; };
                        Mode::RemoveLive(target)
                    }
                    _ => Mode::ConfirmPolicy(a),
                };
                self.message.clear();
            }
            Action::Cancel | Action::DiscardConflict => {
                self.resolution = Resolution::Idle;
                let reload = self.locked(); self.mode = Mode::Read; self.draft_blocked = false; self.editor = None;
                self.message.clear(); self.sync_text();
                if reload { self.refresh(); }
            }
            Action::Confirm => {
                if matches!(self.mode, Mode::RemoveLive(_)) { self.commit_live(Submission::Save); return Exit::Stay; }
                let Mode::ConfirmPolicy(a) = self.mode else { return Exit::Stay; };
                if let Some(op) = self.confirmed_change(a) { self.request(op); }
            }
            Action::Save => self.commit_live(Submission::Save),
            Action::Overwrite => self.commit_live(Submission::Overwrite),
        }
        Exit::Stay
    }
    pub(super) fn paste(&mut self, text: &str) {
        if self.editing() && !self.conflict_open() && !self.writing() && self.tab < 2 && !self.locked() && let Some(e) = &mut self.editor
            && let Err(err) = e.replace_selection(text) { self.message = err.into(); }
    }
    pub(super) fn key(&mut self, k: KeyEvent, clipboard: &mut Clipboard) -> Exit {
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
            return Exit::Stay;
        }
        if let KeyCode::F(n @ 5..=7) = k.code { return self.act(Action::Tab(usize::from(n - 5))); }
        if k.code == KeyCode::Esc { return self.act(if self.mode == Mode::Read { Action::Close } else { Action::Cancel }); }
        if self.editing() {
            if control(k) == Some('s') { return self.act(Action::Save); }
            if control(k) == Some('d') { return self.act(Action::Cancel); }
            if !self.writing() && self.tab < 2 && (!self.locked() || matches!(control(k), Some('a' | 'c')))
                && let Some(e) = &mut self.editor && let Err(err) = e.key(k, self.tab == 0, clipboard) { self.message = err; }
            return Exit::Stay;
        }
        if matches!(self.mode, Mode::ConfirmPolicy(_) | Mode::RemoveLive(_)) {
            if k.code == KeyCode::Enter { return self.act(Action::Confirm); }
            return Exit::Stay;
        }
        let a = match k.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = focus::destination(self.hits.iter().copied(), self.focus.or(Some(Action::Select(self.row))), k);
                return Exit::Stay;
            }
            KeyCode::Enter if self.focus.is_some() => self.focus.unwrap(),
            KeyCode::Up => Action::Select(self.row.saturating_sub(1)),
            KeyCode::Down => Action::Select((self.row+1).min(self.count().saturating_sub(1))),
            KeyCode::Home => Action::Select(0), KeyCode::End => Action::Select(self.count().saturating_sub(1)),
            KeyCode::PageDown => Action::Select((self.row+self.slots.max(1)).min(self.count().saturating_sub(1))),
            KeyCode::PageUp => Action::Select(self.row.saturating_sub(self.slots.max(1))),
            KeyCode::Char('n' | 'N') => Action::Add, KeyCode::Char('e' | 'E') | KeyCode::Enter => Action::Edit,
            KeyCode::Delete => Action::Remove, KeyCode::Char('u' | 'U') => Action::Restore,
            KeyCode::F(2) => Action::Refresh,
            _ => return Exit::Stay,
        };
        self.act(a)
    }
    pub(super) fn mouse(&mut self, m: MouseEvent) -> Exit {
        if m.kind == MouseEventKind::Down(MouseButton::Left) && let Some((_,a)) = self.hits.iter().find(|(r,_)| view::contains(*r,m.column,m.row)) {
            return self.act(*a);
        }
        if self.conflict_open() { return Exit::Stay; }
        if self.tab < 2 && !self.writing() && let Some(edit) = &mut self.editor { edit.mouse(m, self.tab == 0); }
        Exit::Stay
    }
    pub(super) fn hint(&self) -> &'static str {
        if self.conflict_open() { return "Tab: choose · Enter: confirm · Esc: keep editing"; }
        match self.mode {
            Mode::Edit(_) if self.stale && !self.draft_blocked => "Ctrl+S: check current context before saving · Esc: discard",
            Mode::Edit(_) if self.locked() => "Draft kept · Ctrl+A then Ctrl+C: copy text · Esc: discard and reload",
            Mode::RemoveLive(_) if self.locked() => "Removal disabled · Esc: reload current OMP context",
            Mode::Edit(_) => "Ctrl+S: apply to current OMP context · Esc: discard · F5/F6/F7: views",
            Mode::RemoveLive(_) => "Enter: remove current OMP entry · Esc: cancel",
            Mode::ConfirmPolicy(_) => "Enter: change future policy only · Esc: cancel",
            Mode::Read => "↑/↓: entry · N: add live · E: edit live · Del: remove · U: restore policy · F2: refresh · F9: live context · F3: task history · Shift+←/→: agent · Esc: close",
        }
    }
}

impl Inspector {
    pub(super) fn poll_owner(&mut self) {
        let mut panel = self.owner_panel.take().expect("owner page has a scoped panel");
        panel.poll();
        let scope = panel.doc.as_ref().filter(|d| d.live.is_some()).and_then(|d| d.live_scope.as_ref());
        if self.runtime.owner_epoch != scope.map(|s| s.epoch)
            || self.runtime.session_id.as_deref() != scope.map(|s| s.session_id.as_str()) {
            // A different root, even with a reused session ID, is a new selection.
            let was_choosing = self.preset.is_some();
            self.reset_sample();
            self.runtime.owner_epoch = scope.map(|s| s.epoch);
            if was_choosing { self.notice = "Selected live session changed. Preset dialog closed.".into(); }
            self.runtime.session_id = scope.map(|s| s.session_id.clone());
        }
        self.loaded = true;
        let basis = if scope.is_none() { UNKNOWN } else if panel.stale { "Read-only · last verified" } else { "Live OMP context" };
        if self.tab == 2 && (self.runtime.sampled_at_ms != panel.verified_ms || self.runtime.basis != Some(basis)) {
            self.document = viewer::Document::default();
        }
        self.runtime.basis = Some(basis);
        self.runtime.sampled_at_ms = panel.verified_ms;
        if std::mem::take(&mut panel.fresh_snapshot) {
            // Move the immutable projection into the reader once. Only the session,
            // CAS stamp and editable targets are retained in the panel's document.
            let sample = std::mem::take(&mut panel.doc.as_mut().unwrap().live.as_mut().unwrap().snapshot);
            self.replace_contents(sample.window, sample.categories, sample.entries);
        }
        self.owner_panel = Some(panel);
    }
}
