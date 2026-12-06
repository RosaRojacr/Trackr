use super::Task;

/// Public task projection shared by the reader and owner-scoped search. A
/// caller must check the owner before visiting. Never read a session journal.
/// Borrow the large request/result strings; only typed checklist JSON needs
/// formatting. The visitor must consume its text before returning.
pub(super) fn visit_public_task(
    task: &Task,
    mut visit: impl FnMut(usize, Option<&'static str>, &'static str, &str),
) {
    let mut entry = |group, tool, label, text: &str| {
        if !text.is_empty() { visit(group, tool, label, text); }
    };
    if task.native_source.is_none() {
        entry(5, None, "Task title", &task.title);
    }
    if let Some(text) = &task.description {
        entry(5, None, "Task request", text);
    }
    if let Some(todo) = task.native_source.as_ref().and_then(|source| source.todo.as_ref()).filter(|todo| !todo.phases.is_empty()) {
        let text = serde_json::to_string_pretty(&todo.phases).expect("typed phases serialize");
        entry(9, Some("todo"), "Published checklist", &text);
    }
    if let Some(text) = &task.execution_output {
        entry(6, None, "Task result", text);
    }
}
