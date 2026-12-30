use super::*;
use herdr_trackr::inspection::owner::authored::Authored;
use working::Command;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Intent { Choose, Category, Entry, Note, Rename, Body, ToolField, PolicyBody, Move, Delete, Exclude, Restore }
impl Intent {
    pub(super) fn origin_scoped(self) -> bool { matches!(self, Self::Exclude | Self::Restore) }
}
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Control { Choice(Intent), Live, Name, Body, Effect, Rename, Destination(usize), Raw }

pub(super) struct Form {
    pub(super) revision: u64,
    pub(super) scope: Option<LiveScope>,
    pub(super) target: Target,
    pub(super) intent: Intent,
    pub(super) parent: Option<Uuid>,
    pub(super) destinations: Vec<(Option<Uuid>, String)>,
    pub(super) index: usize,
    pub(super) effect: Effect,
    pub(super) name: Option<Editor>,
    pub(super) name_focus: bool,
    pub(super) name_hits: Vec<view::Hit>,
    pub(super) field: Option<viewer::FieldEdit>,
}

impl Target {
    fn node(&self) -> Option<Uuid> {
        match self { Self::Category(id) | Self::Entry(id) => Some(*id), _ => None }
    }
    fn present(&self, doc: &OwnerDocument) -> bool {
        match self {
            Self::Root | Self::Generated => true,
            Self::BuiltinCategory(id) => runtime::group(id).is_some(),
            Self::Session | Self::RequestRoot | Self::RequestGroup => false, // Projection boundaries, never authoring destinations.
            Self::Entry(id) => doc.authored.entries.iter().any(|e| e.id == *id),
            Self::Category(id) => doc.authored.categories.iter().any(|e| e.id == *id),
            Self::Note(id) => doc.notes.iter().any(|e| e.id == *id),
            Self::Live(id) => doc.live.as_ref().is_some_and(|l| l.entries.iter().any(|e| e.id == *id)),
            Self::Request(epoch,id) => doc.live_scope.as_ref().is_some_and(|s| s.epoch == *epoch)
                && doc.live.as_ref().and_then(|l| l.request_inputs.as_ref()?.row(id)).is_some(),
            Self::Add => doc.live.as_ref().is_some_and(|l| l.edit_guards.iter().any(|g| g.id == "add")),
            Self::Exclusion(s,o) => doc.exclusions.iter().any(|e| &e.session_id == s && &e.origin_id == o),
            Self::Origin(s,o) => doc.origins.iter().any(|e| &e.session_id == s && &e.origin_id == o),
        }
    }
    fn parent(&self, tree: &Authored) -> Option<Uuid> {
        match self {
            Self::Category(id) => tree.categories.iter().find(|c| c.id == *id)?.parent_id,
            Self::Entry(id) => tree.entries.iter().find(|e| e.id == *id)?.parent_id,
            _ => None,
        }
    }
}

impl Form {
    pub(super) fn saved_effect(&self) -> &'static str {
        match self.intent {
            Intent::Rename if matches!(self.target, Target::BuiltinCategory(_)) => "Display name saved · no provider change.",
            Intent::Category | Intent::Move | Intent::Rename => "Layout saved. Requests stay the same.",
            Intent::Entry | Intent::Body | Intent::ToolField if self.effect == Effect::Reference => "Saved as a private reference · not sent to the provider.",
            Intent::Delete => "Removed for this agent. Live OMP messages are unchanged.",
            _ => "Saved for future requests. Provider use is still unconfirmed.",
        }
    }
    fn name(&self) -> Option<&str> { Some(&self.name.as_ref()?.input.text) }
    fn destination(&self) -> Option<Uuid> { self.destinations.get(self.index).and_then(|(id, _)| *id) }
    pub(super) fn valid(&self, doc: &OwnerDocument, editor: Option<&Editor>) -> bool {
        if !self.target.present(doc) { return false; }
        let name_ok = self.name().is_some_and(|n| !n.trim().is_empty() && !n.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')));
        let text_ok = editor.is_some_and(|e| !e.input.text.trim().is_empty());
        match (self.intent, &self.target) {
            (Intent::Choose, _) => false,
            (Intent::Category, _) => name_ok,
            (Intent::Entry, _) => name_ok && text_ok,
            (Intent::Note, _) => text_ok,
            (Intent::Rename, Target::BuiltinCategory(id)) => name_ok && grouping::builtin_label(doc, id) != self.name(),
            (Intent::Rename, Target::Category(id)) => name_ok && doc.authored.categories.iter().any(|c| c.id == *id && Some(c.name.as_str()) != self.name()),
            (Intent::Rename, Target::Entry(id)) => name_ok && doc.authored.entries.iter().any(|c| c.id == *id && Some(c.name.as_str()) != self.name()),
            (Intent::Body, Target::Entry(id)) => text_ok && doc.authored.entries.iter().any(|c| c.id == *id
                && (c.effect != self.effect || editor.is_some_and(|e| e.input.text != c.text))),
            (Intent::ToolField, Target::Entry(id)) => self.field.as_ref().zip(editor).is_some_and(|(field, e)|
                e.input.text != field.original && field.problem(&e.input.text, e.generation, MAX_NOTE_BYTES).is_none() && doc.connected == Some(true)
                && doc.authored.entries.iter().any(|c| c.id == *id && c.effect == Effect::Reference && field.matches_source(&c.text))),
            (Intent::PolicyBody, Target::Note(id)) => text_ok && doc.notes.iter().any(|n| n.id == *id && editor.is_some_and(|e| e.input.text != n.text)),
            (Intent::Move, t) => !self.destinations.is_empty() && t.parent(&doc.authored) != self.destination(),
            (Intent::Delete | Intent::Restore | Intent::Exclude, _) => true,
            _ => false,
        }
    }
    pub(super) fn operation(&self, editor: Option<&Editor>) -> Option<Operation> {
        use Intent::*;
        let text = || editor.map(|e| e.input.text.clone());
        let name = || self.name().map(str::to_owned);
        let change = match (&self.intent, &self.target) {
            (Category, _) => Change::CreateCategory { parent_id: self.parent, name: name()? },
            (Entry, _) => Change::CreateEntry { parent_id: self.parent, name: name()?, text: text()?, effect: self.effect },
            (Rename, Target::BuiltinCategory(id)) => return Some(Operation::RenameBuiltinCategory { category: (*id).into(), name: name()? }),
            (Rename, t) => Change::Rename { id: t.node()?, name: name()? },
            (Move, t) => Change::Move { id: t.node()?, parent_id: self.destination() },
            (Body, Target::Entry(id)) => Change::EditEntry { id: *id, text: text()?, effect: self.effect },
            (ToolField, Target::Entry(id)) => Change::EditEntry { id: *id,
                text: self.field.as_ref()?.replaced(&editor?.input.text), effect: Effect::Reference },
            (Delete, Target::Note(id)) => return Some(Operation::Remove { id: *id }),
            (Delete, Target::Category(id)) => Change::DeleteSubtree { id: *id },
            (Delete, t) => Change::Delete { id: t.node()? },
            (Note, _) => return Some(Operation::Add { text: text()? }),
            (PolicyBody, Target::Note(id)) => return Some(Operation::Replace { id: *id, text: text()? }),
            (Exclude, Target::Origin(s,o)) => return Some(Operation::Exclude { session_id: s.clone(), origin_id: o.clone() }),
            (Restore, Target::Exclusion(s,o)) => return Some(Operation::Restore { session_id: s.clone(), origin_id: o.clone() }),
            _ => return None,
        };
        Some(Operation::Author { change })
    }
    // Newly minted IDs come only from a single CAS response to our exact revision,
    // never a matching title, body, position, or a later, uncorrelated sample.
    pub(super) fn receipt(&self, old: &OwnerDocument, doc: &OwnerDocument, editor: Option<&Editor>) -> Option<Target> {
        if old.revision != self.revision || Some(doc.revision) != self.revision.checked_add(1) { return None; }
        let text = editor.map(|e| e.input.text.as_str());
        let target = match (&self.intent, &self.target) {
            (Intent::Category, _) => {
                let mut fresh = doc.authored.categories.iter().filter(|c| !old.authored.categories.iter().any(|o| o.id == c.id));
                let c = fresh.next()?;
                if fresh.next().is_some() || c.parent_id != self.parent || Some(c.name.as_str()) != self.name() { return None; }
                Target::Category(c.id)
            }
            (Intent::Entry, _) => {
                let mut fresh = doc.authored.entries.iter().filter(|c| !old.authored.entries.iter().any(|o| o.id == c.id));
                let c = fresh.next()?;
                if fresh.next().is_some() || c.parent_id != self.parent || Some(c.name.as_str()) != self.name() || c.effect != self.effect || Some(c.text.as_str()) != text { return None; }
                Target::Entry(c.id)
            }
            (Intent::Note, _) => {
                let mut fresh = doc.notes.iter().filter(|n| !old.notes.iter().any(|o| o.id == n.id));
                let n = fresh.next()?;
                if fresh.next().is_some() || Some(n.text.as_str()) != text { return None; }
                Target::Note(n.id)
            }
            (Intent::Rename, Target::BuiltinCategory(id)) if doc.policy_revision == old.policy_revision
                && doc.category_names.get(*id)?.as_str() == self.name()? => self.target.clone(),
            (Intent::Rename, Target::Category(id)) if doc.authored.categories.iter().any(|c| c.id == *id && Some(c.name.as_str()) == self.name()) => self.target.clone(),
            (Intent::Rename, Target::Entry(id)) if doc.authored.entries.iter().any(|c| c.id == *id && Some(c.name.as_str()) == self.name()) => self.target.clone(),
            (Intent::Body, Target::Entry(id)) if doc.authored.entries.iter().any(|c| c.id == *id && c.effect == self.effect && Some(c.text.as_str()) == text) => self.target.clone(),
            (Intent::ToolField, Target::Entry(id)) => {
                let field = self.field.as_ref()?;
                let old_entry = old.authored.entries.iter().find(|e| e.id == *id && e.effect == Effect::Reference)?;
                let entry = doc.authored.entries.iter().find(|e| e.id == *id)?;
                if !field.matches_source(&old_entry.text) || entry.name != old_entry.name || entry.parent_id != old_entry.parent_id
                    || doc.policy_revision != old.policy_revision || entry.effect != Effect::Reference || entry.text != field.replaced(text?) { return None; }
                self.target.clone()
            }
            (Intent::PolicyBody, Target::Note(id)) if doc.notes.iter().any(|n| n.id == *id && Some(n.text.as_str()) == text) => self.target.clone(),
            (Intent::Move, t) if t.present(doc) && t.parent(&doc.authored) == self.destination() => t.clone(),
            (Intent::Delete, Target::Category(id)) => {
                if !old.authored.confirms_subtree_removal(*id, &doc.authored) { return None; }
                self.target.parent(&old.authored).map_or(Target::Root, Target::Category)
            }
            (Intent::Delete, t) if !t.present(doc) => t.parent(&old.authored).map_or(Target::Root, Target::Category),
            (Intent::Exclude, Target::Origin(s,o)) => {
                let t = Target::Exclusion(s.clone(),o.clone()); if !t.present(doc) { return None; } t
            }
            (Intent::Restore, Target::Exclusion(s,o)) if !self.target.present(doc) => {
                let t = Target::Origin(s.clone(),o.clone()); if t.present(doc) { t } else { Target::Root }
            }
            _ => return None,
        };
        Some(target)
    }
}

enum Plan { Live, Request(RequestAction), Stored(Intent) }
impl Panel {
    pub(in super::super) fn paper_active(&self) -> bool { !self.can_leave() }
    pub(in super::super) fn paper_view(&mut self, formatted: bool) { self.formatted = formatted; }
    pub(in super::super) fn paper_allowed(&self, target: &Target, command: Command) -> bool {
        self.plan(target, command).is_ok()
    }
    pub(in super::super) fn paper_point(&mut self, target: Target, scalar: usize) {
        if self.paper_active() || !matches!(target, Target::Live(_) | Target::Entry(_) | Target::Note(_) | Target::Request(_, _)) { return; }
        self.paper_command(target, Command::Write);
        if let Some(editor) = self.editor.as_mut() { editor.point_scalar(scalar); }
    }
    pub(in super::super) fn editable_reference(&self, id: Uuid, source: &str) -> bool {
        self.paper_allowed(&Target::Entry(id), Command::Write) && self.doc.as_ref().is_some_and(|d|
            d.connected == Some(true) && d.live_scope.as_ref().is_some_and(|s| !s.epoch.is_nil() && !s.session_id.is_empty())
                && d.authored.entries.iter().any(|e| e.id == id && e.effect == Effect::Reference && e.text == source))
    }
    pub(in super::super) fn paper_tool_field(&mut self, id: Uuid, source: &str, field: &viewer::ToolField) {
        let target = Target::Entry(id);
        if !self.editable_reference(id, source) {
            self.message = "This field is read-only. Refresh the private reference.".into(); return;
        }
        let Some(field) = viewer::FieldEdit::capture(source, field) else {
            self.message = "The field is missing, matches more than once or has the wrong JSON type. Nothing changed.".into(); return;
        };
        self.begin_form(target, Intent::ToolField);
        self.formatted = false;
        self.editor = Some(Editor::new(id, Some(&field.original), MAX_NOTE_BYTES));
        self.form.as_mut().unwrap().field = Some(field);
    }
    pub(in super::super) fn paper_command(&mut self, target: Target, command: Command) {
        if (command == Command::Write || command == Command::Edit && !matches!(target, Target::Entry(_)))
            && self.resume_draft(&target) { return; }
        match self.plan(&target, command) {
            Ok(Plan::Live) => self.begin_live(match &target { Target::Live(id) => Some(id), _ => None }, matches!(command, Command::Delete)),
            Ok(Plan::Request(action)) => self.begin_request(&target, action),
            Ok(Plan::Stored(intent)) => self.begin_form(target, intent),
            Err(reason) => self.message = reason.into(),
        }
    }
    fn plan(&self, target: &Target, command: Command) -> Result<Plan, &'static str> {
        if self.paper_active() && !self.can_blur() { return Err("Save or cancel the open change first."); }
        if command == Command::Delete && (self.parked_text(target).is_some()
            || matches!(target, Target::Category(id) if self.edited_descendant(*id))) {
            return Err("Save or discard this edit before deleting its source.");
        }
        let doc = self.doc.as_ref().ok_or("Read-only. Trackr can’t verify which entry to edit.")?;
        if self.target.is_none() { return Err("Read-only. Refresh this agent’s context before editing."); }
        let intent = match (command, target) {
            (Command::New | Command::Browse, _) => Intent::Choose,
            (Command::Edit | Command::Write, Target::Add)
            | (Command::Edit | Command::Write | Command::Delete, Target::Live(_)) => {
                let remove = command == Command::Delete;
                if remove && self.observing() { return Err(OBSERVED_READ_ONLY); }
                let id = match target { Target::Live(id) => id.as_str(), _ => "add" };
                return self.guarded_live(id,remove).filter(|live| matches!(target, Target::Add) || live.entries.iter().any(|entry| entry.id == id))
                    .map(|_| Plan::Live).ok_or("Read-only. Trackr couldn’t verify the live entry.");
            }
            (Command::Edit | Command::Write | Command::Delete, Target::Request(_, id)) => {
                if self.observing() { return Err(OBSERVED_READ_ONLY); }
                let row = self.request_row(id).ok_or("Read-only. No current list of request inputs is available.")?;
                let action = match command {
                    Command::Delete => RequestAction::Exclude,
                    _ if row.effect == RequestEffect::Excluded => RequestAction::Restore,
                    _ => RequestAction::Replace,
                };
                return self.can_request(target,action).then_some(Plan::Request(action))
                    .ok_or("This action isn’t allowed for the selected input.");
            }
            (Command::NewSubcategory, Target::Category(_)) => Intent::Category,
            (Command::Edit, Target::Entry(_)) => Intent::Rename,
            (Command::Write, Target::Entry(_)) => Intent::Body,
            (Command::Edit | Command::Write, Target::BuiltinCategory(_) | Target::Category(_)) => Intent::Rename,
            (Command::Edit | Command::Write, Target::Note(_)) => Intent::PolicyBody,
            (Command::Move, Target::Entry(_) | Target::Category(_)) => Intent::Move,
            (Command::Delete, Target::Note(_) | Target::Category(_) | Target::Entry(_)) => Intent::Delete,
            (Command::Delete, Target::Origin(s,o)) if !s.is_empty() && !o.is_empty() && !doc.exclusions.iter().any(|e| &e.session_id == s && &e.origin_id == o) => Intent::Exclude,
            (Command::Edit | Command::Write | Command::Delete, Target::Exclusion(s,o)) if !s.is_empty() && !o.is_empty() => Intent::Restore,
            _ => return Err("This selection is read-only."),
        };
        if intent.origin_scoped() && self.observing() { return Err(OBSERVED_READ_ONLY); }
        if self.stored_locked() || intent.origin_scoped() && self.locked() {
            return Err("Read-only. Refresh this agent’s context before editing.");
        }
        // New is independent of the source row; only authored destinations need
        // to remain bound when opening the chooser.
        if (intent != Intent::Choose || matches!(target, Target::Category(_) | Target::Entry(_))) && !target.present(doc) {
            return Err("Read-only. Trackr can’t verify which entry to edit.");
        }
        Ok(Plan::Stored(intent))
    }
    pub(super) fn guarded_live(&self, id: &str, remove: bool) -> Option<&LiveContext> {
        // A known target may seed a text draft, never a write. Removal cannot
        // start without an idle sample; text Save revalidates before sending.
        let locked = if remove { self.locked() } else { self.stored_locked() };
        if locked { return None; }
        self.live().filter(|live| self.has_live_guard(live,id))
    }
    fn has_live_guard(&self, live: &LiveContext, id: &str) -> bool {
        !live.stamp.is_empty() && self.doc.as_ref().is_some_and(|d| d.connected == Some(true)
            && d.live_scope.as_ref().is_some_and(|s| !s.epoch.is_nil() && s.session_id == live.session_id && !s.session_id.is_empty()))
            && live.edit_guards.iter().any(|g| g.id == id)
    }
    fn begin_live(&mut self, id: Option<&str>, remove: bool) {
        let Some(live) = self.guarded_live(id.unwrap_or("add"),remove) else {
            self.message = "No verified OMP entry is available.".into(); return;
        };
        let Some(target) = LiveTarget::new(live, id) else { self.message = "Read-only. Trackr couldn’t verify the entry.".into(); return };
        let saved = if let Some(id) = id {
            let Some(entry) = live.entries.iter().find(|e| e.id == id) else { return }; Some(entry.text.as_str())
        } else { None };
        self.editor = (!remove).then(|| Editor::new(Uuid::nil(), saved, MAX_LIVE_BYTES));
        self.mode = if remove { Mode::RemoveLive(target) } else { Mode::Edit(target) };
        self.form = None;
        self.focus = None;
        self.message.clear(); self.hits.clear(); self.controls.clear();
    }
    pub(super) fn begin_form(&mut self, target: Target, intent: Intent) {
        let Some(doc) = self.doc.as_ref() else { return };
        let target = match (intent, &target) {
            (Intent::Choose, Target::Category(_)) => target,
            (Intent::Choose, _) => target.parent(&doc.authored).map_or(Target::Root, Target::Category),
            _ => target,
        };
        let parent = match target { Target::Category(id) => Some(id), _ => target.parent(&doc.authored) };
        let mut form = Form { intent, revision: doc.revision, scope: doc.live_scope.clone(), parent,
            index: 0, destinations: Vec::new(), effect: Effect::Reference, target, name: None, name_focus: false, name_hits: Vec::new(), field: None };
        let mut body = None;
        match intent {
            Intent::Category | Intent::Entry | Intent::Rename => {
                let name = if intent == Intent::Rename { match form.target {
                    Target::Entry(id) => doc.authored.entries.iter().find(|e| e.id == id).map(|e| e.name.as_str()),
                    Target::Category(id) => doc.authored.categories.iter().find(|e| e.id == id).map(|e| e.name.as_str()),
                    Target::BuiltinCategory(id) => grouping::builtin_label(doc, id),
                    _ => None,
                } } else { None };
                form.name = Some(Editor::new(Uuid::nil(), name, 128));
                form.name_focus = true;
                if intent == Intent::Entry { body = Some(Editor::new(Uuid::nil(), None, MAX_NOTE_BYTES)); }
            }
            Intent::Body => {
                let Target::Entry(id) = form.target else { return };
                let Some(e) = doc.authored.entries.iter().find(|e| e.id == id) else { return };
                form.effect = e.effect;
                body = Some(Editor::new(id, Some(&e.text), MAX_NOTE_BYTES));
            }
            Intent::PolicyBody => {
                let Target::Note(id) = form.target else { return };
                let Some(n) = doc.notes.iter().find(|n| n.id == id) else { return };
                body = Some(Editor::new(id, Some(&n.text), MAX_NOTE_BYTES));
            }
            Intent::Note => body = Some(Editor::new(Uuid::nil(), None, MAX_NOTE_BYTES)),
            Intent::Move => {
                form.destinations.push((None, "Root".into()));
                for c in &doc.authored.categories {
                    let mut ancestors = std::iter::successors(Some(c), |a| doc.authored.categories.iter().find(|p| Some(p.id) == a.parent_id));
                    if !ancestors.any(|a| form.target == Target::Category(a.id)) {
                        form.destinations.push((Some(c.id), format!("{} · {}", c.name, c.id)));
                    }
                }
            }
            _ => {}
        }
        self.mode = Mode::Stored; self.form = Some(form); self.editor = body;
        self.focus = None;
        self.message.clear(); self.hits.clear(); self.controls.clear();
    }
    pub(super) fn name_focus(&self) -> bool { self.form.as_ref().is_some_and(|f| f.name_focus) }
    pub(super) fn field_editor(&mut self) -> Option<&mut Editor> {
        if self.name_focus() { self.form.as_mut()?.name.as_mut() } else { self.editor.as_mut() }
    }
    pub(super) fn control_mouse(&mut self, m: MouseEvent) -> bool {
        if m.kind != MouseEventKind::Down(MouseButton::Left) { return false; }
        let Some((_, ctl)) = self.controls.iter().find(|(r,_)| view::contains(*r, m.column,m.row)) else { return false; };
        let ctl = *ctl;
        self.choose(ctl);
        !matches!(ctl, Control::Name | Control::Body)
    }
    fn choose(&mut self, ctl: Control) {
        if self.writing() || self.conflict_open() { return; }
        if ctl != Control::Live && self.paper_locked() { return; }
        if ctl == Control::Raw { self.formatted = false; return; }
        let Some(form) = self.form.as_mut() else { return };
        match ctl {
            Control::Choice(i) if form.intent == Intent::Choose => { let target = form.target.clone(); self.begin_form(target,i); }
            Control::Live if form.intent == Intent::Choose => self.begin_live(None,false),
            Control::Name | Control::Body => form.name_focus = ctl == Control::Name,
            Control::Effect if matches!(form.intent, Intent::Body | Intent::Entry) => form.effect = match form.effect {
                Effect::Reference => Effect::NextRequest, Effect::NextRequest => Effect::Reference,
            },
            Control::Rename if form.intent == Intent::Body => {
                if self.editor.as_ref().is_some_and(|e| e.generation != 0) || self.doc.as_ref().is_some_and(|d|
                    d.authored.entries.iter().any(|e| form.target == Target::Entry(e.id) && e.effect != form.effect)) {
                    self.message = "Save or discard your changes to the text or how it’s used before renaming.".into(); return;
                }
                let target = form.target.clone(); self.begin_form(target, Intent::Rename);
            }
            Control::Destination(i) if i < form.destinations.len() => form.index = i,
            _ => {}
        }
    }
    pub(super) fn form_key(&mut self, k: KeyEvent, clipboard: &mut Clipboard) {
        if self.writing() { return; }
        if control(k) == Some('s') { self.act(Action::Save); return; }
        let Some(form) = self.form.as_ref() else { return };
        match (form.intent, k.code) {
            (Intent::Choose, KeyCode::Char(c)) => match c.to_ascii_lowercase() {
                'c' => self.choose(Control::Choice(Intent::Category)), 'e' => self.choose(Control::Choice(Intent::Entry)),
                'p' => self.choose(Control::Choice(Intent::Note)), 'l' => self.choose(Control::Live), _ => {}
            },
            (Intent::Delete | Intent::Exclude | Intent::Restore | Intent::Move, KeyCode::Enter) => self.act(Action::Confirm),
            (Intent::Move, KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End) => {
                let last = form.destinations.len().saturating_sub(1);
                self.choose(Control::Destination(match k.code { KeyCode::Up => form.index.saturating_sub(1), KeyCode::Down => (form.index+1).min(last), KeyCode::Home => 0, _ => last }));
            }
            (Intent::Entry, KeyCode::Tab | KeyCode::BackTab) => self.choose(if form.name_focus { Control::Body } else { Control::Name }),
            (Intent::Entry | Intent::Body, KeyCode::F(4)) => self.choose(Control::Effect),
            (Intent::Body, KeyCode::F(2)) => self.choose(Control::Rename),
            (_, KeyCode::Enter) if form.name_focus => { if form.intent == Intent::Entry { self.choose(Control::Body); } else { self.act(Action::Save); } }
            _ if !self.paper_locked() || matches!(control(k), Some('a' | 'c')) => {
                let formatted = self.formatted && !self.name_focus();
                if let Some(e) = self.field_editor() && let Err(err) = e.key(k,formatted,clipboard) { self.message = err; }
            }
            _ => {}
        }
    }
}
