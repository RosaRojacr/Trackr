//! Shared viewport for the inspector paper and its expanded, wrapped reading view.
use super::*;
use crate::tui::menu::ButtonState;
use std::borrow::Cow;
use unicode_width::UnicodeWidthStr;

mod document;
mod tool_doc;
mod tool_edit;
pub(super) use tool_doc::ToolField;
pub(super) use tool_edit::FieldEdit;
pub(super) use document::Document;
mod paper;
pub(super) use paper::Paper;

pub(super) const DOCUMENT_TABS: [[&str; 3]; 2] = [
    ["Raw Text", "Raw", "R"], ["Metadata", "Meta", "M"],
];

pub(super) const TOOL_FOCUS: usize = 25;
pub(super) const FIELD_FOCUS: usize = 26;
pub(super) const REFERENCE_FOCUS: usize = 27;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ToolFold {
    pub(super) entry: usize,
    pub(super) section: Option<usize>,
}

// Attached only to a typed native definition or an explicitly selected private reference.
// Collapsed tools don't parse or allocate a second representation of their schema.
#[derive(Default)]
pub(super) struct ToolView {
    open: Option<bool>,
    details: std::cell::OnceCell<Box<ToolDetails>>,
}

struct ToolDetails {
    doc: Option<tool_doc::ToolDoc>,
    sections: Vec<usize>,
}

impl ToolView {
    fn details(&self, source: &str) -> &ToolDetails {
        self.details.get_or_init(|| Box::new(ToolDetails {
            doc: tool_doc::parse(source), sections: Vec::new(),
        }))
    }
}

pub(super) enum Mark {
    Entry(usize, usize),
    Line(usize, usize),
}

pub(super) fn gutter(area: Rect, lines: Option<usize>) -> (Rect, Rect) {
    let width = lines.map_or(1, |n| n.max(1).ilog10() as u16 + 3).min(area.width.saturating_sub(1));
    (Rect::new(area.x, area.y, width, area.height),
     Rect::new(area.x + width, area.y, area.width - width, area.height))
}

pub(super) fn line_number(f: &mut Frame, gutter: Rect, y: u16, logical: usize) {
    let mut n = logical + 1;
    for x in (gutter.x..gutter.right().saturating_sub(1)).rev() {
        f.buffer_mut()[(x, y)].set_char(char::from(b'0' + (n % 10) as u8)).set_fg(LINE_NUMBER).set_bg(PAPER);
        n /= 10;
        if n == 0 { break; }
    }
}

pub(super) fn wrap_button(
    f: &mut Frame, scene: &mut Scene, area: Rect, wrap: bool, focused: bool, pointer: Option<(u16, u16)>,
) -> bool {
    let space = area.width.saturating_sub(if area.height >= view::MENU_CONTROL_HEIGHT { 2 } else { 0 });
    let label = if space >= 13 { if wrap { "Wrap on" } else { "Wrap off" } }
        else if space >= 5 { if wrap { "Wrap+" } else { "Wrap-" } }
        else if space >= 4 { "Wrap" } else { "W" };
    let shortcut = (usize::from(space) >= label.len() + 5).then_some("F8");
    super::super::roster_button(f, scene, area, label, shortcut, view::Target::Cancel,
        ButtonState::new(focused, wrap), true, pointer)
}
impl Inspector {
    fn selected_reference(&self) -> Option<(usize, Uuid)> {
        use herdr_trackr::inspection::owner::authored::Effect;
        if self.page != Page::Live { return None; }
        let node = *self.rows.get(self.row)?;
        let Node::Entry(i) = node else { return None };
        let owner::Target::Entry(id) = self.owner_tree.target(node)? else { return None };
        if self.draft_text(i).is_some() { return None; }
        self.owner_panel.as_ref()?.document()?.authored.entries.iter()
            .any(|e| e.id == *id && e.effect == Effect::Reference).then_some((i, *id))
    }
    pub(super) fn toggle_reference_docs(&mut self) {
        let Some((i, id)) = self.selected_reference() else {
            self.notice = "Select a private reference to open the tool view.".into(); return;
        };
        if self.reference_view.take().is_none() {
            let tool = ToolView::default();
            if tool.details(&self.entries[i].text).doc.is_none() {
                self.notice = "This reference isn’t a supported tool definition. Nothing changed.".into(); return;
            }
            self.reference_view = Some((id, tool));
            self.notice = if self.owner_panel.as_ref().is_some_and(|p| p.editable_reference(id, &self.entries[i].text)) {
                "Private tool view · click a field or focus it and press Enter"
            } else { "Private tool view · read-only" }.into();
        }
        self.focus = REFERENCE_FOCUS;
        self.auto_tool_tab = false;
        self.focus_field = None;
        self.set_tab(0);
        self.document.key = None;
        self.paper.clear_content();
    }
    pub(super) fn edit_tool_field(&mut self, slot: usize) {
        if self.tab != 0 || self.document.key != Some(self.document_key()) { return; }
        let Some((i, id)) = self.selected_reference() else { return };
        if !self.reference_view.as_ref().is_some_and(|v| v.0 == id) { return; }
        let Some(field) = self.document.field(slot) else { return };
        let panel = self.owner_panel.as_mut().unwrap();
        panel.paper_tool_field(id, &self.entries[i].text, field);
        if panel.paper_active() { self.return_view = None; }
    }
    pub(super) fn toggle_tool_fold(&mut self, fold: ToolFold) {
        if self.tab != 0 || self.document.key != Some(self.document_key()) { return; }
        let tool = if self.reference_view.is_some() && self.rows.get(self.row) == Some(&Node::Entry(fold.entry)) {
            &mut self.reference_view.as_mut().unwrap().1
        } else if let Some(Presentation::Tool(tool)) = self.entries.get_mut(fold.entry).and_then(|e| e.formatted.as_mut()) {
            tool
        } else { return };
        if let Some(section) = fold.section {
            let Some(details) = tool.details.get_mut() else { return };
            if let Some(i) = details.sections.iter().position(|&s| s == section) {
                details.sections.swap_remove(i);
            } else { details.sections.push(section); }
        } else {
            tool.open = Some(!tool.open.unwrap_or(self.document.first_tool == Some(fold.entry)));
        }
        self.focus = TOOL_FOCUS;
        self.focus_fold = Some(fold);
        self.document.key = None;
    }
    pub(super) fn toggle_wrap(&mut self) {
        self.paper.restore = self.reading_mark();
        self.working.toggle_wrap();
        self.paper.follow = self.working.paper_focused();
        if !self.working.nowrap { self.horizontal = 0; }
    }
    pub(super) fn set_tab(&mut self, tab: usize) {
        self.tab = tab;
        self.focused_tab = tab;
        self.scroll = 0;
        self.horizontal = 0;
        self.paper.restore = None;
    }

    pub(super) fn pan(&mut self, right: bool) {
        self.horizontal = if right { self.horizontal.saturating_add(4).min(self.max_horizontal) }
            else { self.horizontal.saturating_sub(4) };
    }

    /// A group is an index, not a serialization. Never join observed field values
    /// with invented separators and offer the result as the outgoing request.
    pub(super) fn observation_index(&self) -> bool {
        self.page == Page::Live && self.owner_panel.as_ref().is_some_and(owner::Panel::observing) && matches!(
            self.rows.get(self.row).and_then(|&n| self.owner_tree.target(n)), Some(owner::Target::RequestRoot | owner::Target::RequestGroup))
    }
    pub(super) fn copy_text(&self, formatted: bool) -> Cow<'_, str> {
        let Some(&node) = self.rows.get(self.row) else { return Cow::Borrowed("") };
        if !formatted && self.observation_index() { return Cow::Borrowed(""); }
        if formatted {
            return if self.tab == 0 && self.document.key == Some(self.document_key()) && self.document.first_tool.is_none()
                && !self.document.supplemental && self.document.version.1.is_none() && self.working.paper_version() == self.document.version {
                Cow::Borrowed(&self.document.text)
            } else { Cow::Owned(Document::formatted_copy(self).text) };
        }
        // The stored bytes, not displayed lines or the gutter, are the clipboard authority.
        if let Node::Entry(i) = node {
            let e = &self.entries[i];
            return Cow::Borrowed(if e.available { self.reader_text(i) } else { "" });
        }
        let mut items=self.entries.iter().enumerate().filter(|(i,e)|e.available && node.contains(*i,e,&self.grouping)).map(|(i,_)|self.reader_text(i));
        let Some(first)=items.next() else{return Cow::Borrowed("");};
        let Some(second)=items.next() else{return Cow::Borrowed(first);};
        let mut result=String::with_capacity(first.len()+second.len()+2);
        result.push_str(first);
        for text in std::iter::once(second).chain(items) {result.push_str("\n\n");result.push_str(text);}
        Cow::Owned(result)
    }

    fn document_key(&self) -> (Option<Node>, usize, bool) {
        (self.rows.get(self.row).copied(), self.tab, self.loaded)
    }

    fn prepare_document(&mut self) {
        let key = self.document_key();
        let version = self.working.paper_version();
        if self.document.key != Some(key) || self.document.version != version {
            if self.document.key.is_some_and(|(node,_,_)| node != key.0) { self.horizontal = 0; }
            self.document = Document::build(self, self.tab);
            self.document.key = Some(key);
            self.document.version = version;
        }
    }

    fn breadcrumb(&self, f: &mut Frame, scene: &mut Scene, area: Rect) {
        if area.is_empty() { return; }
        let Some(Row(group, _)) = self.selected() else {
            menu_text(f, scene, area, "No selection", LINE_NUMBER, BG);
            return;
        };
        let (tokens, percent) = self.selected_amounts();
        let amount = match (tokens.as_ref(), percent.as_ref()) {
            ("—", _) if area.width < 42 => "tok n/a".into(),
            ("—", _) => "Tokens unavailable".into(),
            (n, "—") if area.width < 42 => format!("{n} tok"),
            (n, pct) if area.width < 42 => format!("{n} tok ({pct})"),
            (n, "—") => format!("{n} tokens"),
            (n, pct) => format!("{n} tokens ({pct})"),
        };
        let width = amount.width() as u16;
        let reserve = if area.width >= width + 12 { width + 1 } else { 0 };
        let [path, count] = Layout::horizontal([Constraint::Min(1),Constraint::Length(reserve)]).areas(area);
        let path_text = self.selection_path();
        // Preserve the selected leaf when space does not permit the entire breadcrumb.
        let available = usize::from(path.width.saturating_sub(HEADING_ICON_WIDTH + 1));
        let crumb = if path_text.width() <= available { Cow::Borrowed(&*path_text) } else {
            let leaf = path_text.rsplit(" / ").next().unwrap_or(&path_text);
            Cow::Owned(view::ellipsis(&format!("… / {leaf}"), available))
        };
        category_heading(f, scene, path, &self.grouping, group, &crumb);
        if reserve > 0 { menu_text(f, scene, count, &amount, LINE_NUMBER, BG); }
    }

    fn tabs(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect) {
        let binary = self.page == Page::Live && self.rows.get(self.row).and_then(|&n| self.owner_tree.target(n)).is_some_and(|t|
            matches!(t,owner::Target::Request(_,id) if self.owner_panel.as_ref().and_then(|p| p.request_row(id)).is_some_and(|r| r.media.is_some())));
        let tab = |i, labels| view::FooterTab {
            labels, available: true,
            state: ButtonState::new(self.reader_focus(1) && self.focused_tab == i, self.tab == i),
        };
        let hover = |_: usize, r| self.pointer.is_some_and(|(x,y)| view::contains(r,x,y));
        if binary {
            let tabs = [tab(0, ["Preview","View","P"]), tab(1, ["Bytes","Hex","B"]), tab(2, DOCUMENT_TABS[1])];
            let slots = view::joined_footer_tabs(f, scene, scene.elapsed_ms, area, tabs, hover);
            self.hits.extend(slots.into_iter().enumerate().filter(|(_, r)| !r.is_empty())
                .map(|(i, r)| (r, Hit::Tab(i))));
        } else {
            let tabs = [tab(1, DOCUMENT_TABS[0]), tab(2, DOCUMENT_TABS[1])];
            let slots = view::joined_footer_tabs(f, scene, scene.elapsed_ms, area, tabs, hover);
            self.hits.extend(slots.into_iter().enumerate().filter(|(_, r)| !r.is_empty())
                .map(|(i, r)| (r, Hit::Tab(i + 1))));
        }
    }

    fn viewer_toolbar(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect) {
        let save_width = if self.page == Page::Live || self.working.inline() { (area.width / 5).min(11) } else { 0 };
        let discard_width = if save_width == 0 { 0 } else { (area.width / 3).min(19) };
        let remaining = area.width - save_width - discard_width;
        let wrap_width = if remaining >= 44 { 15 } else { (remaining / 4).min(10) };
        let offer_reference = self.selected_reference().is_some() && !self.owner_panel.as_ref().is_some_and(owner::Panel::inline);
        let docs_width = if offer_reference { (remaining / 4).min(16) } else { 0 };
        let [tabs, docs, wrap, discard, save] = Layout::horizontal([Constraint::Min(0), Constraint::Length(docs_width),
            Constraint::Length(wrap_width), Constraint::Length(discard_width), Constraint::Length(save_width)]).areas(area);
        self.tabs(f, scene, tabs);
        if offer_reference {
            let label = if docs.width >= 11 { "Tool docs" } else { "Docs" };
            if super::super::roster_button(f, scene, docs, label, Some("T"), view::Target::Edit,
                ButtonState::new(self.reader_focus(REFERENCE_FOCUS), self.reference_view.is_some()), true, self.pointer) {
                self.hits.push((docs, Hit::ReferenceDocs));
            }
        }
        if wrap_button(f, scene, wrap, !self.working.nowrap, self.reader_focus(14), self.pointer) {
            self.hits.push((wrap, Hit::Wrap));
        }
        if !discard.is_empty() { self.draw_action(f,scene,discard,InspectorAction::DiscardText,"Discard Edits"); }
        if !save.is_empty() { self.draw_action(f,scene,save,InspectorAction::SaveText,"Save"); }
    }

    // A one-line reader has no spare cells for a box. Keep the text intact
    // and show the same focused fill down its leading edge instead.
    pub(super) fn compact_paper_focus(f: &mut Frame, paper: Rect) {
        if !paper.is_empty() {
            let buffer = f.buffer_mut();
            for y in paper.y..paper.bottom() { buffer[(paper.x,y)].set_bg(crate::tui::menu::FOCUSED_FILL); }
        }
    }

    pub(super) fn draw_viewer(&mut self, f: &mut Frame, scene: &mut Scene, outer: Rect, edges: [i32;4]) {
        use Constraint::{Length as L, Min as M};
        let inside = edged_panel(f, scene, outer, BG, EDGE, edges);
        let compact = inside.height < 9;
        let [crumb, tabs, paper] = Layout::vertical([L(if compact { 1 } else { 2 }), L(if compact { 1 } else { 3 }), M(1)]).areas(inside);
        self.breadcrumb(f, scene, crumb);
        if scene.enabled && !compact { view::menu_divider_at(f, scene, inside, u32::from(crumb.bottom()) * 2); }
        self.viewer_toolbar(f, scene, tabs);
        let focused = self.reader_focus(2) || self.working.inline() && self.working.is_focused(working::Action::Editor);
        let border = if focused { view::MENU_SELECTED_BORDER } else { EDGE };
        let frame = paper.height >= 4;
        let inner = if frame { edged_panel(f, scene, paper, PAPER, border, [0;4]) }
            else { f.render_widget(Block::default().style(Style::default().bg(PAPER)), paper); paper };
        self.hits.push((paper, Hit::Body));
        self.draw_reader_or_editor(f, scene, inner);
        if !frame && focused { Self::compact_paper_focus(f, paper); }
    }

    fn draw_reader_or_editor(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect) {
        let focused = self.reader_focus(2);
        if self.tab < 2 && let Some(panel) = self.owner_panel.as_mut().filter(|p| p.inline()) {
            let mut body = area;
            // Keep the first formatted line and leading gutter aligned with the
            // paper. The heading is presentation, never part of the saved text.
            if self.tab == 0 {
                if self.scroll == 0 && body.height > 1 && let Some(Node::Entry(i)) = self.rows.get(self.row) {
                    text(f,Rect::new(area.x+1,area.y,area.width.saturating_sub(1),1),&self.entries[*i].label,LILAC,PAPER);
                    body.y += 1;
                    body.height -= 1;
                }
                body.x += u16::from(body.width > 0);
                body.width = body.width.saturating_sub(1);
            }
            panel.draw_inline(f,scene,body,!self.working.nowrap,focused);
        } else { self.draw_reader(f,scene,area); }
    }

    fn draw_reader(&mut self, f: &mut Frame, scene: &mut Scene, inner: Rect) {
        if self.page == Page::Live && self.tab < 2 && let Some(owner::Target::Request(_,id)) = self.rows.get(self.row).and_then(|&n| self.owner_tree.target(n))
            && let Some(max) = self.owner_panel.as_mut().and_then(|p| p.draw_request_media(f,inner,id,self.tab==1,&mut self.scroll)) {
            scene.native_text = inner; // Preserve pixel half-blocks on terminals with a graphics overlay.
            self.max_scroll = max;
            self.max_horizontal = 0;
            self.paper.clear_content();
            return;
        }
        // A projected page already indexes the actual editor buffer, so do not
        // also materialize an independently wrapped copy just to size its gutter.
        let target = self.rows.get(self.row).and_then(|&n| self.owner_tree.target(n));
        let owner_text = self.page == Page::Live && (target.is_some_and(|t| matches!(t, owner::Target::Live(_) | owner::Target::Entry(_)
            | owner::Target::Note(_) | owner::Target::Request(..) | owner::Target::RequestGroup | owner::Target::RequestRoot | owner::Target::Category(_)))
            || self.rows.get(self.row).is_some_and(|&n| self.owner_tree.contains_live_binding(n,&self.entries,&self.grouping)));
        let request_help = self.page == Page::Live && self.tab < 2 && matches!(target, Some(owner::Target::Request(_, id))
            if self.owner_panel.as_ref().and_then(|p| p.request_row(id)).and_then(|r| document::request_help(r, self.tab)).is_some());
        let projected = self.tab < 2 && !request_help && !self.observation_index() && !(self.tab == 0 && self.reference_view.is_some())
            && (self.task_id.is_some() && self.runtime.basis.is_none() || self.tab == 1 && self.runtime.basis.is_some() || owner_text)
            && self.selection_projectable() && self.rows.get(self.row).is_some_and(|&n| self.related_inputs(n).is_empty());
        if !projected { self.prepare_document(); }
        let numbered = if projected { self.tab == 1 } else { self.document.numbered };
        let split = |lines| gutter(inner, numbered.then_some(lines));
        let (mut gutter, mut available) = split(if projected { self.paper.lines() } else { self.document.line_count() });
        let viewport = if projected {
            let mut v = self.paper_viewport(available);
            let actual = split(self.paper.lines());
            if actual.0.width != gutter.width {
                (gutter, available) = actual;
                v = self.paper_viewport(available);
            }
            v
        } else {
            self.paper.clear_content();
            self.document.viewport(available, !self.working.nowrap, &mut self.scroll)
        };
        self.restore_mark();
        self.paper.area = viewport.text;
        if projected {
            self.draw_paper(f, scene, viewport.text, numbered.then_some(gutter));
        } else {
            self.max_horizontal = if self.working.nowrap { self.document.widest.saturating_sub(viewport.text.width.into()) } else { 0 };
            self.horizontal = self.horizontal.min(self.max_horizontal);
            self.paint_rows(f, viewport.text, numbered.then_some(gutter), usize::from(viewport.text.height));
        }
        self.paper.rails.draw(f, viewport, self.max_horizontal, self.max_scroll, self.horizontal, self.scroll);
        // This whole rectangle is cell paint, including line numbers and moving
        // thumbs. Retain the surrounding SIXEL chrome on a paper-only scroll.
        scene.native_text = inner;
    }

    pub(super) fn draw_expanded(&mut self, f: &mut Frame, scene: &mut Scene, area: Rect) {
        use Constraint::{Length as L, Min as M};
        let inside = panel(f, scene, area, PAPER, if self.reader_focus(2) { view::MENU_SELECTED_BORDER } else { EDGE });
        let keys_width = inside.width.saturating_sub(8);
        let hint = if let Some(panel) = self.owner_panel.as_ref().filter(|p| p.inline()) { panel.hint() }
            else if self.find.is_some() { "Enter: next · Shift+Enter: previous · Esc: close Find" }
            else if keys_width >= 76 { "PgUp/PgDn: scroll · F8: wrap · Ctrl+F: find · G: line · Esc: return" }
            else if keys_width >= 24 { "F8: wrap · Esc: return" } else { "Esc: return" };
        let hint_rows = crate::tui::keycaps::hint_rows(hint, keys_width).max(1);
        let [heading, tabs, body, footer] = Layout::vertical([L(1), L(if inside.height >= 16 { 3 } else { 1 }), M(0), L(hint_rows)]).areas(inside);
        self.breadcrumb(f, scene, heading);
        self.viewer_toolbar(f, scene, tabs);
        if self.find.is_some() { self.draw_find(f, scene, body); }
        else {
            self.hits.push((body, Hit::Body));
            self.draw_reader_or_editor(f, scene, body);
        }
        let [close, keys] = Layout::horizontal([L(8), M(1)]).areas(footer);
        self.draw_action(f, scene, close, InspectorAction::Close, "Close");
        if let Some(q) = &self.jump {
            text(f, keys, &format!("Line: {q}▏"), LILAC, BG);
        } else if !self.notice.is_empty() { text(f, keys, &self.notice, LILAC, BG); }
        else if self.page == Page::Live && self.runtime.basis != Some("Live OMP context") && let Some(panel) = &self.owner_panel {
            text(f, keys, panel.status(), LINE_NUMBER, BG);
        }
        else { crate::tui::keycaps::draw_scene_hint(f, scene, keys, hint); }
    }

    fn paint_rows(&mut self, f: &mut Frame, area: Rect, gutter: Option<Rect>, slots: usize) {
        let height = self.document.height();
        self.max_scroll = height.saturating_sub(slots);
        self.scroll = self.scroll.min(self.max_scroll);
        for y in 0..slots.min(height.saturating_sub(self.scroll)) {
            let (logical, gap, bytes) = self.document.clip(self.scroll + y, self.horizontal, area.width.into());
            let mut bg = PAPER;
            let control = self.document.fold_at(logical).map(Hit::ToolFold)
                .or_else(|| self.document.field_at(logical).map(Hit::ToolField));
            if let Some(hit) = control {
                let r = Rect::new(area.x, area.y + y as u16, area.width, 1);
                if let Some((prior, _)) = self.hits.last_mut().filter(|(_, h)| *h == hit) {
                    prior.height += 1; // A wrapped field or heading is still one keyboard stop.
                } else { self.hits.push((r, hit)); }
                if match hit {
                    Hit::ToolFold(fold) => self.reader_focus(TOOL_FOCUS) && self.focus_fold == Some(fold),
                    Hit::ToolField(i) => self.reader_focus(FIELD_FOCUS) && self.focus_field == Some(i),
                    _ => false,
                } {
                    bg = crate::tui::menu::FOCUSED_FILL;
                    f.render_widget(Block::default().style(Style::default().bg(bg)), r);
                }
            }
            if let Some(g) = gutter.filter(|_| self.document.first_segment(self.scroll + y)) {
                line_number(f, g, area.y + y as u16, logical);
            }
            // SIXEL and native selectable characters share the same clipped and styled row.
            let mut x = area.x + gap as u16;
            self.document.paint(logical, bytes, |value, ink| {
                let color = if bg == PAPER { ink } else { view::MENU_SELECTED_BORDER };
                let remaining = usize::from(area.right().saturating_sub(x));
                if remaining != 0 && !value.is_empty() {
                    (x, _) = f.buffer_mut().set_stringn(x, area.y + y as u16, value, remaining,
                        Style::default().fg(color).bg(bg));
                }
            });
        }
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn tool_folds_are_real_reader_controls_and_never_change_raw_or_formatted_exports() {
        use herdr_trackr::inspection::{ContextEntry, owner::LocalSource};
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "Owner".into());
        v.page = Page::Live;
        v.runtime.owner_epoch = Some(Uuid::nil());
        v.runtime.basis = Some("Live OMP context");
        let first = r#"{"name":"one","description":"First body.\nExamples:\nExample payload."}"#;
        let second = r#"{"name":"two","description":"Second body."}"#;
        let entry = |label: &str, raw: &str| ContextEntry { category: "builtin".into(),
            label: label.into(), raw: Some(raw.into()), timestamp_ms: None, estimate: None, tool: None, truncated: false };
        let reference = LocalSource { id: "a".repeat(64), kind: LocalSourceKind::BundledTemplate,
            category: "builtin".into(), label: "one help source".into(), raw: second.into() };
        v.replace_contents(None, vec![], vec![entry("one", first), entry("two", second)], vec![reference]);
        v.select_tree_row(v.rows.iter().position(|&r| r == Node::Category(3)).unwrap());
        v.set_tab(0);
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let mut c = Clipboard::Memory(String::new());
        let mut draw = |v: &mut Inspector| {
            v.hits.clear();
            term.draw(|f| { let area = f.area(); v.draw_viewer(f, &mut Scene::default(), area, [0; 4]); }).unwrap();
        };
        draw(&mut v);
        assert!(v.document.text.contains("First body."));
        assert!(!v.document.text.contains("Example payload.") && !v.document.text.contains("Second body."));
        let fold = ToolFold { entry: 0, section: Some(0) };
        let at = v.hits.iter().find(|(_, h)| *h == Hit::ToolFold(fold)).unwrap().0;
        v.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: at.x, row: at.y, modifiers: KeyModifiers::NONE }, &mut c);
        draw(&mut v);
        assert!(v.document.text.contains("Example payload."));
        assert_eq!(v.focus_fold, Some(fold));
        v.key(KeyEvent::from(KeyCode::Enter), &mut c);
        draw(&mut v);
        assert!(!v.document.text.contains("Example payload."));
        v.key(KeyEvent::from(KeyCode::Char('v')), &mut c);
        let formatted = c.paste().unwrap();
        assert!(formatted.contains("Example payload.") && formatted.contains("Second body."));
        assert!(!formatted.contains('▸') && !formatted.contains('▾'));
        v.key(KeyEvent::from(KeyCode::Char('c')), &mut c);
        assert_eq!(c.paste().unwrap(), format!("{first}\n\n{second}"));
        v.select_tree_row(v.rows.iter().position(|&r| r == Node::Entry(1)).unwrap());
        v.key(KeyEvent::from(KeyCode::Char('c')), &mut c);
        assert_eq!(c.paste().unwrap(), second);
        // Even a valid schema in a packaged help source isn't the active tool descriptor.
        v.select_tree_row(v.rows.iter().position(|&r| r == Node::Entry(2)).unwrap());
        draw(&mut v);
        assert!(v.document.text.contains(second));
        assert!(!v.hits.iter().any(|(_, h)| matches!(h, Hit::ToolFold(_))));
        v.set_tab(1);
        draw(&mut v);
        assert!(!v.hits.iter().any(|(_, h)| matches!(h, Hit::ToolFold(_))));
    }

    #[test]
    fn wrap_and_raw_share_active_fill_and_label_palette_even_when_focused_or_hovered() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "Owner".into());
        v.set_tab(1);
        let mut terminal = Terminal::new(TestBackend::new(64, 3)).unwrap();
        for graphics in [false, true] {
            for height in [1, 3] {
                for (focus, hovered) in [(0, false), (14, false), (14, true)] {
                    v.focus = focus;
                    v.pointer = hovered.then_some((63, 0));
                    v.hits.clear();
                    let mut scene = Scene::default();
                    scene.enabled = graphics;
                    terminal.draw(|f| v.viewer_toolbar(f, &mut scene, Rect::new(0, 0, 64, height))).unwrap();
                    let raw = v.hits.iter().find(|(_, h)| *h == Hit::Tab(1)).unwrap().0;
                    let wrap = v.hits.iter().find(|(_, h)| *h == Hit::Wrap).unwrap().0;
                    assert_eq!(v.hits.len(), 3, "Raw Text, Metadata and Wrap");
                    assert_eq!(wrap.right(), 64);
                    let b = terminal.backend().buffer();
                    let y = height / 2;
                    let locate = |rect: Rect, initial: &str| (rect.x..rect.right()).find(|&x| b[(x, y)].symbol() == initial).unwrap();
                    let raw_ink = &b[(locate(raw, "R"), y)];
                    let start = locate(wrap, "W");
                    let gradient = view::standard_hover_line("Wrap on", scene.elapsed_ms);
                    for (i, span) in gradient.spans.iter().enumerate() {
                        let ink = &b[(start + i as u16, y)];
                        assert_eq!(ink.bg, raw_ink.bg);
                        assert_eq!(ink.fg, if hovered { span.style.fg.unwrap() } else { raw_ink.fg });
                    }
                    if graphics && height == 3 {
                        let button = |x| scene.buttons.iter().find(|button| button.rect.x == x).unwrap();
                        assert_eq!(button(wrap.x).background, button(raw.x).background);
                        assert_eq!(button(wrap.x).border, button(raw.x).border);
                    }
                }
            }
        }
        let mut c = Clipboard::Memory(String::new());
        v.focus = 1;
        v.focused_tab = 2; // Every document tab is its own stop. Wrap follows Metadata.
        v.key(KeyEvent::from(KeyCode::Tab), &mut c);
        assert_eq!(v.focus, 14);
        v.key(KeyEvent::from(KeyCode::BackTab), &mut c);
        assert_eq!(v.focus, 1);
    }

    #[test]
    fn presentation_and_action_hover_do_not_activate_or_move_focus() {
        let mut v = Inspector::new(Owner::Managed(Uuid::nil(), Uuid::nil()), "Owner".into());
        let mut clipboard = Clipboard::Memory(String::new());
        let mut terminal = Terminal::new(TestBackend::new(64, 8)).unwrap();
        let mut scene = Scene::default();
        let mut render = |v: &mut Inspector, expected: Option<(&str, Rect)>| {
            v.hits.clear();
            terminal.draw(|f| {
                v.tabs(f, &mut scene, Rect::new(0, 0, 64, 3));
                v.draw_action(f, &mut scene, Rect::new(0, 4, 16, 3), InspectorAction::CopyRaw, "Copy Raw");
            }).unwrap();
            if let Some((label, rect)) = expected {
                let y = rect.y + rect.height / 2;
                let buffer = terminal.backend().buffer();
                let start = (rect.x..rect.right()).find(|&x| label.starts_with(buffer[(x, y)].symbol())).unwrap();
                let colors = view::standard_hover_line(label, scene.elapsed_ms);
                for (i, span) in colors.spans.iter().enumerate() {
                    assert_eq!(buffer[(start + i as u16, y)].fg, span.style.fg.unwrap());
                }
            }
        };
        let mouse = |kind, x, y| MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE };
        render(&mut v, None);
        let raw = v.hits.iter().find(|(_, h)| *h == Hit::Tab(1)).unwrap().0;
        let copy = v.hits.iter().find(|(_, h)| *h == Hit::Action(InspectorAction::CopyRaw)).unwrap().0;
        for (label, rect) in [("Raw Text", raw), ("Copy Raw", copy)] {
            v.mouse(mouse(MouseEventKind::Moved, rect.x, rect.y), &mut clipboard);
            assert!(v.animation_active());
            render(&mut v, Some((label, rect)));
            assert_eq!((v.focus, v.tab), (0, 1));
        }
        v.mouse(mouse(MouseEventKind::Moved, raw.right(), raw.y), &mut clipboard);
        assert!(v.animation_active());
        v.mouse(mouse(MouseEventKind::Down(MouseButton::Left), raw.right(), raw.y), &mut clipboard);
        assert_eq!((v.focus, v.focused_tab, v.tab), (1, 2, 2), "the shared seam belongs to Metadata");
        v.mouse(mouse(MouseEventKind::Down(MouseButton::Left), raw.x, raw.y), &mut clipboard);
        assert_eq!((v.focus, v.focused_tab, v.tab), (1, 1, 1));
        v.key(KeyEvent::from(KeyCode::Right), &mut clipboard);
        assert_eq!((v.focused_tab, v.tab), (2, 1));
        v.key(KeyEvent::from(KeyCode::Enter), &mut clipboard);
        assert_eq!(v.tab, 2);
        v.mouse(mouse(MouseEventKind::Down(MouseButton::Left), copy.x, copy.y), &mut clipboard);
        assert_eq!((v.focus, v.pressed_action), (5, Some(InspectorAction::CopyRaw)));
        v.clear_button_press();
        assert_eq!(v.pressed_action, None);
    }
}
