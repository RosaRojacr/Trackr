//! Private owner preset dialogs pin a selection and a verified session; archive bytes never enter the TUI.
use super::*;
use crate::tui::{input::Input, project_files::{self, PickAction, PickerResult}, view::{Geometry, NameAction, Target}};
use herdr_trackr::{context_client::OwnerFailure, inspection::{owner::OwnerDocument, valid_preset_name}};
use owner::{PresetCommand, PresetTarget};
use std::{path::PathBuf, sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc::{self, Receiver, TryRecvError}}};

enum Form {
    Save { input: Input, focus: usize, caption: String, error: String },
    Listing(owner::Reply),
    Choosing { names: Vec<String>, picker: Picker },
    Submitted { filename: String, save: bool, reply: owner::Reply },
}

struct Picker {
    cancel: Arc<AtomicBool>,
    result: Receiver<PickerResult>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Picker {
    fn start(directory: PathBuf, category: bool) -> anyhow::Result<Self> {
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, result) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new().spawn(move || {
            let _ = tx.send(project_files::pick_preset_file(&directory, category, &stop));
        })?;
        Ok(Self { cancel, result, worker: Some(worker) })
    }
}
impl Drop for Picker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

pub(super) struct Dialog {
    guard: owner::PresetGuard,
    form: Form,
    geometry: Geometry,
}

impl Dialog {
    pub(super) fn submitted(&self) -> bool { matches!(self.form, Form::Submitted { .. }) }

    pub(super) fn active(&self, pointer: Option<(u16, u16)>) -> bool {
        !matches!(self.form, Form::Save { .. }) || pointer.is_some_and(|(x,y)| self.geometry.hits.iter().any(|h|
            matches!(h.target, Target::ProjectRenameSave | Target::ProjectCancel) && view::contains(h.rect,x,y)))
    }

    pub(super) fn draw(&mut self, frame: &mut Frame, scene: &mut Scene, pointer: Option<(u16,u16)>) -> Option<Rect> {
        self.geometry.hits.clear();
        let Form::Save { input, focus, caption, error } = &mut self.form else { return None; };
        let title = if self.guard.target.category() { "Save Category Preset" } else { "Save Context Preset" };
        let feedback;
        let status = if error.is_empty() { &*caption } else { feedback = format!("{caption}\n{error}"); &feedback };
        let elapsed = scene.elapsed_ms;
        Some(view::name_dialog(frame, scene, &mut self.geometry.hits, title, IconKind::Save,
            "Preset name (without .zip)", input, status, focus, true, false,
            |_, r| pointer.is_some_and(|(x,y)| view::contains(r,x,y)), elapsed))
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Form::Save { input, focus: 0, error, .. } = &mut self.form {
            input.insert(text, 100, false);
            error.clear();
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> PickAction {
        if self.submitted() { return PickAction::None; }
        if key.code == KeyCode::Esc { return PickAction::Close; }
        match &mut self.form {
            Form::Save { input, focus, error, .. } => {
                error.clear();
                match view::name_key(key, &self.geometry.hits, focus, input, true) {
                    NameAction::None => PickAction::None, NameAction::Save => PickAction::Open, NameAction::Cancel => PickAction::Close,
                }
            }
            _ => PickAction::None,
        }
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> PickAction {
        match &mut self.form {
            Form::Save { input, focus, .. } if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
                match self.geometry.target(mouse.column, mouse.row).map(|(target, _)| target) {
                    Some(Target::ProjectNameInput { lines, left, content }) => {
                        *focus = 0;
                        input.place_cursor(&lines, 0, left + usize::from(mouse.column.saturating_sub(content.x)));
                        PickAction::None
                    }
                    Some(Target::ProjectRenameSave) => PickAction::Open,
                    Some(Target::ProjectCancel) | None => PickAction::Close,
                    _ => PickAction::None,
                }
            }
            _ => PickAction::None,
        }
    }
}

impl Inspector {
    pub(super) fn preset_target(&self, save: bool) -> Option<PresetTarget> {
        if self.page != Page::Live || self.working.active { return None; }
        let node @ Node::Category(_) = *self.rows.get(self.row)? else { return None; };
        let target = match self.owner_tree.target(node)? {
            owner::Target::Session => PresetTarget::Session,
            owner::Target::Root if !save => PresetTarget::Root,
            owner::Target::Category(id) => PresetTarget::Category(*id),
            _ => return None,
        };
        self.owner_panel.as_ref()?.preset_available(target).then_some(target)
    }

    // Footer hits belong to the last painted selection. A refresh can move or
    // remove that row before the next input event, even before a modal opens.
    pub(super) fn bind_preset_footer(&mut self) {
        let Some(target) = self.preset_target(false) else { self.rendered_preset = None; return; };
        let panel = self.owner_panel.as_ref().unwrap();
        if !self.rendered_preset.as_ref().is_some_and(|g| g.target == target && panel.preset_current(g)) {
            self.rendered_preset = panel.pin_preset(target);
        }
    }

    pub(super) fn open_preset(&mut self, save: bool) {
        if self.preset.is_some() { return; }
        let Some(guard) = self.rendered_preset.take() else { return; };
        let target = guard.target;
        if self.preset_target(save) != Some(target) || !self.owner_panel.as_ref().is_some_and(|p| p.preset_current(&guard)) {
            self.preset_failure(OwnerFailure::Conflict.into()); return;
        }
        let panel = self.owner_panel.as_ref().unwrap();
        let form = if save {
            let Node::Category(group) = self.rows[self.row] else { return; };
            let (prefill, caption) = if target.category() {
                let mut path = String::from("Category: ");
                self.grouping.path(group, &mut path);
                (self.grouping.label(group), path)
            } else { ("", format!("Session: {}", self.agent)) };
            Form::Save { input: Input::new(prefill), focus: 0, caption, error: String::new() }
        } else {
            match panel.preset_request(&guard, PresetCommand::List) {
                Ok(reply) => { self.notice = "Loading private presets…".into(); Form::Listing(reply) }
                Err(error) => { self.preset_failure(error); return; }
            }
        };
        self.preset = Some(Box::new(Dialog { guard, form, geometry: Geometry::default() }));
    }

    fn preset_current(&self, dialog: &Dialog) -> bool {
        self.preset_target(false) == Some(dialog.guard.target)
            && self.owner_panel.as_ref().is_some_and(|p| p.preset_current(&dialog.guard))
    }

    pub(super) fn preset_action(&mut self, action: PickAction) {
        let Some(dialog) = self.preset.as_mut() else { return; };
        if dialog.submitted() { return; }
        match action {
            PickAction::None => return,
            PickAction::Close => { self.preset = None; self.notice.clear(); return; }
            PickAction::Open => {}
        }
        let Form::Save { input, error, .. } = &mut dialog.form else { return; };
        if !valid_preset_name(&input.text) {
            *error = "Use up to 251 bytes. Omit .zip, path separators, a leading dot and spaces at either end.".into();
            return;
        }
        let name = input.text.clone();
        self.submit_preset(name, true);
    }

    fn submit_preset(&mut self, name: String, save: bool) {
        let Some(dialog) = &self.preset else { return; };
        if !self.preset_current(dialog) { self.preset_failure(OwnerFailure::Conflict.into()); return; }
        let filename = format!("{name}.zip");
        let command = if save { PresetCommand::Save(name) } else { PresetCommand::Load(name) };
        match self.owner_panel.as_ref().unwrap().preset_request(&dialog.guard, command) {
            Ok(reply) => {
                self.notice = match (save, dialog.guard.target.category()) {
                    (true, true) => "Saving category preset…", (false, true) => "Adding category from preset…",
                    (true, false) => "Saving context preset…", (false, false) => "Replacing the selected agent’s context…",
                }.into();
                self.preset.as_mut().unwrap().form = Form::Submitted { filename, save, reply };
            }
            Err(error) => self.preset_failure(error),
        }
    }

    pub(super) fn poll_preset(&mut self) {
        let Some(dialog) = &self.preset else { return; };
        if !dialog.submitted() && !self.preset_current(dialog) { self.preset_failure(OwnerFailure::Conflict.into()); return; }
        match &dialog.form {
            Form::Save { .. } => {}
            Form::Choosing { names, picker } => match picker.result.try_recv() {
                Err(TryRecvError::Empty) => {}
                Ok(PickerResult::Cancelled) => { self.preset = None; self.notice.clear(); }
                Ok(PickerResult::Explorer(reason)) => { self.preset = None; self.notice = format!("Cannot open preset: {reason}"); }
                Err(TryRecvError::Disconnected) => { self.preset = None; self.notice = "Lost contact with the preset file picker.".into(); }
                Ok(PickerResult::Selected(filename)) => match listed_name(names, &filename) {
                    Some(name) => self.submit_preset(name.to_owned(), false),
                    None => self.preset_failure(OwnerFailure::Conflict.into()),
                },
            },
            Form::Listing(reply) | Form::Submitted { reply, .. } => {
                let result = match reply.try_recv() {
                    Ok(result) => result,
                    Err(TryRecvError::Empty) => return,
                    Err(TryRecvError::Disconnected) => Err(OwnerFailure::Unknown.into()),
                };
                // A sent write may already have committed. Consume its reply before
                // rereading; never attribute it to a different selection or replay it.
                if dialog.submitted() && !self.preset_current(dialog) { self.preset_failure(OwnerFailure::Unknown.into()); return; }
                let result = result.and_then(|receipt| self.finish_preset(receipt));
                if let Err(error) = result { self.preset_failure(error); }
            }
        }
    }

    fn finish_preset(&mut self, receipt: OwnerDocument) -> anyhow::Result<()> {
        let dialog = self.preset.as_mut().ok_or(OwnerFailure::Unknown)?;
        if matches!(dialog.form, Form::Listing(_)) {
            let target = dialog.guard.target;
            let names = receipt.presets.ok_or(OwnerFailure::Invalid)?;
            let directory = receipt.preset_directory.filter(|d| d.is_absolute()
                && d.file_name().and_then(|n| n.to_str()) == Some(target.collection())).ok_or(OwnerFailure::Invalid)?;
            let picker = Picker::start(directory, target.category())?;
            self.notice = if target.category() { "Choose a category preset…" } else { "Choose a full-session preset…" }.into();
            dialog.form = Form::Choosing { names, picker };
            return Ok(());
        }
        let Form::Submitted { filename, save, .. } = &dialog.form else { return Err(OwnerFailure::Unknown.into()); };
        if receipt.preset.as_deref() != Some(filename.as_str()) { return Err(OwnerFailure::Unknown.into()); }
        self.notice = if *save {
            format!("Saved {} preset {filename}.", if dialog.guard.target.category() { "category" } else { "context" })
        } else { format!("Loaded {filename}. Refreshing live context…") };
        self.preset = None;
        if let Some(panel) = &mut self.owner_panel { panel.reread_preset(false); }
        Ok(())
    }

    fn preset_failure(&mut self, error: anyhow::Error) {
        self.preset = None;
        let cause = error.downcast_ref::<OwnerFailure>();
        let denied = matches!(cause, Some(OwnerFailure::Denied));
        if denied { self.reset_sample(); }
        self.notice = match cause {
            Some(OwnerFailure::Denied) => "You don’t have permission to use this agent’s presets.",
            Some(OwnerFailure::Conflict) => "The preset or context changed. Reopen it after the refresh; no automatic retry.",
            Some(OwnerFailure::Nonportable) => "Nothing changed. The context is protected, incompatible or uses different tools.",
            Some(OwnerFailure::Invalid) => "Invalid preset name or archive. No preset applied.",
            Some(OwnerFailure::Unavailable) => "Preset or agent unavailable. Trackr needs to verify the session while the agent is idle.",
            _ => "Couldn’t confirm the preset change. Refreshing context; no automatic retry.",
        }.into();
        if let Some(panel) = &mut self.owner_panel { panel.reread_preset(denied); }
    }
}

fn listed_name<'a>(names: &[String], filename: &'a str) -> Option<&'a str> {
    filename.strip_suffix(".zip").filter(|name| valid_preset_name(name) && names.iter().any(|n| n == filename))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chosen_filename_must_be_a_valid_exact_member_of_the_bound_listing() {
        let names = ["A B.zip", "../traversal.zip", ".hidden.zip", "file.zip.zip"].map(String::from);
        assert_eq!(listed_name(&names, "A B.zip"), Some("A B"));
        for bad in ["other.zip", "a b.zip", "A B", "../traversal.zip", ".hidden.zip", "file.zip.zip"] {
            assert!(listed_name(&names, bad).is_none());
        }
    }
}
