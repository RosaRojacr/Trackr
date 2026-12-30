//! Modal presentation only. The original form/request retains all write guards.
use super::*;

impl Panel {
    pub(in super::super) fn category_dialog(&self) -> bool {
        !self.conflict_open() && match &self.mode {
            Mode::Stored => self.form.as_ref().is_some_and(|f| matches!(f.intent, Intent::Rename | Intent::Delete)),
            Mode::RemoveLive(_) => true,
            Mode::Request(d) => d.action == RequestAction::Exclude,
            _ => false,
        }
    }

    fn authored_category(&self, id: Uuid) -> Option<(&str, bool)> {
        let c = self.doc.as_ref()?.authored.categories.iter().find(|c| c.id == id)?;
        Some((&c.name, c.parent_id.is_some()))
    }

    fn delete_question(&self) -> (&'static str, String) {
        match &self.mode {
            Mode::Request(d) if d.group.is_some() => (category_menu::delete_title(false),
                format!("Remove “{}” from future requests? Files on disk stay unchanged.", d.label)),
            Mode::Request(d) => ("Remove Request Input?",
                format!("Exclude “{}” from future requests? History and files on disk stay unchanged.", d.label)),
            Mode::RemoveLive(t) => {
                let id = t.id.as_deref();
                let name = self.live().and_then(|l| l.entries.iter().find(|e| Some(e.id.as_str()) == id))
                    .map_or("the selected entry", |e| e.label.as_str());
                let effect = if id == Some("message_tip") {
                    "The branch moves back one message. The original stays in history."
                } else { "Files on disk stay unchanged." };
                ("Remove Live Entry?", format!("Remove “{name}” from the current OMP context? {effect}"))
            }
            Mode::Stored => match self.form.as_ref().map(|f| &f.target) {
                Some(Target::Category(id)) => {
                    let Some((name, child)) = self.authored_category(*id) else {
                        return (category_menu::delete_title(false), "This category is no longer available.".into());
                    };
                    (category_menu::delete_title(child), format!("Delete “{name}” and all its subcategories and entries for this agent? Future requests will omit their instructions. Source files stay unchanged."))
                }
                Some(Target::Entry(id)) => {
                    let entry = self.doc.as_ref().and_then(|d| d.authored.entries.iter().find(|e| e.id == *id));
                    let Some(e) = entry else { return ("Delete Entry?", "This entry is no longer available.".into()); };
                    let effect = if e.effect == Effect::NextRequest { "It will no longer be included in future requests." }
                        else { "This private reference is not sent to the provider." };
                    ("Delete Entry?", format!("Delete “{}” for this agent? {effect} Source files stay unchanged.", e.name))
                }
                Some(Target::Note(id)) => ("Delete Policy Note?", format!("Delete note {id} for this agent? It will no longer appear in future requests.")),
                _ => unreachable!("not a deletable owner target"),
            },
            _ => unreachable!("not a removal"),
        }
    }

    pub(in super::super) fn draw_category_dialog(&mut self, f: &mut Frame, scene: &mut Scene, pointer: Option<(u16, u16)>) {
        self.hits.clear();
        self.controls.clear();
        let busy = self.writing();
        let status = if busy { "Saving · waiting for the agent to confirm…" } else { self.message.as_str() };
        if let Some(form) = self.form.as_ref().filter(|form| form.intent == Intent::Rename) {
            let title = match form.target {
                Target::Entry(_) => "Rename Entry",
                Target::Category(id) => category_menu::rename_title(self.authored_category(id).is_some_and(|(_,child)| child)),
                _ => category_menu::rename_title(false),
            };
            let mut index = match self.focus { Some(Action::Save) => 1, Some(Action::Cancel) => 2, _ => 0 };
            let form = self.form.as_mut().unwrap();
            let name = &form.name.as_ref().unwrap().input;
            category_menu::rename_dialog(f, scene, &mut form.name_hits, title, name, status, &mut index, busy, pointer);
            self.focus = match index { 1 => Some(Action::Save), 2 => Some(Action::Cancel), _ => None };
            form.name_focus = self.focus.is_none();
            for hit in &form.name_hits {
                let action = match hit.target {
                    view::Target::ProjectRenameSave => Action::Save,
                    view::Target::ProjectCancel => Action::Cancel,
                    _ => continue,
                };
                self.hits.push((hit.rect, action));
            }
            return;
        }

        let (title, mut question) = self.delete_question();
        if !status.is_empty() { question.push_str("\n\n"); question.push_str(status); }
        if self.focus != Some(Action::Confirm) || !self.action_allowed(Action::Confirm) {
            self.focus = Some(Action::Cancel);
        }
        let actions = [Action::Confirm, Action::Cancel];
        let (panel, buttons) = view::decision_dialog(f, scene, title, IconKind::Delete, &question, ["Delete", "Cancel"], |i,r| {
            let enabled = self.action_allowed(actions[i]);
            (enabled && self.focus == Some(actions[i]), pointer.is_some_and(|(x,y)| view::contains(r,x,y)), enabled)
        });
        scene.native_overlay = true;
        scene.native_captions = panel.inner(Margin::new(1, 1));
        for (rect, action) in buttons.into_iter().zip(actions) {
            if !rect.is_empty() && self.action_allowed(action) { self.hits.push((rect, action)); }
        }
    }

    fn dialog_action(&mut self, action: Action) {
        if action == Action::Save && !self.action_allowed(action) && !self.paper_locked() && !self.writing() {
            self.message = "Choose a different name. Use one line, up to 128 UTF-8 bytes.".into();
            return;
        }
        self.act(action);
    }

    pub(in super::super) fn category_dialog_key(&mut self, k: KeyEvent, c: &mut Clipboard) {
        if self.writing() { return; }
        if k.code == KeyCode::Esc { return self.act(Action::Cancel); }
        if let Some(form) = self.form.as_mut().filter(|form| form.intent == Intent::Rename) {
            let input = &form.name.as_ref().unwrap().input;
            if focus::motion(k) && !(form.name_focus && input.keeps_arrow(k, 128, false)
                && matches!(k.code, KeyCode::Left | KeyCode::Right)) {
                let stops = form.name_hits.iter().filter_map(|hit| Some((hit.rect, match hit.target {
                    view::Target::ProjectNameInput { .. } => None,
                    view::Target::ProjectRenameSave => Some(Action::Save),
                    view::Target::ProjectCancel => Some(Action::Cancel),
                    _ => return None,
                })));
                if let Some(next) = focus::destination(stops, Some(self.focus), k) {
                    self.focus = next;
                    form.name_focus = next.is_none();
                }
            } else if control(k) == Some('s') || k.code == KeyCode::Enter && form.name_focus {
                self.dialog_action(Action::Save);
            } else if form.name_focus {
                if !self.paper_locked() { self.message.clear(); }
                if control(k) == Some('v') {
                    match c.paste() { Ok(text) => self.paste(&text), Err(error) => self.message = error }
                } else { self.form_key(k, c); }
            } else if k.code == KeyCode::Enter && let Some(action) = self.focus {
                self.dialog_action(action);
            }
            return;
        }
        if focus::motion(k) {
            if let Some(next) = focus::destination(self.hits.iter().copied(), self.focus, k) { self.focus = Some(next); }
        } else if k.code == KeyCode::Enter && let Some(action) = self.focus
            && self.hits.iter().any(|(_,a)| *a == action) {
            self.act(action);
        }
    }

    pub(in super::super) fn category_dialog_mouse(&mut self, m: MouseEvent) {
        if self.writing() || m.kind != MouseEventKind::Down(MouseButton::Left) { return; }
        if let Some((_,action)) = self.hits.iter().find(|(rect,_)| view::contains(*rect, m.column, m.row)) {
            return self.dialog_action(*action);
        }
        if let Some(form) = self.form.as_mut().filter(|form| form.intent == Intent::Rename)
            && let Some(name) = &mut form.name
            && category_menu::point_name(&form.name_hits, &mut name.input, m) {
            self.focus = None;
            form.name_focus = true;
        }
    }
}
