//! A scoped, as-of read. The worker receives a selection, never an OMP session path.
use super::*;
use herdr_trackr::{context_client::PrivateGrant, inspection::{ContextBasis, ContextCategory, ContextEntry, ContextReport, ContextWindow}, types::ExecutionState};
use std::{path::PathBuf, sync::mpsc::{self, Receiver, TryRecvError}, time::{Duration, Instant}};

#[derive(Default)]
pub(super) struct Sample {
    pending: Option<Receiver<Option<ContextReport>>>,
    pub(super) state: Option<ExecutionState>,
    refresh_at: Option<Instant>,
    pub(super) basis: Option<&'static str>,
    pub(super) sampled_at_ms: Option<u64>,
    pub(super) session_id: Option<String>,
    pub(super) attempt: Option<Uuid>,
    pub(super) estimates: [Option<u64>; GROUPS.len()],
    pub(super) live_categories: [bool; GROUPS.len()],
    pub(super) owner_epoch: Option<Uuid>,
}

pub(super) fn group(id: &str) -> Option<usize> {
    (0..GROUPS.len()).find(|&g| working::source_category_id(g) == Some(id))
}

impl Sample {
    pub(super) fn due(&self) -> bool {
        self.pending.is_some() || self.refresh_at.is_some_and(|at| Instant::now() >= at)
    }

    pub(super) fn request_refresh(&mut self) {
        if self.pending.is_none() { self.refresh_at = Some(Instant::now()); }
    }
}

impl Inspector {
    pub(super) fn load_authorized(&mut self, task: Option<&Task>, (origin, file): &(String, PathBuf)) {
        let id = task.map(|t| t.id);
        let state = task.map(|t| t.execution_state);
        if self.loaded && self.task_id == id && self.runtime.state == state {
            if let Some(rx) = &self.runtime.pending {
                let reply = match rx.try_recv() {
                    Ok(reply) => reply,
                    Err(TryRecvError::Empty) => return,
                    Err(TryRecvError::Disconnected) => None,
                };
                self.runtime.pending = None;
                if let Some(report) = reply.filter(|report| task.is_some_and(|task| {
                    report.project_id == task.project_id && report.task_id == task.id
                        && Owner::task_owner(task).as_ref() == Some(&report.owner)
                        && task.native_source.as_ref().is_none_or(|source|
                            report.session_id.as_deref() == Some(source.session_id.as_str()))
                        && (report.attempt != self.runtime.attempt || self.runtime.session_id.is_none()
                            || report.session_id == self.runtime.session_id
                            || (report.basis == ContextBasis::Unavailable && report.session_id.is_none()))
                })) {
                    // A busy owner can return a scoped, unavailable live sample.
                    // Never poll a refused grant, an unbound task, or an archived snapshot.
                    let active = report.basis == ContextBasis::ActiveRuntime ||
                        (report.basis == ContextBasis::Unavailable && report.session_id.is_some() && state == Some(ExecutionState::Running));
                    self.runtime.refresh_at = active.then(|| Instant::now() + Duration::from_secs(5));
                    self.show_sample(report);
                } else {
                    self.reset_sample();
                    self.loaded = true;
                    self.task_id = id;
                    self.runtime.state = state;
                    self.runtime.basis = Some("Unavailable");
                    if let Some(task) = task { self.task.clone_from(&task.title); }
                    self.rebuild();
                    self.notice = "Context unavailable: no valid grant for this selection. F2: read again.".into();
                }
                return;
            }
            if !self.runtime.refresh_at.is_some_and(|at| Instant::now() >= at) { return; }
            self.runtime.refresh_at = None;
        } else {
            // Drop the receiver and displayed bytes together when scope changes.
            self.reset_sample();
            self.loaded = true;
            self.task_id = id;
            self.runtime.state = state;
            self.runtime.basis = Some("Unavailable");
            self.rebuild();
        }
        let Some(task) = task else { return; };
        self.task.clone_from(&task.title);
        let Some(owner) = Owner::task_owner(task) else { return; };
        let (project, task_id) = (task.project_id, task.id);
        let (path, origin) = (file.clone(), origin.clone());
        let (tx, rx) = mpsc::sync_channel(1);
        self.runtime.pending = Some(rx);
        if self.runtime.sampled_at_ms.is_none() { self.notice = "Requesting an authorized context sample…".into(); }
        std::thread::spawn(move || {
            let reply = PrivateGrant::load(&path).and_then(|grant| grant.read_blocking(&origin, project, task_id, &owner));
            let _ = tx.send(reply.ok());
        });
    }

    fn show_sample(&mut self, report: ContextReport) {
        self.working.observe_attempt(report.attempt);
        if self.runtime.attempt.is_some() && self.runtime.attempt != report.attempt {
            self.rows.clear();
            self.entries.clear();
            self.tools.clear();
            self.collapsed_tools.clear();
            self.focus_row = None;
            self.expanded.fill(false);
            self.find = None;
            self.category_menu = None;
        }
        self.runtime.session_id = report.session_id;
        self.runtime.sampled_at_ms = report.sampled_at_ms;
        self.runtime.attempt = report.attempt;
        self.runtime.basis = Some(match report.basis {
            ContextBasis::ActiveRuntime => "OMP runtime sample",
            ContextBasis::TaskSnapshot => "Selected task snapshot",
            ContextBasis::Unavailable => "Unavailable",
        });
        self.notice = report.reason.unwrap_or_else(|| format!("{} (as of {} ms UTC)", self.runtime.basis.unwrap(), report.sampled_at_ms.map_or_else(|| "unknown".into(), |n| n.to_string())));
        if report.basis == ContextBasis::Unavailable {
            self.replace_contents(None, vec![], vec![]);
            return;
        }
        self.replace_contents(report.window, report.categories, report.entries);
    }

    pub(super) fn replace_contents(&mut self, window: Option<ContextWindow>, categories: Vec<ContextCategory>, entries: Vec<ContextEntry>) {
        if let Some(find) = &mut self.find { find.invalidate(); }
        let old_entries = std::mem::take(&mut self.entries);
        let old_tools = std::mem::take(&mut self.tools);
        let previous = self.rows.get(self.row).copied();
        let scroll = self.scroll;
        self.rows.clear();
        self.runtime.estimates.fill(None);
        self.runtime.live_categories.fill(false);
        self.document = viewer::Document::default();
        self.paper = Default::default();
        self.usage.reported = window;
        for category in categories {
            if let Some(index) = group(&category.id) {
                self.runtime.estimates[index] = category.estimate;
                self.runtime.live_categories[index] = self.runtime.owner_epoch.is_some();
            }
        }
        for entry in entries {
            let Some(group) = group(&entry.category) else { continue; };
            // Definitions are already named leaves. Only events need a parent for the tool they called.
            let tool = entry.tool.filter(|_| matches!(entry.category.as_str(), "tool_calls" | "tool_results"))
                .map(|name| self.tools.iter().position(|s| *s == name).unwrap_or_else(|| {
                    self.tools.push(name); self.tools.len() - 1
                }));
            if old_entries.is_empty() && (self.runtime.owner_epoch.is_none() || self.entries.is_empty()) {
                self.expanded[group] = true;
            }
            self.entries.push(Entry {
                group, label: entry.label.into(), tool, available: entry.raw.is_some(), text: entry.raw.unwrap_or_default(),
                formatted: matches!(group, 5 | 6).then_some(Presentation::Message),
                estimate: entry.estimate.and_then(|n| n.try_into().ok()), timestamp_ms: entry.timestamp_ms, truncated: entry.truncated,
            });
        }
        self.captured = composition::CapturedText::from_entries(&self.entries);
        if old_tools != self.tools { self.collapsed_tools.clear(); }
        self.chronological &= !self.entries.is_empty();
        let target = match previous {
            Some(Node::Category(g)) if !old_entries.is_empty() => Node::Category(g),
            Some(Node::Tool(g, n)) if old_tools == self.tools => Node::Tool(g,n),
            Some(Node::Entry(n)) if let Some(old) = old_entries.get(n) => self.entries.iter().position(|e|
                e.group == old.group && e.timestamp_ms == old.timestamp_ms && e.label == old.label && e.text == old.text
                && e.tool.and_then(|i| self.tools.get(i)) == old.tool.and_then(|i| old_tools.get(i)))
                .map_or(Node::Category(old.group), Node::Entry),
            _ => Node::Entry(0),
        };
        self.rebuild();
        self.row = self.rows.iter().position(|n| *n == target).unwrap_or(0);
        if self.rows.get(self.row) == Some(&target) && previous.is_some() && !old_entries.is_empty()
            && !(matches!(previous, Some(Node::Entry(_))) && !matches!(target, Node::Entry(_))) {
            self.scroll = scroll;
        } else {
            self.scroll = 0;
            self.horizontal = 0;
        }
        self.reveal_tree_selection();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use herdr_trackr::inspection::{ContextEntry, ContextOwner};

    #[test]
    fn new_confirmed_managed_attempt_replaces_only_the_private_scope() {
        let id = Uuid::from_u128(1);
        let old = Uuid::from_u128(2);
        let next = Uuid::from_u128(3);
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": id, "project_id": id, "agent_id": id, "title": "Retried task",
            "task_kind": "standard", "status": "doing", "execution_state": "running"
        })).unwrap();
        let mut view = Inspector::new(Owner::Managed(id, id), "Reader".into());
        let dir = tempfile::tempdir().unwrap();
        let reader = ("http://127.0.0.1:1".into(), dir.path().join("absent"));
        view.loaded = true;
        view.task_id = Some(id);
        view.runtime.state = Some(ExecutionState::Running);
        view.working.bind(Some(&task), &reader);
        let report = |attempt, text: &str| ContextReport {
            basis: ContextBasis::ActiveRuntime, reason: None, project_id: id, task_id: id,
            owner: ContextOwner::Managed { agent_id: id }, session_id: Some("same-session".into()),
            attempt: Some(attempt), sampled_at_ms: Some(1), window: None, categories: vec![],
            entries: vec![ContextEntry {
                category: "user".into(), label: "Task request".into(), raw: Some(text.into()),
                timestamp_ms: None, estimate: None, tool: None, truncated: false,
            }],
        };
        view.show_sample(report(old, "stale bytes"));
        assert_eq!(view.copy_text(false), "stale bytes");
        view.find = Some(find::Find::default());
        view.open_work(working::Command::Browse);
        assert!(view.working.active);
        let (tx, rx) = mpsc::channel();
        tx.send(Some(report(next, "fresh bytes"))).unwrap();
        view.runtime.pending = Some(rx);
        view.load(std::slice::from_ref(&task), Some(&reader));
        assert_eq!(view.copy_text(false), "fresh bytes");
        assert!(!view.working.active && view.find.is_none());
        let mut unrelated = report(next, "unrelated session bytes");
        unrelated.session_id = Some("different-session".into());
        let (tx, rx) = mpsc::channel();
        tx.send(Some(unrelated)).unwrap();
        view.runtime.pending = Some(rx);
        view.load(&[task], Some(&reader));
        assert!(view.entries.is_empty() && view.runtime.basis == Some(UNKNOWN));
    }

    #[test]
    fn resampling_replaces_compacted_entries_and_preserves_the_selected_survivor() {
        let id = Uuid::from_u128(1);
        let mut view = Inspector::new(Owner::Managed(id,id), "synthetic reader".into());
        let sample = |messages: &[(&str, u64)]| ContextReport {
            basis: ContextBasis::ActiveRuntime, reason: None, project_id: id, task_id: id,
            owner: ContextOwner::Managed { agent_id: id }, session_id: Some("synthetic".into()),
            attempt: Some(id), sampled_at_ms: Some(100), window: None, categories: vec![],
            entries: messages.iter().map(|&(text, time)| ContextEntry {
                category: "user".into(), label: "Task request".into(), raw: Some(text.into()),
                timestamp_ms: Some(time), estimate: None, tool: None, truncated: false,
            }).collect(),
        };
        view.show_sample(sample(&[("removed",10),("retained",20)]));
        view.set_tree_view(true);
        view.select_tree_row(1);
        view.scroll = 4;
        view.show_sample(sample(&[("retained",20),("new",30)]));
        assert_eq!(view.copy_text(false), "retained");
        assert_eq!(view.scroll, 4);
        assert_eq!(view.entries.iter().map(|e|e.text.as_str()).collect::<Vec<_>>(), ["retained","new"]);
        view.select_tree_row(1);
        assert_eq!(view.copy_text(false), "new");
        let mut unavailable = sample(&[]);
        unavailable.basis = ContextBasis::Unavailable;
        view.show_sample(unavailable);
        assert!(view.copy_text(false).is_empty());
        assert!(view.usage.used().is_none());
    }
}
