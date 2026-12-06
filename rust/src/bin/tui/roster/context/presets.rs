//! Preset dialogs carry only a destination binding, filename and private socket receipt.
//! Archive bytes and conversation content never pass through the terminal.
use super::*;
use crate::tui::{input::Input, project_files::{self, PickAction}, view::{Geometry, NameAction, Target}};
use herdr_trackr::{context_client::OwnerFailure, inspection::owner::OwnerDocument};
use std::sync::mpsc::TryRecvError;

enum Form {
    Save { input: Input, focus: usize, status: String },
    Listing,
    Load { picker: project_files::Dialog, pressed: Option<bool> },
}

pub(super) struct Dialog {
    guard: owner::PresetGuard,
    form: Form,
    pending: Option<owner::Reply>,
    geometry: Geometry,
}

impl Dialog {
    pub(super) fn submitted(&self) -> bool { self.pending.is_some() && !matches!(self.form, Form::Listing) }

    pub(super) fn active(&self, pointer: Option<(u16, u16)>) -> bool {
        self.pending.is_some() || pointer.is_some_and(|(x,y)| self.geometry.hits.iter().any(|h|
            matches!(h.target, Target::ProjectRenameSave | Target::ProjectCancel) && view::contains(h.rect,x,y)))
    }

    pub(super) fn draw(&mut self, frame: &mut Frame, scene: &mut Scene, pointer: Option<(u16,u16)>) -> Option<Rect> {
        self.geometry.hits.clear();
        match &mut self.form {
            Form::Listing => None,
            Form::Save { input, focus, status } => {
                let busy = self.pending.is_some();
                let elapsed = scene.elapsed_ms;
                Some(view::name_dialog(frame, scene, &mut self.geometry.hits, "Save Context Preset", IconKind::Save,
                    "Preset name (without .zip)", input, if busy { "Saving context preset…" } else { status }, focus, !busy, busy,
                    |_, r| pointer.is_some_and(|(x,y)| view::contains(r,x,y)), elapsed))
            }
            Form::Load { picker, pressed } if self.pending.is_none() => {
                project_files::draw_picker(frame, scene, &mut self.geometry, picker, *pressed);
                self.geometry.hits.first().map(|hit| hit.rect)
            }
            Form::Load { .. } => None,
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        if self.pending.is_none() && let Form::Save { input, focus: 0, status } = &mut self.form {
            input.insert(text, 100, false);
            status.clear();
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> PickAction {
        if self.submitted() { return PickAction::None; }
        if key.code == KeyCode::Esc { return PickAction::Close; }
        match &mut self.form {
            Form::Save { input, focus, status } => {
                status.clear();
                match view::name_key(key, &self.geometry.hits, focus, input, true) {
                    NameAction::None => PickAction::None, NameAction::Save => PickAction::Open, NameAction::Cancel => PickAction::Close,
                }
            }
            Form::Load { picker, .. } => picker.key(key, &self.geometry),
            Form::Listing => PickAction::None,
        }
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> PickAction {
        if self.submitted() { return PickAction::None; }
        match &mut self.form {
            Form::Load { picker, pressed } => {
                *pressed = None;
                picker.mouse(mouse, &self.geometry, pressed)
            }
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
    pub(super) fn open_preset(&mut self, save: bool) {
        if self.page != Page::Live || self.preset.is_some() { return; }
        let Some((panel, guard)) = self.owner_panel.as_ref().and_then(|p| Some((p, p.pin_preset()?))) else {
            self.notice = "Presets require a verified, idle private owner session.".into();
            return;
        };
        let (form, pending) = if save {
            (Form::Save { input: Input::new(""), focus: 0, status: String::new() }, None)
        } else {
            match panel.preset_request(&guard, owner::PresetCommand::List) {
                Ok(reply) => { self.notice = "Listing private context presets…".into(); (Form::Listing, Some(reply)) }
                Err(error) => { self.preset_failure(error); return; }
            }
        };
        self.preset = Some(Box::new(Dialog { guard, form, pending, geometry: Geometry::default() }));
    }

    pub(super) fn preset_action(&mut self, action: PickAction) {
        let Some(dialog) = self.preset.as_mut() else { return; };
        if dialog.submitted() { return; }
        match action {
            PickAction::None => return,
            PickAction::Close => { self.preset = None; self.notice.clear(); return; }
            PickAction::Open => {}
        }
        let command = match &mut dialog.form {
            Form::Save { input, status, .. } => {
                if !herdr_trackr::inspection::valid_preset_name(&input.text) {
                    *status = "Use a filename without .zip, a leading dot, outer spaces, or path separators (251 bytes max).".into();
                    return;
                }
                owner::PresetCommand::Save(input.text.clone())
            }
            Form::Load { picker, .. } => {
                let Some(name) = picker.selected_file().and_then(|s| s.strip_suffix(".zip")) else { return; };
                owner::PresetCommand::Load(name.to_owned())
            }
            Form::Listing => return,
        };
        let reply = self.owner_panel.as_ref().ok_or_else(|| anyhow::Error::from(OwnerFailure::Denied))
            .and_then(|panel| panel.preset_request(&dialog.guard, command));
        match reply {
            Ok(reply) => {
                dialog.pending = Some(reply);
                self.notice = if matches!(dialog.form, Form::Save { .. }) { "Saving context preset…" } else { "Replacing selected agent context…" }.into();
            }
            Err(error) => self.preset_failure(error),
        }
    }

    pub(super) fn poll_preset(&mut self) {
        let Some(reply) = self.preset.as_ref().and_then(|d| d.pending.as_ref()) else { return; };
        let result = match reply.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(OwnerFailure::Unknown.into()),
        };
        self.finish_preset(result);
    }

    fn finish_preset(&mut self, result: anyhow::Result<OwnerDocument>) {
        let Some(dialog) = self.preset.as_mut() else { return; };
        dialog.pending = None;
        let receipt = match result { Ok(doc) => doc, Err(error) => { self.preset_failure(error); return; } };
        if matches!(dialog.form, Form::Listing) {
            let Some(names) = receipt.presets else { self.preset_failure(OwnerFailure::Invalid.into()); return; };
            dialog.form = Form::Load { picker: project_files::Dialog::presets(names), pressed: None };
            self.notice.clear();
            return;
        }
        let Some(filename) = receipt.preset else { self.preset_failure(OwnerFailure::Unknown.into()); return; };
        self.notice = match &dialog.form {
            Form::Save { input, .. } if filename.strip_suffix(".zip") == Some(input.text.as_str()) => format!("Saved context preset {filename}."),
            Form::Load { picker, .. } if picker.selected_file() == Some(filename.as_str()) => format!("Loaded {filename}. Refreshing live context…"),
            _ => { self.preset_failure(OwnerFailure::Unknown.into()); return; }
        };
        self.preset = None;
        if let Some(panel) = &mut self.owner_panel { panel.reread_preset(false); }
    }

    fn preset_failure(&mut self, error: anyhow::Error) {
        self.preset = None;
        let cause = error.downcast_ref::<OwnerFailure>();
        let denied = matches!(cause, Some(OwnerFailure::Denied));
        if denied { self.reset_sample(); }
        self.notice = match cause {
            Some(OwnerFailure::Denied) => "Private preset access denied for this owner.",
            Some(OwnerFailure::Conflict) => "Preset or selected context changed. Reopen after refresh; no automatic retry.",
            Some(OwnerFailure::Nonportable) => "Protected or incompatible context (including differing tools) cannot be transferred. No change made.",
            Some(OwnerFailure::Invalid) => "Invalid preset name or archive. No preset applied.",
            Some(OwnerFailure::Unavailable) => "Preset or selected agent is unavailable; an idle verified session is required.",
            _ => "Preset operation not confirmed. Refreshing live context; no automatic retry.",
        }.into();
        if let Some(panel) = &mut self.owner_panel { panel.reread_preset(denied); }
    }
}
