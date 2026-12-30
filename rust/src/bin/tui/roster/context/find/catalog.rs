//! The public task list has no revision counter. Keep only its disclosed projection
//! while Find is open; compare borrowed fields on repaint, and serialize a typed
//! checklist only when its native revision changes. Never hydrate another reader.
use super::*;
use std::collections::HashSet;

struct PublicEntry {
    group: usize,
    tool: Option<&'static str>,
    label: &'static str,
    text: String,
}

pub(in super::super) struct Public {
    id: Uuid,
    id_text: [u8; uuid::fmt::Hyphenated::LENGTH],
    native_title: Option<String>,
    todo: Option<(String, String)>,
    entries: Vec<PublicEntry>,
}

impl Public {
    pub(in super::super) fn new(t: &Task) -> Self {
        let mut entries = Vec::new();
        search_source::visit_public_task(t, |group, tool, label, text| {
            entries.push(PublicEntry { group, tool, label, text: text.into() });
        });
        let mut id_text = [0; uuid::fmt::Hyphenated::LENGTH];
        t.id.hyphenated().encode_lower(&mut id_text);
        Self { id: t.id, id_text, native_title: t.native_source.as_ref().map(|_| t.title.clone()),
            todo: t.native_source.as_ref().and_then(|s| s.todo.as_ref()).map(|d|
                (d.generation_id.clone(), d.source_entry_id.clone())), entries }
    }
    pub(in super::super) fn title(&self) -> &str {
        self.native_title.as_deref().or_else(|| self.entries.first()
            .filter(|e| e.label == "Task title").map(|e| e.text.as_str())).unwrap_or("")
    }
    pub(in super::super) fn body(&self, group: usize) -> Option<&str> {
        self.entries.iter().find(|e| e.group == group).map(|e| e.text.as_str())
    }
    pub(in super::super) fn unchanged(&self, t: &Task) -> bool {
        let field = |label| self.entries.iter().find(|e| e.label == label).map(|e| e.text.as_str());
        self.id == t.id && self.title() == t.title && self.native_title.is_some() == t.native_source.is_some()
            && field("Task request") == t.description.as_deref().filter(|s| !s.is_empty())
            && field("Task result") == t.execution_output.as_deref().filter(|s| !s.is_empty())
            && self.todo.as_ref().map(|(g, e)| (g, e)) == t.native_source.as_ref()
                .and_then(|s| s.todo.as_ref()).map(|d| (&d.generation_id, &d.source_entry_id))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Part { Tool, Label, Text }
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Category(usize), Standard(usize), Current(usize, Part), Public(usize, usize, Part),
    TaskTitle(usize), TaskId(usize),
    DraftCategory(usize), Draft(usize, Part),
}

impl Source {
    pub(super) fn identity(self, view: &Inspector, tasks: &[Public]) -> (Option<Uuid>, Self) {
        match self {
            Self::Public(t,i,part) => (Some(tasks[t].id), Self::Public(0,i,part)),
            Self::TaskTitle(t) => (Some(tasks[t].id), Self::TaskTitle(0)),
            Self::TaskId(t) => (Some(tasks[t].id), Self::TaskId(0)),
            _ => (view.task_id, self),
        }
    }
    pub(super) fn text<'a>(self, view: &'a Inspector, tasks: &'a [Public]) -> &'a str {
        match self {
            Self::Category(g) => view.grouping.label(g), Self::Standard(g) => GROUPS[g].1,
            Self::TaskTitle(t) => tasks[t].title(),
            Self::TaskId(t) => std::str::from_utf8(&tasks[t].id_text).expect("UUID formatter emits ASCII"),
            Self::Current(i, part) => {
                let e = &view.entries[i];
                match part { Part::Tool => &view.tools[e.tool.unwrap()], Part::Label => &e.label,
                    Part::Text => view.reader_text(i) }
            }
            Self::Public(t,i,part) => {
                let e = &tasks[t].entries[i];
                match part { Part::Tool => e.tool.unwrap(), Part::Label => e.label, Part::Text => &e.text }
            }
            Self::DraftCategory(g) => &view.working.find_draft().unwrap().0[g].presentation.name,
            Self::Draft(i, part) => {
                let e = &view.working.find_draft().unwrap().1[i];
                match part { Part::Label => &e.source_label, Part::Text => view.working.find_draft_text(e).unwrap_or(""),
                    Part::Tool => unreachable!() }
            }
        }
    }
    pub(super) fn breadcrumb(self, view: &Inspector, tasks: &[Public]) -> String {
        let mut path = String::new();
        let mut task = view.task.as_str();
        let draft_path = |mut g: usize, path: &mut String| {
            let cats = view.working.find_draft().unwrap().0;
            let mut chain = vec![g];
            while let Some(parent) = cats[g].parent_id.as_deref().and_then(|id| cats.iter().position(|c| c.id == id)) {
                g = parent; chain.push(g);
            }
            path.push_str("Working copy");
            for g in chain.into_iter().rev() { path.push_str(" / "); path.push_str(&cats[g].presentation.name); }
        };
        match self {
            Self::Category(g) => view.grouping.path(g, &mut path),
            Self::Standard(g) => return format!("{} / {}", view.agent, GROUPS[g].1),
            Self::TaskTitle(t) => return format!("{} / Task title", tasks[t].title()),
            Self::TaskId(t) => return format!("{} / Task ID", tasks[t].title()),
            Self::Current(i, part) => {
                let e = &view.entries[i]; view.grouping.path(e.group, &mut path);
                if let Some(t) = e.tool { path.push_str(" / "); path.push_str(&view.tools[t]); }
                if !matches!(part, Part::Tool) { path.push_str(" / "); path.push_str(&e.label); }
            }
            Self::Public(t, i, part) => {
                let e = &tasks[t].entries[i]; task = tasks[t].title(); path.push_str(GROUPS[e.group].1);
                if let Some(tool) = e.tool { path.push_str(" / "); path.push_str(tool); }
                if !matches!(part, Part::Tool) { path.push_str(" / "); path.push_str(e.label); }
            }
            Self::DraftCategory(g) => draft_path(g, &mut path),
            Self::Draft(i, _) => {
                let (cats, entries) = view.working.find_draft().unwrap(); let e = &entries[i];
                if let Some(g) = cats.iter().position(|c| c.id == e.category_id) { draft_path(g, &mut path); }
                path.push_str(" / "); path.push_str(&e.source_label);
            }
        }
        if view.page == Page::Live { format!("{} / {path}", view.agent) }
        else if view.runtime.basis.is_some() { format!("Authorized task: {task} / {path}") }
        else { format!("{task} / {path}") }
    }
}

pub(super) fn visit(view: &Inspector, tasks: &[Public], mut field: impl FnMut(Source)) {
    if view.task_id.is_none() && view.runtime.owner_epoch.is_none() { return; }
    let mut standard = [false; GROUPS.len()];
    let private = view.runtime.basis.is_some();
    let draft = view.working.find_draft();
    let snapshot_page = draft.is_some() && view.working.has_snapshot();
    if view.runtime.basis != Some("Unavailable") {
        if !snapshot_page {
            for (g, _) in view.category_rows.iter().enumerate().filter(|(_,row)| row.visible) {
                field(Source::Category(g));
                if let Some(i) = GROUPS.iter().position(|&(_,name)| name == view.grouping.label(g)) { standard[i] = true; }
            }
        }
        if private || view.working.has_snapshot() {
            let mut tools = HashSet::new();
            for (i,e) in view.entries.iter().enumerate().filter(|(_,e)| e.available && e.local_source().is_none()) {
                if e.tool.is_some_and(|t| tools.insert((e.group,t))) { field(Source::Current(i, Part::Tool)); }
                if !snapshot_page { field(Source::Current(i, Part::Label)); field(Source::Current(i, Part::Text)); }
            }
        }
    }
    if let Some((cats, entries)) = draft {
        for (g, c) in cats.iter().enumerate().filter(|(g,_)| view.working.visible_draft_category(*g)) {
            field(Source::DraftCategory(g));
            if let Some(i) = GROUPS.iter().position(|&(_,name)| name == c.presentation.name) { standard[i] = true; }
        }
        for (i,e) in entries.iter().enumerate() {
            field(Source::Draft(i, Part::Label));
            if view.working.find_draft_text(e).is_some() { field(Source::Draft(i, Part::Text)); }
        }
    }
    for (t,task) in tasks.iter().enumerate() {
        field(Source::TaskId(t));
        if task.native_title.is_some() { field(Source::TaskTitle(t)); }
        // The working snapshot replaces the selected task's searchable entries,
        // not its public task metadata.
        if view.working.has_snapshot() && Some(task.id) == view.task_id { continue; }
        // The public projection currently has at most one tool branch (typed todo).
        for (i,e) in task.entries.iter().enumerate() {
            // Sibling tasks supply only their own evidenced standard categories.
            if Some(task.id) != view.task_id && !standard[e.group] {
                field(Source::Standard(e.group));
                standard[e.group] = true;
            }
            if e.tool.is_some() && !task.entries[..i].iter().any(|p| p.group == e.group && p.tool == e.tool) {
                field(Source::Public(t,i,Part::Tool));
            }
            field(Source::Public(t,i,Part::Label)); field(Source::Public(t,i,Part::Text));
        }
    }
}
