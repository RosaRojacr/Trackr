use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(in super::super) enum Command { Browse, New, NewSubcategory, Edit, Delete, Move, Write }

pub(super) struct Document {
    pub id: Uuid,
    pub revision: i64,
    pub grouping_changed: bool,
    pub source: Option<DraftSource>,
    pub categories: Vec<DraftCategory>,
    pub entries: Vec<DraftEntry>,
    // Only public inline editors are parked. Category edits can change the row
    // order, but never the entry IDs, and replacing the document drops them all.
    pub(super) parked: std::collections::HashMap<Uuid, Editor>,
    visible: Vec<bool>,
}
impl From<ContextDraft> for Document {
    fn from(d: ContextDraft) -> Self {
        Self::new(d.id, d.revision, Some(d.source), d.categories, d.entries)
    }
}
impl Document {
    fn new(id: Uuid, revision: i64, source: Option<DraftSource>, categories: Vec<DraftCategory>, entries: Vec<DraftEntry>) -> Self {
        let mut doc = Self { id, revision, source, categories, entries, grouping_changed: false,
            parked: Default::default(), visible: Vec::new() };
        doc.refresh_visibility();
        doc
    }

    pub(super) fn refresh_visibility(&mut self) {
        // Definitions remain intact for Move. Both tree and Find use this projection,
        // including while chronological view has no category rows at all.
        self.visible.clear();
        self.visible.resize(self.categories.len(), false);
        for (i, category) in self.categories.iter().enumerate() {
            if self.visible[i] || (!user_created_category(&category.id)
                && !self.entries.iter().any(|e| e.category_id == category.id)) { continue; }
            let mut index = i;
            while !self.visible[index] {
                self.visible[index] = true;
                let Some(parent) = self.categories[index].parent_id.as_deref()
                    .and_then(|id| self.categories.iter().position(|c| c.id == id)) else { break };
                index = parent;
            }
        }
    }

    pub(super) fn depth(&self, category: &DraftCategory) -> usize {
        let mut depth = 0;
        let mut parent = category.parent_id.as_deref();
        while let Some(id) = parent {
            let Some(c) = self.categories.iter().find(|c| c.id == id) else { break };
            depth += 1;
            if depth >= self.categories.len() { break; }
            parent = c.parent_id.as_deref();
        }
        depth
    }

    fn append_tree(&self, rows: &mut Vec<RowKey>, parent: Option<&str>) {
        for (i, c) in self.categories.iter().enumerate().filter(|(i, c)| self.visible[*i] && c.parent_id.as_deref() == parent) {
            rows.push(RowKey::Category(i));
            rows.extend(self.entries.iter().enumerate().filter(|(_, e)| e.category_id == c.id).map(|(i, _)| RowKey::Entry(i)));
            self.append_tree(rows, Some(&c.id));
        }
    }
}
const IDS: [&str; GROUPS.len()] = ["system", "instructions", "skills", "builtin", "custom", "user", "assistant", "reasoning", "tool_calls", "tool_results", "reserve", "free", "tool_definitions", "system_context"];

pub(in super::super) fn source_category_id(group: usize) -> Option<&'static str> {
    IDS.get(group).copied()
}

pub(in super::super) fn user_created_category(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| !uuid.is_nil())
}

impl Working {
    pub(super) fn is_snapshot(&self) -> bool { self.doc.as_ref().is_some_and(|d| d.source.is_none()) }

    pub(in super::super) fn has_unsaved(&self) -> bool {
        self.doc.as_ref().is_some_and(|d| d.source.is_none() && (!d.parked.is_empty() || self.dirty()))
    }

    pub(in super::super) fn can_save_all(&self) -> bool { self.has_unsaved() }
    pub(in super::super) fn can_discard_all(&self) -> bool { self.has_unsaved() }

    pub(in super::super) fn save_all(&mut self) {
        if !self.can_save_all() { return; }
        // Validate the entire projected copy before moving any parked buffers
        // into saved Markdown. Existing task text can contain control bytes.
        let active = self.editor.as_ref().filter(|_| self.dirty());
        let doc = self.doc.as_mut().unwrap();
        let message = if self.active { &mut self.message } else { self.root_notice.get_or_insert_default() };
        let mut remaining = MAX_MARKDOWN_BYTES;
        for entry in &doc.entries {
            let bytes = if let Some(edit) = active.filter(|e| e.entry == entry.id).or_else(|| doc.parked.get(&entry.id)) {
                if let Err(error) = Editor::validate_text(&edit.input.text) {
                    *message = error.into();
                    return;
                }
                if edit.input.text.len() > MAX_ENTRY_BYTES {
                    *message = "Draft Markdown must be at most 16 KiB per entry.".into();
                    return;
                }
                edit.input.text.len()
            } else { entry.markdown.as_ref().map_or(0, String::len) };
            if bytes > remaining {
                *message = "This draft is full. Shorten this entry or another one.".into();
                return;
            }
            remaining -= bytes;
        }
        for entry in &mut doc.entries {
            if let Some(edit) = doc.parked.remove(&entry.id) {
                entry.markdown = Some(edit.input.text);
            } else if let Some(edit) = active.filter(|e| e.entry == entry.id) {
                entry.markdown.get_or_insert_default().clone_from(&edit.input.text);
            }
        }
        doc.revision += 1;
        *message = "Saved in this window only. The original is unchanged.".into();
    }

    pub(in super::super) fn discard_all(&mut self) {
        if !self.can_discard_all() { return; }
        let doc = self.doc.as_mut().unwrap();
        doc.parked.clear();
        doc.revision += 1;
        self.message.clear();
        if self.dirty() { self.discard(); }
    }

    pub(in super::super) fn resume_snapshot(&mut self, index: usize, tab: usize) {
        if self.active { return; }
        let Some(doc) = &self.doc else { return };
        let Some(entry) = doc.entries.get(index) else { return };
        if !doc.parked.contains_key(&entry.id) { return; }
        let Some(row) = self.rows.iter().position(|r| *r == RowKey::Entry(index)) else { return };
        self.inline = true;
        self.active = true;
        self.mode = tab;
        self.message.clear();
        self.select(row);
        // Selecting in the tree enables the individual actions, not typing.
        self.blur();
    }

    pub(in super::super) fn request_close(&mut self) {
        if !self.active {
            self.active = true;
            self.original_under_dialog = true;
        }
        self.act(Action::Close);
    }
    pub(in super::super) fn visible_draft_category(&self, group: usize) -> bool {
        self.doc.as_ref().and_then(|d| d.visible.get(group)).copied().unwrap_or(false)
    }

    fn menu_category(&self, row: usize) -> Option<(&str, bool)> {
        if !self.active || self.inline || self.modal() { return None; }
        let RowKey::Category(i) = self.rows.get(row)? else { return None };
        let c = self.doc.as_ref()?.categories.get(*i)?;
        Some((&c.id, c.parent_id.is_some()))
    }
    pub(in super::super) fn focused_category(&self) -> Option<(&str, bool, Rect)> {
        if self.focus != 0 { return None; }
        let row = self.row_cursor();
        let (id, child) = self.menu_category(row)?;
        let (rect, _) = self.hits.iter().find(|(_, a)| *a == Action::Select(row))?;
        Some((id, child, *rect))
    }
    pub(in super::super) fn category_at(&self, x: u16, y: u16) -> Option<(&str, bool)> {
        let (_, action) = self.hits.iter().rev().find(|(r, _)| view::contains(*r, x, y))?;
        let Action::Select(row) = action else { return None };
        self.menu_category(*row)
    }
    pub(in super::super) fn category_command(&mut self, cmd: Command, id: &str) {
        if let Some(row) = self.rows.iter().position(|key| matches!(key, RowKey::Category(i)
            if self.doc.as_ref().is_some_and(|d| d.categories[*i].id == id))) {
            if self.dirty() {
                self.menu_target = Some(id.into());
                self.confirm_discard(Action::CategoryCommand(cmd));
                return;
            }
            self.select(row);
            self.act(match cmd {
                Command::NewSubcategory => Action::NewSubcategory,
                Command::Delete => Action::Delete,
                Command::Edit => Action::Edit,
                _ => return,
            });
        }
    }

    pub(in super::super) fn snapshot_layout(&self) -> Option<(&[DraftCategory], &[DraftEntry])> {
        let doc = self.doc.as_ref().filter(|d| d.source.is_none() && d.grouping_changed)?;
        Some((&doc.categories, &doc.entries))
    }

    pub(in super::super) fn launch(&mut self, command: Command, category_id: Option<&str>, entry: Option<usize>, public: Option<&[Entry]>, mode: usize) {
        if category_id.is_none() && !matches!(command, Command::Browse | Command::New) { return; }
        // Never seed a working document from a private file, even if a caller
        // mistakenly passes the live tree. Filtering would also misalign entry indices.
        if public.is_some_and(|rows| rows.iter().any(|e| e.local_source().is_some())) {
            self.root_notice = Some("Private sources are read-only. You can’t add them to a task’s working copy.".into());
            return;
        }
        if public.is_none() && matches!(command, Command::Write | Command::Move) {
            self.root_notice = Some("Select a public snapshot entry. Press F4 to open a working copy if you have access.".into());
            return;
        }
        // Only the explicit public read path supplies entries. A refused private grant must never fall back.
        if self.inline() && !self.leave_inline() { return; }
        self.hits.clear();
        self.chronological = false;
        self.inline = command == Command::Write;
        self.original_under_dialog = matches!(command, Command::New | Command::NewSubcategory | Command::Edit | Command::Delete | Command::Move);
        self.message.clear();
        self.mode = mode;
        if let Some(entries) = public {
            if !self.is_snapshot() {
                let mut categories: Vec<_> = GROUPS[..DRAFT_GROUPS].iter().enumerate().map(|(g, &(symbol,name))| {
                    let Color::Rgb(r,gc,b) = group_ink(g) else { unreachable!() };
                    DraftCategory { id: IDS[g].into(), parent_id: None, presentation: DraftPresentation { name: name.into(), symbol: symbol.into(), color: format!("#{r:02x}{gc:02x}{b:02x}") } }
                }).collect();
                categories.push(DraftCategory {id: UNCATEGORIZED.into(), parent_id: None, presentation: DraftPresentation {name:"Uncategorized".into(), symbol:"◇".into(), color:"#a6adc8".into()}});
                let entries = entries.iter().map(|e| DraftEntry {id: Uuid::new_v4(), category_id: IDS[e.group].into(), source_category_id: IDS[e.group].into(), source_timestamp_ms:e.timestamp_ms, source_label:e.label.to_string(), markdown: (e.available && !e.truncated).then(|| e.text.clone()) }).collect();
                self.doc = Some(Document::new(Uuid::new_v4(), 1, None, categories, entries));
            }
            self.rebuild_rows();
            self.active = true;
            self.run_command(command, category_id, entry);
            if command == Command::Write && !self.inline() { self.original_under_dialog = true; }
        } else {
            if self.is_snapshot() { self.clear_document(String::new(), false); }
            self.command = (command != Command::Browse).then(|| (command, category_id.map(str::to_owned)));
            self.open();
            if self.pending.is_none() { self.command = None; }
        }
        self.finish_root_action();
    }

    pub(super) fn rebuild_rows(&mut self) {
        let d = self.doc.as_ref().unwrap();
        self.focused_row = None;
        self.rows.clear();
        self.hits.clear();
        if matches!(self.after, Some(SelectAfter::Category(_))) { self.chronological = false; }
        if self.chronological {
            self.rows.extend((0..d.entries.len()).map(RowKey::Entry));
            self.rows.sort_unstable_by_key(|row| match *row {
                RowKey::Entry(i) => (d.entries[i].source_timestamp_ms.unwrap_or(u64::MAX), i),
                RowKey::Category(_) => unreachable!(),
            });
        } else {
            d.append_tree(&mut self.rows, None);
        }
        self.row = self.after.take().and_then(|key| self.rows.iter().position(|r| match (r,&key) {
            (RowKey::Category(i),SelectAfter::Category(id)) => d.categories[*i].id == *id,
            (RowKey::Entry(i),SelectAfter::Entry(id)) => d.entries[*i].id == *id,
            _ => false,
        })).unwrap_or(0);
        self.reveal_row(self.row);
    }

    pub(super) fn run_private_command(&mut self) {
        if let Some((cmd, id)) = self.command.take() { self.run_command(cmd, id.as_deref(), None); }
    }

    fn run_command(&mut self, cmd: Command, category_id: Option<&str>, entry: Option<usize>) {
        let d = self.doc.as_ref().unwrap();
        if cmd == Command::New { self.act(Action::New); return; }
        let Some(category_id) = category_id else { return };
        let entry = match cmd {
            Command::Move => entry,
            Command::Write => entry.or_else(|| {
                let mut matching = d.entries.iter().enumerate().filter(|(_, e)| e.category_id == category_id && e.markdown.is_some());
                if self.is_snapshot() && let Some((i, _)) = matching.clone().find(|(_, e)| e.source_label == "Task request") { return Some(i); }
                let (i, _) = matching.next()?;
                matching.next().is_none().then_some(i)
            }).filter(|&i| d.entries.get(i).is_some_and(|e| e.markdown.is_some())),
            _ => None,
        };
        let target = entry.map(RowKey::Entry).or_else(|| d.categories.iter().position(|c| c.id == category_id).map(RowKey::Category));
        let row = self.rows.iter().position(|r| Some(*r)==target);
        self.focus = 0;
        if let Some(row) = row {
            if self.original_under_dialog { self.row = row; } else { self.select(row); }
        }
        match cmd {
            Command::NewSubcategory if row.is_some() => self.act(Action::NewSubcategory),
            Command::Edit if row.is_some() => self.act(Action::Edit),
            Command::Delete if row.is_some() && self.enabled(Action::Delete) => self.act(Action::Delete),
            Command::Delete if category_id == UNCATEGORIZED => self.message = "Uncategorized cannot be deleted.".into(),
            Command::Move if entry.is_some() && row.is_some() => self.act(Action::Move),
            Command::Move => self.message = "Select one snapshot entry to move.".into(),
            Command::Write if entry.is_some() && row.is_some() => self.act(Action::Editor),
            Command::Write => {
                self.editor = None;
                self.message = "Select one available snapshot entry to edit.".into();
            }
            Command::NewSubcategory | Command::Edit | Command::Delete => self.message="This category does not exist in the working copy.".into(),
            _ => {}
        }
    }
}
