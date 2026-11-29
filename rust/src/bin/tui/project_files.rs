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

pub(super) struct Dialog {
    request: u64,
    cancel: Arc<AtomicBool>,
    title: String,
    pub listing: Option<ProjectSaveList>,
    selected: usize,
    offset: usize,
    history_lines: usize,
    history_view_rows: usize,
    text: String,
    pending: bool,
    loading: bool,
    history: bool,
    explorer: bool,
}

impl Drop for Dialog {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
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
        self.menu_focus = 0;
        self.set_menu_hover(None);
        self.project_files.serial = self.project_files.serial.wrapping_add(1);
        let request = self.project_files.serial;
        self.project_files.dialog = Some(Dialog {
            request,
            cancel: Arc::new(AtomicBool::new(false)),
            title,
            listing: None,
            selected: 0,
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
                dialog.listing = Some(listing);
                let cancel = dialog.cancel.clone();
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
            .and_then(|dialog| dialog.listing.as_ref()?.saves.get(dialog.selected))
            .map(|save| save.filename.clone());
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
                self.refresh(false);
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

    pub(super) fn project_files_key(&mut self, key: KeyEvent) {
        let Some(dialog) = self.project_files.dialog.as_mut() else {
            return;
        };
        if dialog.loading {
            return;
        }
        if matches!(
            key.code,
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down
        ) {
            if self.menu_focus > 0 {
                self.menu_focus = match key.code {
                    KeyCode::Up => 0,
                    KeyCode::Left => self.menu_focus.saturating_sub(1).max(1),
                    KeyCode::Right => (self.menu_focus + 1).min(if dialog.history { 3 } else { 2 }),
                    _ => self.menu_focus,
                };
                return;
            }
            let last = if dialog.history {
                dialog.offset
                    >= dialog
                        .history_lines
                        .saturating_sub(dialog.history_view_rows)
            } else {
                dialog
                    .listing
                    .as_ref()
                    .is_none_or(|listing| dialog.selected + 1 >= listing.saves.len())
            };
            if matches!(key.code, KeyCode::Left | KeyCode::Right)
                || key.code == KeyCode::Down && last
            {
                self.menu_focus = 1;
                return;
            }
        }
        if key.code == KeyCode::Enter && self.menu_focus > 0 {
            if dialog.history && self.menu_focus < 3 {
                dialog.offset = if self.menu_focus == 1 {
                    dialog.offset.saturating_sub(8)
                } else {
                    dialog.offset.saturating_add(8).min(
                        dialog
                            .history_lines
                            .saturating_sub(dialog.history_view_rows),
                    )
                };
            } else if !dialog.history && self.menu_focus == 1 {
                self.load_selected_project_file();
            } else {
                self.close_project_files();
            }
            return;
        }
        match key.code {
            KeyCode::Esc => self.close_project_files(),
            _ if !dialog.history && !dialog.explorer => {}
            KeyCode::Enter if !dialog.history => self.load_selected_project_file(),
            KeyCode::Down
            | KeyCode::PageDown
            | KeyCode::Up
            | KeyCode::PageUp
            | KeyCode::Home
            | KeyCode::End => {
                let down = matches!(key.code, KeyCode::Down | KeyCode::PageDown);
                let step = if matches!(key.code, KeyCode::PageDown | KeyCode::PageUp) {
                    8
                } else {
                    1
                };
                let position = if dialog.history {
                    &mut dialog.offset
                } else {
                    &mut dialog.selected
                };
                let max = if dialog.history {
                    dialog.history_lines.saturating_sub(1)
                } else {
                    dialog
                        .listing
                        .as_ref()
                        .map_or(0, |listing| listing.saves.len().saturating_sub(1))
                };
                *position = match key.code {
                    KeyCode::Home => 0,
                    KeyCode::End => max,
                    _ if down => position.saturating_add(step).min(max),
                    _ => position.saturating_sub(step),
                };
            }
            _ => {}
        }
    }

    pub(super) fn project_files_mouse(&mut self, mouse: MouseEvent) {
        let target = self
            .geometry
            .target(mouse.column, mouse.row)
            .map(|(target, _)| target);
        match mouse.kind {
            MouseEventKind::ScrollUp => self.project_files_key(KeyEvent::from(KeyCode::Up)),
            MouseEventKind::ScrollDown => self.project_files_key(KeyEvent::from(KeyCode::Down)),
            MouseEventKind::Down(MouseButton::Left) => match target {
                Some(Target::ProjectFile(index)) => {
                    if let Some(dialog) = self
                        .project_files
                        .dialog
                        .as_mut()
                        .filter(|dialog| !dialog.loading && !dialog.pending)
                    {
                        dialog.selected = index;
                    }
                }
                Some(Target::ProjectFileOpen) => self.load_selected_project_file(),
                Some(Target::ProjectFileCancel) => self.close_project_files(),
                Some(Target::ProjectHistoryScroll(down)) => {
                    self.project_files.pressed_scroll = Some(down);
                    self.project_files_key(KeyEvent::from(if down {
                        KeyCode::PageDown
                    } else {
                        KeyCode::PageUp
                    }))
                }
                _ => {}
            },
            _ => {}
        }
    }
}

fn action_button(
    frame: &mut Frame,
    scene: &mut super::graphics::Scene,
    label: &str,
    rect: Rect,
    selected: bool,
    pressed: bool,
) {
    let line = Line::from(Span::styled(
        label,
        view::normal().fg(if selected {
            view::MAUVE
        } else {
            view::MENU_BORDER
        }),
    ));
    menu::scene_button(frame, scene, line, rect, menu::ButtonState::new(selected, pressed), true, true);
}

pub(super) fn draw(frame: &mut Frame, app: &mut App, geometry: &mut Geometry) {
    let Some(dialog) = app.project_files.dialog.as_mut() else {
        return;
    };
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
        &mut app.popup_scene,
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
        "↑/↓/PageUp/PageDown/Home/End scroll · ←/→ focus · Enter Prev/Next · Esc close"
    } else {
        "↑/↓/PageUp/PageDown/Home/End select · ←/→ focus · Enter Load · Esc close"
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
    keycaps::draw_scene_hint(frame, &mut app.popup_scene, footer_layout.hints, shortcut);
    if dialog.history {
        let visible = Paragraph::new(dialog.text.as_str()).wrap(Wrap { trim: false });
        frame.render_widget(
            visible.scroll((dialog.offset.min(u16::MAX as usize) as u16, 0)),
            body,
        );
        let actions = footer_layout.actions;
        let button_height = 1.min(actions.height);
        let button_y = actions.y + actions.height.saturating_sub(button_height) / 2;
        let prev_x = actions.right().saturating_sub(24).max(actions.x);
        let prev = Rect::new(
            prev_x,
            button_y,
            6.min(actions.right().saturating_sub(prev_x)),
            button_height,
        );
        let next_x = prev_x.saturating_add(7).min(actions.right());
        let next = Rect::new(
            next_x,
            button_y,
            6.min(actions.right().saturating_sub(next_x)),
            button_height,
        );
        action_button(
            frame,
            &mut app.popup_scene,
            "Prev",
            prev,
            app.menu_focus == 1,
            app.project_files.pressed_scroll == Some(false),
        );
        action_button(
            frame,
            &mut app.popup_scene,
            "Next",
            next,
            app.menu_focus == 2,
            app.project_files.pressed_scroll == Some(true),
        );
        geometry
            .hits
            .push(Hit::plain(prev, Target::ProjectHistoryScroll(false)));
        geometry
            .hits
            .push(Hit::plain(next, Target::ProjectHistoryScroll(true)));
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
                        "Project save",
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
                menu::selection_style(app.menu_focus == 0, !dialog.loading && !dialog.pending);
            let block = view::rounded()
                .style(view::normal().bg(selection.bg.unwrap_or(Color::Reset)))
                .border_style(view::normal().fg(selection.fg.unwrap_or(view::MENU_BORDER)));
            let entries = block.inner(control);
            frame.render_widget(block, control);
            if entries.height > 0 {
                frame.render_widget(
                    Paragraph::new(listing.directory.as_str()).style(
                        view::normal()
                            .fg(view::MAUVE)
                            .bg(selection.bg.unwrap_or(Color::Reset)),
                    ),
                    Rect::new(entries.x, entries.y, entries.width, 1),
                );
            }
            let rows = entries.height.saturating_sub(1);
            if listing.saves.is_empty() && rows > 0 {
                frame.render_widget(
                    Paragraph::new("No supported project save files found."),
                    Rect::new(entries.x, entries.y + 1, entries.width, 1),
                );
            }
            if rows > 0 {
                if dialog.selected < dialog.offset {
                    dialog.offset = dialog.selected;
                }
                let entry = |index: usize, save: &herdr_trackr::project_saves::SavedProject| {
                    Paragraph::new(format!(
                        "{} {}\n  {} · {} tasks\n  {}",
                        if index == dialog.selected { ">" } else { " " },
                        save.filename,
                        save.project_name,
                        save.task_count,
                        saved_date(save.saved_at_ms),
                    ))
                    .wrap(Wrap { trim: false })
                };
                let mut required = 0;
                for (index, save) in listing
                    .saves
                    .iter()
                    .enumerate()
                    .take(dialog.selected + 1)
                    .skip(dialog.offset)
                {
                    required += entry(index, save).line_count(entries.width.max(1));
                    if required > usize::from(rows) {
                        dialog.offset = dialog.selected;
                        break;
                    }
                }
                let mut row_y = entries.y + 1;
                for (index, save) in listing.saves.iter().enumerate().skip(dialog.offset) {
                    if row_y >= entries.bottom() {
                        break;
                    }
                    let content = entry(index, save);
                    let height = content
                        .line_count(entries.width.max(1))
                        .min(usize::from(entries.bottom() - row_y))
                        as u16;
                    let rect = Rect::new(entries.x, row_y, entries.width, height);
                    let selected = index == dialog.selected;
                    let selection =
                        menu::selection_style(selected, !dialog.loading && !dialog.pending);
                    let style = view::normal()
                        .fg(if selected { view::MAUVE } else { view::MUTED })
                        .bg(selection.bg.unwrap_or(Color::Reset));
                    frame.render_widget(content.style(style), rect);
                    row_y += height;
                    if !dialog.loading && !dialog.pending {
                        geometry
                            .hits
                            .push(Hit::plain(rect, Target::ProjectFile(index)));
                    }
                }
            }
        }
        let actions = footer_layout.actions;
        if !dialog.loading
            && !dialog.pending
            && dialog
                .listing
                .as_ref()
                .is_some_and(|listing| !listing.saves.is_empty())
        {
            let button_height = 1.min(actions.height);
            let button_y = actions.y + actions.height.saturating_sub(button_height) / 2;
            let open = Rect::new(
                actions.right().saturating_sub(18).max(actions.x),
                button_y,
                6.min(actions.width),
                button_height,
            );
            action_button(
                frame,
                &mut app.popup_scene,
                "Load",
                open,
                app.menu_focus == 1,
                false,
            );
            geometry
                .hits
                .push(Hit::plain(open, Target::ProjectFileOpen));
        }
    }
    if !dialog.loading {
        let actions = footer_layout.actions;
        let button_height = 1.min(actions.height);
        let button_y = actions.y + actions.height.saturating_sub(button_height) / 2;
        let cancel = Rect::new(
            actions.right().saturating_sub(11).max(actions.x),
            button_y,
            11.min(actions.width),
            button_height,
        );
        action_button(
            frame,
            &mut app.popup_scene,
            "Close",
            cancel,
            app.menu_focus == if dialog.history { 3 } else { 2 },
            false,
        );
        geometry
            .hits
            .push(Hit::plain(cancel, Target::ProjectFileCancel));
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
