use super::*;
use crate::tui::menu::ButtonState;
use ratatui::{text::Line, widgets::Wrap};

impl Working {
    fn button(
        &mut self,
        f: &mut Frame,
        scene: &mut Scene,
        rect: Rect,
        label: &str,
        a: Action,
        focused: bool,
    ) {
        let target = match a {
            Action::New => view::Target::New,
            Action::Edit => view::Target::Edit,
            Action::Delete => view::Target::Delete,
            Action::Save if matches!(self.form, Some(Form::Delete { .. })) => view::Target::ConfirmDelete,
            _ => view::Target::Cancel,
        };
        if super::super::super::roster_button(
            f,
            scene,
            rect,
            label,
            None,
            target,
            ButtonState::new(focused, false),
            self.enabled(a),
            self.pointer,
        ) {
            self.hits.push((rect, a));
        }
    }
    pub(in super::super) fn draw(&mut self, f: &mut Frame, scene: &mut Scene, body: Rect, actions_area: Rect,
        hints_area: Rect, runtime: &runtime::Sample, usage: &WindowUsage, show_focus: bool) {
        let inner = body;
        let show_focus = show_focus && self.form.is_none() && !self.writing();
        if self.doc.is_some() && self.rows.is_empty() && self.focus == 0 && self.form.is_none() {
            self.point_focus(Action::New);
        }
        let hints = if self.editor.is_some() {
            if inner.height < 16 {
                "F5/F6/F7: views · Ctrl+S: save · Esc: original"
            } else {
                "F5: formatted · F6: raw · F7: metadata · Ctrl+S: save · Ctrl+D: discard · Enter: edit · Tab: focus · Esc: original"
            }
        } else if self.doc.is_some() && self.rows.is_empty() {
            "N: new category · Tab: focus · Esc: original"
        } else if self.doc.is_some() {
            "N: new · E: rename · Del: delete category · M: move entry · Tab: focus · Esc: original"
        } else {
            "Enter: open / start · Esc: original"
        };
        let body = inner;
        let [left, right] = inspector_columns(body);
        let [chart, right, details] = inspector_panes(right);
        if self.doc.is_some() { self.draw_preview(f, scene, chart, runtime, usage); }
        if self.doc.is_some() {
            let tree = panel(
                f,
                scene,
                left,
                BG,
                if show_focus && self.focus == 0 {
                    view::MENU_SELECTED_BORDER
                } else {
                    EDGE
                },
            );
            let (_, list, _) = tree_controls(tree);
            let slots = list.height as usize;
            if self.slots != slots {
                self.slots = slots;
                self.offset = self.offset.min(self.rows.len().saturating_sub(slots));
                self.reveal_row(if self.focus == 0 { self.row_cursor() } else { self.row });
            }
            let d = self.doc.as_ref().unwrap();
            if self.rows.is_empty() {
                text(f, list, if self.chronological { "No entries" } else { "No categories" }, LINE_NUMBER, BG);
            }
            for (j, &key) in self
                .rows
                .iter()
                .enumerate()
                .skip(self.offset)
                .take(self.slots)
            {
                let (name, color) = match key {
                    RowKey::Category(i) => {
                        let p = &d.categories[i].presentation;
                        let indent = d.depth(&d.categories[i]) * 2;
                        (format!("{:indent$}{}  {}", "", p.symbol, p.name), p.color.as_str())
                    }
                    RowKey::Entry(i) => {
                        let e = &d.entries[i];
                        let c = d.categories.iter().find(|c| c.id == e.category_id);
                        let indent = if self.chronological { 0 } else { c.map_or(0, |c| d.depth(c) * 2) };
                        (
                            format!("{:indent$}   └ {}", "", e.source_label),
                            c.map_or("", |c| c.presentation.color.as_str()),
                        )
                    }
                };
                let rect = Rect::new(list.x, list.y + (j - self.offset) as u16, list.width, 1);
                let bg = if show_focus && self.is_focused(Action::Select(j)) { crate::tui::menu::FOCUSED_FILL }
                    else if j == self.row { ACTIVE } else { BG };
                f.render_widget(Block::default().style(Style::default().bg(bg)), rect);
                menu_text(
                    f,
                    scene,
                    rect,
                    &view::ellipsis(&name, rect.width as usize),
                    color.parse().unwrap_or(LILAC),
                    bg,
                );
                self.hits.push((rect, Action::Select(j)));
            }
            if !details.is_empty() {
                let slot = details_panel(f, scene, details);
                f.render_widget(self.metadata(), slot);
            }
            // Preserve document lines where the shared panel border would
            // consume most of a short reader. The paper background still separates it.
            let borderless = self.editor.is_some() && right.height <= 6;
            let right = if borderless {
                f.render_widget(Block::default().style(Style::default().bg(PAPER)), right);
                right
            } else {
                panel(f, scene, right, PAPER, if show_focus && self.is_focused(Action::Editor) { view::MENU_SELECTED_BORDER } else { EDGE })
            };
            let [head, summary, content] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(2),
                Constraint::Min(0),
            ])
            .areas(right);
            if let Some(c) = self.category() {
                menu_text(
                    f,
                    scene,
                    head,
                    &c.presentation.name,
                    c.presentation.color.parse().unwrap_or(LILAC),
                    PAPER,
                );
                let n = d.entries.iter().filter(|e| e.category_id == c.id).count();
                text(
                    f,
                    summary,
                    &format!("{n} working entries · revision {}", d.revision),
                    LINE_NUMBER,
                    PAPER,
                );
                let [note, fallback] = Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(content);
                text(
                    f,
                    note,
                    if c.id == UNCATEGORIZED {
                        "Entries without a category go here. This category can’t be deleted."
                    } else {
                        "Deleting this category keeps its entries."
                    },
                    FG,
                    PAPER,
                );
                if details.is_empty() { f.render_widget(self.metadata(), fallback); }
            } else if self.editor.is_some() {
                self.draw_entry(f, scene, right, show_focus);
                if borderless && show_focus && self.is_focused(Action::Editor) { Inspector::compact_paper_focus(f, right); }
            }
        } else {
            f.render_widget(
                Paragraph::new(if self.pending.is_some() {
                    "Opening the working copy…"
                } else {
                    &self.message
                })
                .wrap(Wrap { trim: false })
                .style(Style::default().bg(BG).fg(LINE_NUMBER)),
                body,
            );
        }
        if self.doc.is_some() {
            let (toggle, _, slots) = tree_controls(left.inner(Margin::new(1, 1)));
            let focused = match (show_focus, self.focus) { (true, 1) => Some(false), (true, 2) => Some(true), _ => None };
            let enabled = self.enabled(Action::Timeline(false));
            let tabs = tree_view_tabs(f, scene, toggle, self.chronological, focused, self.pointer, enabled);
            if enabled {
                self.hits.extend(tabs.into_iter().zip([false, true]).filter(|(r, _)| !r.is_empty())
                    .map(|(r, chronological)| (r, Action::Timeline(chronological))));
            }
            for (rect, action, label) in [
                (slots[0], Action::New, "New"), (slots[1], Action::Edit, "Rename"), (slots[2], Action::Delete, "Delete"),
            ] {
                self.button(f, scene, rect, label, action, show_focus && self.is_focused(action));
            }
        }
        self.draw_actions(f,scene,actions_area,show_focus);
        crate::tui::keycaps::draw_scene_hint(f, scene, hints_area, hints);
    }

    pub(in super::super) fn draw_actions(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect, show_focus: bool) {
        let actions = self.actions();
        // On the empty/reopen screen there is no tree row to own initial focus.
        if self.doc.is_none() && self.focus == 0 && self.form.is_none() {
            if let Some(i) = actions.iter().position(|&a| self.enabled(a)) { self.focus = i + 1; }
        }
        let start = if self.doc.is_some() && !self.inline() { 5 } else { 0 };
        let count = actions.len() - start;
        let width = 11.min(area.width / count as u16);
        let left = area.right().saturating_sub(width * count as u16);
        for (i, &a) in actions[start..].iter().enumerate() {
            let rect = Rect::new(left + i as u16 * width, area.y, width, area.height);
            let label = match a {
                Action::Open => "Reopen",
                Action::Start => "Start draft",
                Action::Close => "Close",
                Action::SaveText => "Save",
                Action::DiscardText => "Discard",
                _ => "Back",
            };
            self.button(f, scene, rect, label, a, show_focus && self.focus == start + i + 1);
        }
    }

    pub(in super::super) fn begin_frame(&mut self) {
        self.hits.clear();
    }

    fn draw_entry(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect, show_focus: bool) {
        let focused = show_focus && self.is_focused(Action::Editor);
        let [head, status, tabs, content] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(if area.height >= 10 { 3 } else { 1 }),
            Constraint::Min(0),
        ]).areas(area);
        let Some(entry) = self.entry() else { return; };
        menu_text(f, scene, head, &entry.source_label, FG, PAPER);
        let dirty = self.dirty();
        let label = if self.stale { "Unsaved draft · reopen before saving" }
            else if dirty { "Unsaved draft · not sent" }
            else if self.is_snapshot() { "Local snapshot copy · not sent" }
            else if entry.markdown.is_some() { "Saved working copy · not sent" }
            else { "Blank working copy · original text not copied" };
        text(f, status, label, if dirty { LILAC } else { LINE_NUMBER }, PAPER);
        let width = if self.mode == 2 { 0 } else { (tabs.width / 3).min(15) };
        let [tabs, wrap] = Layout::horizontal([Constraint::Min(0), Constraint::Length(width)]).areas(tabs);
        if viewer::wrap_button(f, scene, wrap, !self.nowrap, show_focus && self.is_focused(Action::Wrap), self.pointer) {
            self.hits.push((wrap, Action::Wrap));
        }
        let choices = std::array::from_fn(|i| view::FooterTab {
            labels: viewer::DOCUMENT_TABS[i], available: true,
            state: ButtonState::new(show_focus && self.is_focused(Action::View(i + 1)), self.mode == i + 1),
        });
        let slots: [Rect; 2] = view::joined_footer_tabs(f, scene, scene.elapsed_ms, tabs, choices, |_, r| {
            self.pointer.is_some_and(|(x,y)| view::contains(r, x, y))
        });
        self.hits.extend(slots.into_iter().enumerate().filter(|(_, r)| !r.is_empty())
            .map(|(i, r)| (r, Action::View(i + 1))));
        self.hits.push((content, Action::Editor));
        if self.mode == 2 {
            let paragraph = self.metadata();
            self.metadata_area = content;
            self.metadata_end = paragraph.line_count(content.width.max(1)).saturating_sub(content.height as usize).min(u16::MAX as usize) as u16;
            self.metadata_row = self.metadata_row.min(self.metadata_end);
            f.render_widget(paragraph.scroll((self.metadata_row, 0)), content);
        } else if let Some(editor) = self.editor.as_mut() {
            editor.draw(f, scene, content, self.mode == 0, focused && self.editing_field && !self.stale && !self.pending.as_ref().is_some_and(|p| p.writing), !self.nowrap);
        }
    }

    fn metadata(&self) -> Paragraph<'static> {
            let d = self.doc.as_ref().expect("drawn only for an open draft");
            let category = self.selected_category();
            let basis = match d.source.as_ref().map(|s| s.basis) {
                None => "Temporary public snapshot copy",
                Some(herdr_trackr::inspection::ContextBasis::ActiveRuntime) => "OMP context at the time of capture",
                Some(herdr_trackr::inspection::ContextBasis::TaskSnapshot) => "Selected task snapshot",
                Some(herdr_trackr::inspection::ContextBasis::Unavailable) => "Unavailable",
            };
            let mut details = vec![
                Line::styled("Metadata · read-only", Style::default().fg(LILAC)),
                Line::from(format!("Source       {basis}")),
                Line::from(format!("Grouping     {}", category.map_or("—", |c| c.presentation.name.as_str()))),
            ];
            if let Some(source) = &d.source {
                details.push(Line::from(format!("Session      {}", source.session_id)));
                if let Some(attempt) = source.attempt { details.push(Line::from(format!("Attempt      {attempt}"))); }
                if let Some(sample) = source.sampled_at_ms { details.push(Line::from(format!("Capture (ms) {sample}"))); }
            }
            if let Some(entry) = self.entry() {
                details.push(Line::from(format!("Original     {}", entry.source_category_id)));
                if let Some(ms) = entry.source_timestamp_ms { details.push(Line::from(format!("Entry (ms)   {ms}"))); }
            }
            details.push(Line::from(format!("Revision     {}", d.revision)));
            Paragraph::new(details).wrap(Wrap { trim: false }).style(Style::default().bg(PAPER).fg(FG))
    }
    pub(in super::super) fn dialog(&mut self, f: &mut Frame, scene: &mut Scene) {
        self.hits.clear(); // Modal pointer events cannot reach the underlying controls.
        let private = self.original_under_dialog && !self.is_snapshot();
        if let Some(Form::Rename { name, child, name_hits, .. }) = &mut self.form {
            let status = if private && self.message.is_empty() { "Working copy only. Original context stays unchanged." }
                else { &self.message };
            category_menu::rename_dialog(f, scene, name_hits, category_menu::rename_title(*child), name,
                status, &mut self.focus, false, self.pointer);
            self.hits.extend(name_hits.iter().filter_map(|hit| Some((hit.rect, match hit.target {
                view::Target::ProjectNameInput { .. } => Action::Name,
                view::Target::ProjectRenameSave => Action::Save,
                view::Target::ProjectCancel => Action::Cancel,
                _ => return None,
            }))));
            return;
        }
        let Some(form) = &self.form else { return };
        let body = f.area();
        let category = matches!(form, Form::Category { .. });
        let width = body.width.min(if category { 64 } else { 42 });
        let stacked = category && width < 56;
        // The graphical pencil is centered in a two-cell slot. The ANSI pencil
        // occupies its first cell, already flush with the form.
        let form_inset = u16::from(category && scene.enabled);
        let text_width = width.saturating_sub(2 + form_inset).max(1);
        let lines = |s: &str| Paragraph::new(s).wrap(Wrap { trim: false })
            .line_count(text_width).min(u16::MAX as usize) as u16;
        let feedback_rows = if self.message.is_empty() { 0 } else { lines(&self.message) };
        let discard_question = if matches!(form, Form::Discard { next: Action::Close, .. }) && self.is_snapshot() {
            if self.message.is_empty() { "Save or discard all edits before closing? The original stays unchanged." }
            else { &self.message }
        } else { "Save these edits or discard them? The original stays unchanged." };
        const START: &str = "Start a private working copy with just the entry names? The text starts blank. The original stays unchanged.";
        let rows = match form {
            Form::Rename { .. } => unreachable!(),
            Form::Start => lines(START),
            Form::Category { .. } => 6 + 3 * u16::from(stacked) + feedback_rows,
            Form::Move { .. } => 3 + feedback_rows,
            Form::Delete { question, .. } => lines(question),
            Form::Discard { .. } => lines(discard_question),
        };
        let title = match form {
            Form::Rename { .. } => unreachable!(),
            Form::Start => "Start Working Copy?",
            Form::Discard { .. } => "Unsaved Edits",
            Form::Move { .. } => "Move Entry",
            Form::Delete { .. } => match (self.selected_category().is_some_and(|c| c.parent_id.is_some()), private) {
                (true, true) => "Delete Working Subcategory?",
                (true, false) => "Delete Subcategory?",
                (false, true) => "Delete Working Category?",
                (false, false) => "Delete Category?",
            },
            Form::Category { parent_id: Some(_), .. } => "New Subcategory",
            Form::Category { .. } if private => "New Working Category",
            Form::Category { .. } => "New Category",
        };
        let title = view::CompactTitle::new(title, width, scene.enabled);
        let body_rows = rows.saturating_add(3);
        let height = title.panel_height(body_rows).min(body.height);
        let panel = Rect::new(
            body.x + (body.width - width) / 2,
            body.y + (body.height - height) / 2,
            width,
            height,
        );
        scene.native_overlay = true;
        scene.native_captions = panel.inner(Margin::new(1, 1));
        if let Some(Form::Delete { question, .. }) = &self.form {
            let [yes, no] = view::deletion_dialog(f, scene, panel, &title, question, rows);
            self.button(f, scene, yes, "Delete", Action::Save, self.focus == 0);
            self.button(f, scene, no, "Cancel", Action::Cancel, self.focus == 1);
            return;
        }
        if matches!(self.form, Some(Form::Start | Form::Discard { .. })) {
            let start = matches!(self.form, Some(Form::Start));
            let question = if start { START } else { discard_question };
            let inside = view::compact_dialog_header(f, scene, panel, &title, IconKind::Edit, body_rows);
            let [_, _, save, discard] = view::rename_controls(inside, 0);
            let message = Rect::new(inside.x, inside.y, inside.width, save.y.saturating_sub(inside.y));
            f.render_widget(Paragraph::new(question).style(view::normal()).wrap(Wrap { trim: false }), message);
            // Like Rename Workspace: two cells of padding on either side of each label.
            let discard = Rect::new(discard.x, discard.y, 11.min(inside.right().saturating_sub(discard.x)), discard.height);
            let buttons = if start {
                [(save, "Start", view::MAUVE, Action::Save, self.focus == 0),
                 (discard, "Cancel", view::MUTED, Action::Cancel, self.focus == 1)]
            } else {
                [(save, "Save", view::MAUVE, Action::SaveText, self.focus == 1),
                 (discard, "Discard", view::MUTED, Action::Save, self.focus == 0)]
            };
            for (rect, label, ink, action, focused) in buttons {
                let enabled = self.enabled(action);
                let hovered = self.pointer.is_some_and(|(x,y)| view::contains(rect, x, y));
                view::compact_dialog_button(f, scene, rect, label, ink, focused, hovered, enabled);
                if enabled { self.hits.push((rect, action)); }
            }
            return;
        }
        let inside = view::compact_dialog_header(f, scene, panel, &title, IconKind::Edit, body_rows);
        let inset = form_inset.min(inside.width);
        let inside = Rect { x: inside.x + inset, width: inside.width - inset, ..inside };
        let h = if inside.height >= (if category { 9 + 3 * u16::from(stacked) } else { 6 }) { 3 } else { 1 };
        let [field, selectors, extra, feedback, _] = Layout::vertical([
            Constraint::Length(if category { h } else { 0 }),
            Constraint::Length(h),
            Constraint::Length(if stacked { h } else { 0 }),
            Constraint::Min(0),
            Constraint::Length(h),
        ])
        .areas(inside);
        // Both pickers use adjacent hit boxes. The rounded outlines already
        // supply half a cell of padding on either side of each shared edge.
        const PICKER: u16 = 3 + 7 + 3;
        const SYMBOL_CAPTION: &str = "Symbol:";
        const COLOR_CAPTION: &str = "Color:";
        const LABEL_GAP: u16 = 1;
        const SYMBOL_LABEL: u16 = SYMBOL_CAPTION.len() as u16 + LABEL_GAP;
        const COLOR_LABEL: u16 = COLOR_CAPTION.len() as u16 + LABEL_GAP;
        const GROUP_GAP: u16 = 3;
        const HEX: u16 = 11;
        let (chooser, ink) = if category && !stacked {
            let [symbol, ink] = Layout::horizontal([
                Constraint::Length(SYMBOL_LABEL + PICKER + GROUP_GAP), Constraint::Min(0),
            ]).areas(selectors);
            (symbol, ink)
        } else { (selectors, extra) };
        let reserved_picker = if stacked { 9 } else { PICKER };
        let hex_width = HEX.min(ink.width.saturating_sub(COLOR_LABEL + reserved_picker)).max(3);
        let picker_width = PICKER.min(ink.width.saturating_sub(COLOR_LABEL + hex_width));
        let picker = |r: Rect| {
            let width = picker_width.min(r.width);
            let arrow = 3.min(width / 3);
            let center = width - 2 * arrow;
            let slot = |x, width| Rect::new(r.x + x, r.y, width, r.height);
            [slot(0, arrow), slot(arrow, center), slot(arrow + center, arrow)]
        };
        let (value, caption) = match self.form.as_ref().unwrap() {
            Form::Category { name, symbol, .. } => {
                let (control, slot) = view::rename_field(f, field, self.focus == 0);
                self.hits.push((control, Action::Name));
                let lines = name.lines(slot.width.max(1) as usize);
                let (line, col) = name.cursor_position(&lines);
                if let Some(l) = lines.get(line) {
                    f.render_widget(
                        Paragraph::new(view::input_line(
                            &name.text,
                            l,
                            name.selection(),
                            scene.elapsed_ms,
                        )),
                        slot,
                    );
                }
                if self.focus == 0 && self.editing_field && !slot.is_empty() {
                    scene.native_text = slot;
                    f.set_cursor_position((slot.x + (col as u16).min(slot.width - 1), slot.y));
                }
                (symbol.clone(), SYMBOL_CAPTION)
            }
            Form::Move { target, .. } => {
                let c = &self.doc.as_ref().unwrap().categories[*target].presentation;
                (format!("{} {}", c.symbol, c.name), "Move to:")
            }
            _ => unreachable!(),
        };
        let [l, r] = Layout::horizontal([Constraint::Length(if category { SYMBOL_LABEL } else { 8 }), Constraint::Min(0)]).areas(chooser);
        menu_text(f, scene, l, caption, FG, BG);
        let [prev, center, next] = if category { picker(r) } else { view::editor_selector(r) };
        let focused = self.focus == usize::from(category);
        self.button(f, scene, prev, "‹", Action::Previous, focused);
        self.button(
            f,
            scene,
            center,
            &view::ellipsis(&value, center.width.saturating_sub(2) as usize),
            Action::Choose,
            focused,
        );
        self.button(f, scene, next, "›", Action::Next, focused);
        if category {
            let [label, palette, hex, _] = Layout::horizontal([
                Constraint::Length(COLOR_LABEL), Constraint::Length(picker_width),
                Constraint::Length(hex_width), Constraint::Min(0),
            ]).areas(ink);
            menu_text(f, scene, label, COLOR_CAPTION, FG, BG);
            let [left, swatch, right] = picker(palette);
            self.button(f, scene, left, "‹", Action::Palette(false), self.focus == 2);
            self.button(f, scene, right, "›", Action::Palette(true), self.focus == 2);
            let Some(Form::Category { color, .. }) = &self.form else { unreachable!() };
            let swatch_color = color.text.parse().unwrap_or(view::MUTED);
            let state = ButtonState::new(self.focus == 2, false);
            let sample = if scene.enabled { "" } else { "■" };
            crate::tui::menu::scene_button(f, scene, Line::styled(sample, view::normal().fg(swatch_color)),
                swatch, state, true, h == 1);
            if scene.enabled && !swatch.is_empty() {
                scene.icons.push(Icon {
                    rect: Rect::new(swatch.x, swatch.y + (swatch.height - 1) / 2, swatch.width, 1),
                    kind: IconKind::ColorSwatch, heading: false, color: swatch_color,
                    background: state.style(true).bg.unwrap_or(Color::Reset), gradient: None,
                });
            }
            self.hits.push((swatch, Action::ColorFocus));
            let block = view::rounded().borders(if h == 3 { Borders::ALL } else { Borders::LEFT | Borders::RIGHT })
                .border_style(view::normal().fg(view::button_border(self.focus == 3)));
            let slot = block.inner(hex);
            f.render_widget(block, hex);
            self.hits.push((hex, Action::Hex));
            let lines = color.lines(slot.width.max(1) as usize);
            let (line, col) = color.cursor_position(&lines);
            if let Some(l) = lines.get(line) {
                f.render_widget(Paragraph::new(view::input_line(&color.text, l, color.selection(), scene.elapsed_ms)), slot);
            }
            if self.focus == 3 && self.editing_field && !slot.is_empty() {
                scene.native_text = slot;
                f.set_cursor_position((slot.x + (col as u16).min(slot.width - 1), slot.y));
            }
        }
        text(
            f,
            feedback,
            &self.message,
            LINE_NUMBER,
            BG,
        );
        let [_, _, save, cancel] = view::rename_controls(inside, feedback_rows);
        let first = if category { 4 } else { 1 };
        self.button(f, scene, save, "Save", Action::Save, self.focus == first);
        self.button(
            f,
            scene,
            cancel,
            "Cancel",
            Action::Cancel,
            self.focus == first + 1,
        );
    }
}
