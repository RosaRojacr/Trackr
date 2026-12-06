use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use herdr_trackr::project_saves::{ArchivedProjectHistory, LoadedProject, ProjectSaveList};
use herdr_trackr::types::WorkspaceBindingStatus;
use ratatui::{
    Frame,
    layout::Rect,
    style::Color,
    text::{Line, Span},
    widgets::{Borders, Clear, Paragraph, Wrap},
};

use super::{
    App, ProjectActivity, keycaps, menu, menu_layout,
    network::{Update, Work},
    view::{self, Geometry, Hit, Target},
};

#[derive(Default)]
pub(super) struct State {
    serial: u64,
    pub dialog: Option<Dialog>,
    pub(super) pressed_scroll: Option<bool>,
    pub window_available: bool,
    pub feedback: Option<(String, std::time::Instant)>,
}

impl State {
    pub(super) fn history_open(&self) -> bool {
        self.dialog.as_ref().is_some_and(|dialog| dialog.history)
    }

    pub(super) fn loading_notice(&self) -> Option<&str> {
        self.dialog
            .as_ref()
            .filter(|dialog| dialog.loading)
            .map(|dialog| dialog.text.as_str())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Focus {
    File(usize),
    Previous,
    Next,
    Load,
    Close,
}

impl Focus {
    fn from_target(target: &Target) -> Option<Self> {
        Some(match target {
            Target::ProjectFile(index) => Self::File(*index),
            Target::ProjectFilePage(false) => Self::Previous,
            Target::ProjectFilePage(true) => Self::Next,
            Target::ProjectFileOpen => Self::Load,
            Target::ProjectFileCancel => Self::Close,
            _ => return None,
        })
    }
}

pub(super) enum Listing {
    Projects(ProjectSaveList),
    Presets(Vec<String>),
}

impl Listing {
    fn len(&self) -> usize {
        match self { Self::Projects(p) => p.saves.len(), Self::Presets(names) => names.len() }
    }
    fn filename(&self, index: usize) -> Option<&str> {
        match self {
            Self::Projects(p) => p.saves.get(index).map(|s| s.filename.as_str()),
            Self::Presets(names) => names.get(index).map(String::as_str),
        }
    }
    fn row(&self, index: usize, selected: usize) -> Paragraph<'static> {
        let marker = if index == selected { ">" } else { " " };
        let text = match self {
            Self::Projects(p) => {
                let save = &p.saves[index];
                format!("{marker} {}\n  {} · {} tasks\n  {}", save.filename, save.project_name,
                    save.task_count, saved_date(save.saved_at_ms))
            }
            Self::Presets(names) => format!("{marker} {}", names[index]),
        };
        Paragraph::new(text).wrap(Wrap { trim: false })
    }
}

pub(super) struct Dialog {
    request: u64,
    cancel: Option<Arc<AtomicBool>>,
    title: String,
    pub(super) listing: Option<Listing>,
    selected: usize,
    focus: Focus,
    offset: usize,
    history_lines: usize,
    history_view_rows: usize,
    text: String,
    pending: bool,
    loading: bool,
    history: bool,
    explorer: bool,
}

impl Dialog {
    pub(super) fn presets(names: Vec<String>) -> Self {
        Self { request: 0, cancel: None, title: "Load Context Preset".into(), listing: Some(Listing::Presets(names)),
            selected: 0, focus: Focus::File(0), offset: 0, history_lines: 0, history_view_rows: 0,
            text: "Choose a ZIP to replace the selected agent’s current context and conversation.".into(),
            pending: false, loading: false, history: false, explorer: true }
    }

    fn max_offset(&self) -> usize {
        self.history_lines.saturating_sub(self.history_view_rows)
    }

    fn scroll(&mut self, key: KeyCode, step: usize) {
        let max = if self.history { self.max_offset() } else {
            let Some(last) = self.listing.as_ref().and_then(|list| list.len().checked_sub(1)) else { return; };
            last
        };
        let position = if self.history { &mut self.offset } else { &mut self.selected };
        *position = match key {
            KeyCode::Home => 0,
            KeyCode::End => max,
            KeyCode::Up | KeyCode::PageUp => position.saturating_sub(step),
            _ => position.saturating_add(step).min(max),
        };
        if !self.history { self.focus = Focus::File(*position); }
    }

    fn page(&mut self, down: bool, geometry: &Geometry) {
        if self.history {
            self.scroll(if down { KeyCode::PageDown } else { KeyCode::PageUp }, 8);
            return;
        }
        let mut rows = geometry.hits.iter().filter_map(|hit| match hit.target {
            Target::ProjectFile(index) if !hit.rect.is_empty() => Some(index),
            _ => None,
        });
        let Some(first) = rows.next() else { return; };
        let last = rows.next_back().unwrap_or(first);
        let next = if down { last + 1 } else { first.saturating_sub(last - first + 1) };
        if self.listing.as_ref().is_some_and(|list| next < list.len()) {
            self.offset = next;
            self.selected = next;
            self.focus = Focus::File(next);
        }
    }
}

impl Drop for Dialog {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel { cancel.store(true, Ordering::Relaxed); }
    }
}

pub(super) enum PickerResult {
    Selected(String),
    Cancelled,
    Explorer(String),
}

impl App {
    pub(super) fn save_project(&mut self) {
        if self.busy || self.project_files.dialog.is_some() || self.connections.picking {
            return;
        }
        let Some(id) = self.project_id.filter(|id| !self.provisional_project(*id)) else {
            return;
        };
        self.busy = true;
        self.message = "Saving active project…".into();
        // Capture identity now, never resolve the selected tab in the worker.
        self.send(Work::SaveProject(id));
    }

    fn file_dialog(&mut self, title: String, history: bool) -> u64 {
        self.cancel_task_drag();
        self.project_action = None;
        self.set_menu_hover(None);
        self.project_files.serial = self.project_files.serial.wrapping_add(1);
        let request = self.project_files.serial;
        self.project_files.dialog = Some(Dialog {
            request,
            cancel: Some(Arc::new(AtomicBool::new(false))),
            title,
            listing: None,
            selected: 0,
            focus: Focus::File(0),
            offset: 0,
            history_lines: 0,
            history_view_rows: 0,
            text: "Loading…".into(),
            pending: true,
            loading: false,
            history,
            explorer: false,
        });
        request
    }

    pub(super) fn open_project_files(&mut self) {
        if self.busy || self.project_files.dialog.is_some() || self.connections.picking {
            return;
        }
        let request = self.file_dialog("Load Project · Save File Explorer".into(), false);
        self.send(Work::ProjectSaves(request));
    }

    pub(super) fn open_project_history(&mut self, id: uuid::Uuid) {
        if self.busy || self.provisional_project(id) {
            return;
        }
        let name = self
            .projects
            .iter()
            .find(|project| project.id == id)
            .map_or("Project", |project| project.name.as_str());
        let request = self.file_dialog(format!("Imported History · {name}"), true);
        self.send(Work::ProjectHistory(request, id));
    }

    pub(super) fn receive_project_saves(
        &mut self,
        request: u64,
        result: Result<ProjectSaveList, String>,
    ) {
        let Some(dialog) = self.project_files.dialog.as_mut().filter(|dialog| {
            dialog.request == request
                && dialog.pending
                && !dialog.history
                && dialog.listing.is_none()
        }) else {
            return;
        };
        match result {
            Ok(listing) => {
                let directory = listing.directory.clone();
                dialog.listing = Some(Listing::Projects(listing));
                let cancel = dialog.cancel.as_ref().expect("workspace picker cancellation").clone();
                let sender = self.update_sender.clone();
                // A desktop dialog must not block polling, Save/Load network work, or cancellation.
                thread::spawn(move || {
                    let result = pick_file(&directory, &cancel);
                    let _ = sender.send(Update::ProjectFilePicked(request, result));
                });
            }
            Err(error) => {
                self.message = format!("Cannot list project saves: {error}");
                self.project_files.feedback =
                    Some((self.message.clone(), std::time::Instant::now()));
                self.close_project_files();
            }
        }
    }

    pub(super) fn receive_project_picker(&mut self, request: u64, result: PickerResult) {
        let Some(dialog) = self
            .project_files
            .dialog
            .as_mut()
            .filter(|dialog| dialog.request == request && dialog.pending && !dialog.history)
        else {
            return;
        };
        dialog.pending = false;
        match result {
            PickerResult::Selected(filename) => self.load_project_file(filename),
            PickerResult::Cancelled => self.close_project_files(),
            PickerResult::Explorer(reason) => {
                dialog.explorer = true;
                dialog.text = format!("In-app save file explorer: {reason}");
            }
        }
    }

    fn load_project_file(&mut self, filename: String) {
        if self.busy {
            return;
        }
        let Some(dialog) = self
            .project_files
            .dialog
            .as_mut()
            .filter(|dialog| !dialog.pending && !dialog.loading && !dialog.history)
        else {
            return;
        };
        dialog.pending = false;
        dialog.loading = true;
        dialog.explorer = false;
        dialog.text = "Validating save before import… Import cannot be cancelled after submission.".into();
        self.busy = true;
        self.message = dialog.text.clone();
        self.send(Work::LoadProject(filename));
    }

    fn load_selected_project_file(&mut self) {
        let filename = self
            .project_files
            .dialog
            .as_ref()
            .filter(|dialog| dialog.explorer && !dialog.pending && !dialog.loading)
            .and_then(Dialog::selected_file)
            .map(str::to_owned);
        if let Some(filename) = filename {
            self.load_project_file(filename);
        }
    }

    pub(super) fn receive_project_load(&mut self, result: Result<LoadedProject, String>) {
        self.busy = false;
        match result {
            Ok(loaded) => {
                self.capture_project_navigation();
                self.reset_project_board();
                self.project_files.dialog = None;
                let id = loaded.project.id;
                self.project_id = Some(id);
                self.restore_project_navigation(id);
                self.project_activity.insert(id, ProjectActivity::Paused);
                self.message = if loaded.project.workspace_binding.status == WorkspaceBindingStatus::Ready {
                    format!("Import committed: {} ({id}). Paused; archived attempts never resume.", loaded.project.name)
                } else {
                    format!("Import committed: {} ({id}). Workspace not confirmed. Refresh Projects to check this ID; do not repeat Load.", loaded.project.name)
                };
                if !loaded.warnings.is_empty() {
                    self.message.push_str(" ");
                    self.message.push_str(&loaded.warnings.join(" "));
                }
                self.project_files.feedback =
                    Some((self.message.clone(), std::time::Instant::now()));
                self.projects.push(loaded.project);
                self.inherit_project_context();
                self.playback_ready = true;
                self.refresh();
                self.refresh_project_membership();
            }
            Err(error) => {
                self.message = format!("Load failed: {error}");
                self.project_files.feedback =
                    Some((self.message.clone(), std::time::Instant::now()));
                // Return to the board for reconciliation, never leave a selected
                // file ready for an accidental retry after an uncertain import.
                self.project_files.dialog = None;
                self.refresh_project_membership();
            }
        }
    }

    pub(super) fn receive_project_history(
        &mut self,
        request: u64,
        result: Result<ArchivedProjectHistory, String>,
    ) {
        let Some(dialog) = self
            .project_files
            .dialog
            .as_mut()
            .filter(|dialog| dialog.request == request)
        else {
            return;
        };
        dialog.pending = false;
        dialog.text = match result {
            Ok(history) if history.archives.is_empty() => {
                "No imported history for this project.".into()
            }
            Ok(history) => serde_json::to_string_pretty(&history.archives)
                .unwrap_or_else(|error| format!("Cannot display imported history: {error}")),
            Err(error) => format!("Cannot load imported history: {error}"),
        };
    }

    fn close_project_files(&mut self) {
        if self
            .project_files
            .dialog
            .as_ref()
            .is_some_and(|dialog| dialog.loading)
        {
            return;
        }
        self.project_files.dialog = None;
        self.set_menu_hover(None);
    }

    fn picker_action(&mut self, action: PickAction) {
        match action {
            PickAction::None => {}
            PickAction::Open => self.load_selected_project_file(),
            PickAction::Close => self.close_project_files(),
        }
    }

    pub(super) fn project_files_key(&mut self, key: KeyEvent) {
        if let Some(dialog) = &mut self.project_files.dialog {
            let action = dialog.key(key, &self.geometry);
            self.picker_action(action);
        }
    }

    pub(super) fn project_files_mouse(&mut self, mouse: MouseEvent) {
        if let Some(dialog) = &mut self.project_files.dialog {
            let action = dialog.mouse(mouse, &self.geometry, &mut self.project_files.pressed_scroll);
            self.picker_action(action);
        }
    }
}

pub(super) enum PickAction { None, Open, Close }

impl Dialog {
    pub(super) fn selected_file(&self) -> Option<&str> { self.listing.as_ref()?.filename(self.selected) }

    pub(super) fn key(&mut self, key: KeyEvent, geometry: &Geometry) -> PickAction {
        if self.loading { return PickAction::None; }
        if key.code == KeyCode::Esc { return PickAction::Close; }
        if !self.history && !self.explorer { return PickAction::None; }
        match key.code {
            KeyCode::PageDown | KeyCode::PageUp => self.page(key.code == KeyCode::PageDown, geometry),
            KeyCode::Home | KeyCode::End => self.scroll(key.code, 1),
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down | KeyCode::Enter
                if key.modifiers.is_empty() => {
                let stops = geometry.hits.iter().filter_map(|hit| {
                    let id = Focus::from_target(&hit.target)?;
                    Some((id, hit.rect))
                });
                let Some(next) = view::dialog_destination(stops, self.focus, key.code) else { return PickAction::None; };
                if key.code != KeyCode::Enter {
                    self.focus = next;
                    if let Focus::File(index) = next { self.selected = index; }
                } else {
                    match next {
                        Focus::File(_) | Focus::Load => return PickAction::Open,
                        Focus::Previous | Focus::Next => self.page(next == Focus::Next, geometry),
                        Focus::Close => return PickAction::Close,
                    }
                }
            }
            _ => {}
        }
        PickAction::None
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent, geometry: &Geometry, pressed: &mut Option<bool>) -> PickAction {
        let target = geometry.target(mouse.column, mouse.row).map(|(target, _)| target);
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if self.history || self.explorer {
                    self.scroll(if mouse.kind == MouseEventKind::ScrollUp { KeyCode::Up } else { KeyCode::Down }, 1);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => match target {
                Some(Target::ProjectFile(index)) if !self.loading && !self.pending => {
                    self.selected = index;
                    self.focus = Focus::File(index);
                    if matches!(self.listing, Some(Listing::Presets(_))) { return PickAction::Open; }
                }
                Some(Target::ProjectFileOpen) => return PickAction::Open,
                Some(Target::ProjectFileCancel) => return PickAction::Close,
                Some(Target::ProjectFilePage(down)) => {
                    *pressed = Some(down);
                    self.focus = if down { Focus::Next } else { Focus::Previous };
                    self.page(down, geometry);
                }
                _ => {}
            },
            _ => {}
        }
        PickAction::None
    }
}

fn action_button(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    label: &str,
    rect: Rect,
    selected: bool,
    pressed: bool,
    enabled: bool,
) {
    let line = Line::from(Span::styled(
        label,
        view::normal().fg(if !enabled { view::MUTED } else if selected {
            view::MAUVE
        } else {
            view::MENU_BORDER
        }),
    ));
    menu::scene_button(frame, scene, line, rect, menu::ButtonState::new(selected, pressed), enabled, true);
}

pub(super) fn draw(frame: &mut Frame, app: &mut App, geometry: &mut Geometry) {
    let Some(dialog) = app.project_files.dialog.as_mut() else {
        return;
    };
    draw_picker(frame, &mut app.popup_scene, geometry, dialog, app.project_files.pressed_scroll);
}

pub(super) fn draw_picker(frame: &mut Frame, scene: &mut super::graphics::Scene, geometry: &mut Geometry,
    dialog: &mut Dialog, pressed_scroll: Option<bool>) {
    // Listing, desktop selection and import are modal only for input. Their
    // backdrop remains the ordinary dashboard; only the fallback gets a panel.
    if !dialog.history && !dialog.explorer {
        return;
    }
    let area = frame.area();
    let width = if dialog.history {
        area.width.min(110)
    } else {
        area.width.saturating_sub(4).min(110)
    };
    let height = if dialog.history {
        area.height.min(30)
    } else {
        area.height.saturating_sub(4).min(30)
    };
    let panel = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, panel);
    let inner = super::menu::header_at(
        frame,
        scene,
        panel,
        ratatui::text::Line::raw(dialog.title.as_str()),
        // Imported History is text-only; the explorer reuses the Load action artwork.
        (!dialog.history).then_some(super::graphics::IconKind::Load),
        None,
    );
    geometry.hits.clear();
    geometry.hits.push(Hit::plain(panel, Target::ProjectPopup));
    if inner.is_empty() {
        return;
    }
    let shortcut = if dialog.history {
        "Arrows focus · Enter activates · PageUp/PageDown/Home/End scroll · Esc close"
    } else {
        "Arrows focus · Enter activates · PageUp/PageDown/Home/End select · Esc close"
    };
    let history_count = if dialog.history {
        Paragraph::new(dialog.text.as_str())
            .wrap(Wrap { trim: false })
            .line_count(inner.width.max(1))
    } else {
        0
    };
    let minimum_body_rows = if dialog.history {
        u16::from(!inner.is_empty())
    } else {
        let notice_rows = Paragraph::new(dialog.text.as_str())
            .wrap(Wrap { trim: false })
            .line_count(inner.width.max(1))
            .min(3) as u16;
        if dialog.listing.is_some() {
            notice_rows.saturating_add(view::MENU_CONTROL_HEIGHT.saturating_add(4))
        } else {
            notice_rows
        }
    };
    let footer_layout = menu_layout::action_bar(
        inner,
        u16::from(dialog.history),
        keycaps::hint_rows(shortcut, inner.width),
        minimum_body_rows,
    );
    let body = footer_layout.body;
    if dialog.history {
        dialog.history_lines = history_count;
        dialog.history_view_rows = usize::from(body.height);
        dialog.offset = dialog
            .offset
            .min(history_count.saturating_sub(usize::from(body.height)));
    }
    if !footer_layout.divider.is_empty() {
        frame.render_widget(
            ratatui::widgets::Block::default().borders(Borders::TOP),
            footer_layout.divider,
        );
    }
    if dialog.history && !footer_layout.feedback.is_empty() {
        frame.render_widget(
            Paragraph::new(format!("{}/{}", dialog.offset + 1, history_count.max(1)))
                .style(view::normal().fg(view::MUTED)),
            footer_layout.feedback,
        );
    }
    keycaps::draw_scene_hint(frame, scene, footer_layout.hints, shortcut);
    let mut next_file_page = false;
    if dialog.history {
        let visible = Paragraph::new(dialog.text.as_str()).wrap(Wrap { trim: false });
        frame.render_widget(
            visible.scroll((dialog.offset.min(u16::MAX as usize) as u16, 0)),
            body,
        );
    } else {
        let notice_height = Paragraph::new(dialog.text.as_str())
            .wrap(Wrap { trim: false })
            .line_count(body.width.max(1))
            .min(3)
            .min(usize::from(body.height)) as u16;
        frame.render_widget(
            Paragraph::new(dialog.text.as_str()).wrap(Wrap { trim: false }),
            Rect::new(body.x, body.y, body.width, notice_height),
        );
        if let Some(listing) = &dialog.listing {
            let y = body.y + notice_height;
            if y < body.bottom() {
                let label = Rect::new(body.x, y, body.width, 1);
                frame.render_widget(
                    Paragraph::new(view::menu_label(
                        match listing { Listing::Projects(_) => "Project save", Listing::Presets(_) => "Context preset" },
                        Some("Required"),
                        None,
                        label.width,
                    ))
                    .style(view::normal().fg(view::MUTED)),
                    label,
                );
            }
            let control = Rect::new(
                body.x,
                y.saturating_add(1).min(body.bottom()),
                body.width,
                body.bottom().saturating_sub(y + 1),
            );
            let selection =
                menu::selection_style(matches!(dialog.focus, Focus::File(_)), !dialog.loading && !dialog.pending);
            let block = view::rounded()
                .style(view::normal().bg(selection.bg.unwrap_or(Color::Reset)))
                .border_style(view::normal().fg(selection.fg.unwrap_or(view::MENU_BORDER)));
            let entries = block.inner(control);
            frame.render_widget(block, control);
            if entries.height > 0 {
                frame.render_widget(
                    Paragraph::new(match listing { Listing::Projects(p) => p.directory.as_str(), Listing::Presets(_) => "ContextPresets" }).style(
                        view::normal()
                            .fg(view::MAUVE)
                            .bg(selection.bg.unwrap_or(Color::Reset)),
                    ),
                    Rect::new(entries.x, entries.y, entries.width, 1),
                );
            }
            let rows = entries.height.saturating_sub(1);
            if listing.len() == 0 && rows > 0 {
                frame.render_widget(
                    Paragraph::new(match listing { Listing::Projects(_) => "No supported project save files found.", Listing::Presets(_) => "No context presets saved." }),
                    Rect::new(entries.x, entries.y + 1, entries.width, 1),
                );
            }
            if rows > 0 {
                if dialog.selected < dialog.offset {
                    dialog.offset = dialog.selected;
                }
                let mut required = 0;
                for index in dialog.offset..(dialog.selected + 1).min(listing.len()) {
                    required += listing.row(index, dialog.selected).line_count(entries.width.max(1));
                    if required > usize::from(rows) {
                        dialog.offset = dialog.selected;
                        break;
                    }
                }
                let mut row_y = entries.y + 1;
                for index in dialog.offset..listing.len() {
                    if row_y >= entries.bottom() {
                        break;
                    }
                    let content = listing.row(index, dialog.selected);
                    let height = content
                        .line_count(entries.width.max(1))
                        .min(usize::from(entries.bottom() - row_y))
                        as u16;
                    let rect = Rect::new(entries.x, row_y, entries.width, height);
                    let selected = dialog.focus == Focus::File(index);
                    let selection =
                        menu::selection_style(selected, !dialog.loading && !dialog.pending);
                    let style = view::normal()
                        .fg(if selected { view::MAUVE } else { view::MUTED })
                        .bg(selection.bg.unwrap_or(Color::Reset));
                    frame.render_widget(content.style(style), rect);
                    row_y += height;
                    next_file_page = index + 1 < listing.len();
                    if !dialog.loading && !dialog.pending {
                        geometry
                            .hits
                            .push(Hit::plain(rect, Target::ProjectFile(index)));
                    }
                }
            }
        }
    }
    let has_files = !dialog.history && dialog.explorer && !dialog.loading && !dialog.pending
        && dialog.listing.as_ref().is_some_and(|listing| listing.len() > 0);
    let actions = footer_layout.actions;
    let buttons: &[(Focus, &str, bool)] = if dialog.history {
        &[(Focus::Previous, "Prev", dialog.offset > 0),
          (Focus::Next, "Next", dialog.offset < dialog.max_offset()), (Focus::Close, "Close", true)]
    } else if has_files && (dialog.offset > 0 || next_file_page) {
        &[(Focus::Previous, "Prev", dialog.offset > 0), (Focus::Next, "Next", next_file_page),
          (Focus::Load, "Load", true), (Focus::Close, "Close", true)]
    } else if has_files {
        &[(Focus::Load, "Load", true), (Focus::Close, "Close", true)]
    } else {
        &[(Focus::Close, "Close", true)]
    };
    // On an extremely narrow terminal keep the rightmost actions (especially Close)
    // instead of splitting all remaining columns into zero-width buttons.
    let buttons = &buttons[buttons.len().saturating_sub(usize::from(actions.width).max(1))..];
    let count = buttons.len() as u16;
    let gap = u16::from(actions.width >= count * 5);
    let width = 7.min(actions.width.saturating_sub((count - 1) * gap) / count);
    let start = actions.right().saturating_sub(width * count + (count - 1) * gap);
    let button_rect = |index: usize| Rect::new(start + index as u16 * (width + gap),
        actions.y + actions.height.saturating_sub(1) / 2, width, actions.height.min(1));
    let focused_row = matches!(dialog.focus, Focus::File(_)) && geometry.hits.iter().any(|hit|
        !hit.rect.is_empty() && Focus::from_target(&hit.target) == Some(dialog.focus));
    if !focused_row && !buttons.iter().enumerate().any(|(i, &(id, _, enabled))|
        enabled && dialog.focus == id && !button_rect(i).is_empty())
        && let Some((_, &(id, _, _))) = buttons.iter().enumerate().find(|(i, (_, _, enabled))|
            *enabled && !button_rect(*i).is_empty())
    {
        dialog.focus = id;
    }
    for (index, &(id, label, enabled)) in buttons.iter().enumerate() {
        let rect = button_rect(index);
        if rect.is_empty() { continue; }
        let (target, pressed) = match id {
            Focus::Previous => (Target::ProjectFilePage(false), pressed_scroll == Some(false)),
            Focus::Next => (Target::ProjectFilePage(true), pressed_scroll == Some(true)),
            Focus::Load => (Target::ProjectFileOpen, false),
            Focus::Close => (Target::ProjectFileCancel, false),
            Focus::File(_) => unreachable!(),
        };
        action_button(frame, scene, label, rect, enabled && dialog.focus == id, pressed, enabled);
        if enabled { geometry.hits.push(Hit::plain(rect, target)); }
    }
}

fn saved_date(timestamp: i64) -> String {
    let seconds = timestamp.div_euclid(1000) as libc::time_t;
    let mut date: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::gmtime_r(&seconds, &mut date) }.is_null() {
        return format!("Saved at {timestamp} ms since epoch");
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        date.tm_year + 1900,
        date.tm_mon + 1,
        date.tm_mday,
        date.tm_hour,
        date.tm_min,
        date.tm_sec
    )
}

fn executable(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|path| path.join(name))
        .find(|path| {
            path.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
}

fn pick_file(directory: &str, cancel: &AtomicBool) -> PickerResult {
    if cancel.load(Ordering::Relaxed) {
        return PickerResult::Cancelled;
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none() {
        return PickerResult::Explorer("no desktop display is available.".into());
    }
    let Some(root) = Path::new(directory)
        .canonicalize()
        .ok()
        .filter(|path| path.is_dir())
    else {
        return PickerResult::Explorer(
            "the API save directory is not accessible on this desktop.".into(),
        );
    };
    let root_argument = format!("{}/", root.display());
    let mut command = if let Some(path) = executable("zenity") {
        let mut command = Command::new(path);
        command.args([
            "--file-selection",
            "--title=Load Project",
            "--file-filter=Trackr project saves | *.json",
            "--filename",
        ]);
        command.arg(&root_argument);
        command
    } else if let Some(path) = executable("kdialog") {
        let mut command = Command::new(path);
        command
            .arg("--getopenfilename")
            .arg(&root_argument)
            .arg("*.json|Trackr project saves")
            .args(["--title", "Load Project"]);
        command
    } else {
        return PickerResult::Explorer("neither zenity nor kdialog is installed.".into());
    };
    let mut child = match command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return PickerResult::Explorer(format!("desktop picker could not start: {error}"));
        }
    };
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return PickerResult::Cancelled;
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return PickerResult::Explorer(format!("desktop picker failed: {error}"));
            }
        }
    }
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(error) => return PickerResult::Explorer(format!("desktop picker failed: {error}")),
    };
    if output.status.code() == Some(1) {
        return PickerResult::Cancelled;
    }
    if !output.status.success() {
        return PickerResult::Explorer("desktop picker is unavailable in this session.".into());
    }
    let Ok(path) = String::from_utf8(output.stdout) else {
        return PickerResult::Explorer("picker returned an unsupported filename.".into());
    };
    let path = Path::new(path.trim_end_matches(['\n', '\r']));
    let Ok(path) = path.canonicalize() else {
        return PickerResult::Explorer("selected file is unavailable.".into());
    };
    if path.parent() != Some(root.as_path())
        || path.extension().is_none_or(|extension| extension != "json")
    {
        return PickerResult::Explorer(
            "choose a supported .json save inside the displayed save directory.".into(),
        );
    }
    match path.file_name().and_then(|name| name.to_str()) {
        Some(filename) => PickerResult::Selected(filename.to_owned()),
        None => PickerResult::Explorer("selected filename is not supported.".into()),
    }
}

#[cfg(test)]
mod preset_picker_tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn selecting_a_zip_submits_once_without_a_confirmation_dialog() {
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
        let mut geometry = Geometry::default();
        let mut picker = Dialog::presets(vec!["first.zip".into(), "second.zip".into()]);
        terminal.draw(|f| draw_picker(f, &mut Default::default(), &mut geometry, &mut picker, None)).unwrap();
        assert!(matches!(picker.key(KeyEvent::from(KeyCode::Down), &geometry), PickAction::None));
        assert!(matches!(picker.key(KeyEvent::from(KeyCode::Enter), &geometry), PickAction::Open));
        assert_eq!(picker.selected_file(), Some("second.zip"));
        let first = geometry.hits.iter().find(|h| matches!(h.target, Target::ProjectFile(0))).unwrap().rect;
        let click = MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: first.x, row: first.y,
            modifiers: KeyModifiers::NONE };
        assert!(matches!(picker.mouse(click, &geometry, &mut None), PickAction::Open));
        assert_eq!(picker.selected_file(), Some("first.zip"));
        assert!(matches!(picker.key(KeyEvent::from(KeyCode::Esc), &geometry), PickAction::Close));
    }
}
