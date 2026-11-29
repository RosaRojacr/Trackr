//! Project-save evidence only: publication credentials and command authority never cross this boundary.
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{
    todos::{self, *},
    types::{MAX_TODO_ITEM_BYTES, MAX_TODO_ITEMS, MAX_TODO_PHASE_BYTES, MAX_TODO_PHASES},
    workflow::WorkflowError,
};

type Result<T, E = WorkflowError> = std::result::Result<T, E>;
const MAX_ROWS: usize = 200_000;
const ARCHIVED_REASON: &str =
    "Archived transition: not deliverable; imported evidence has no native source authority";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TodoArchive {
    pub bindings: Vec<TodoBinding>,
    pub lists: Vec<TodoList>,
    pub history: Vec<TodoHistoryEvent>,
    pub transitions: Vec<TodoTransition>,
}

impl TodoArchive {
    pub(crate) fn record_count(&self) -> usize {
        let mut count = self
            .bindings
            .len()
            .saturating_add(self.lists.len())
            .saturating_add(self.history.len())
            .saturating_add(self.transitions.len());
        for list in self
            .lists
            .iter()
            .chain(self.history.iter().map(|event| &event.projection))
        {
            count = count.saturating_add(list.phases.len());
            for phase in &list.phases {
                count = count.saturating_add(phase.items.len());
            }
        }
        for snapshot in self.history.iter().map(|event| &event.snapshot).chain(
            self.transitions
                .iter()
                .chain(
                    self.history
                        .iter()
                        .filter_map(|event| event.transition.as_ref()),
                )
                .filter_map(|transition| {
                    transition.receipt.as_ref().map(|receipt| &receipt.snapshot)
                }),
        ) {
            count = count.saturating_add(snapshot.phases.len());
            for phase in &snapshot.phases {
                count = count.saturating_add(phase.tasks.len());
            }
        }
        for transition in self.transitions.iter().chain(
            self.history
                .iter()
                .filter_map(|event| event.transition.as_ref()),
        ) {
            count = count.saturating_add(
                transition
                    .request
                    .operation
                    .items
                    .as_ref()
                    .map_or(0, Vec::len),
            );
            if let Some(phases) = &transition.request.operation.list {
                count = count.saturating_add(phases.len());
                for phase in phases {
                    count = count.saturating_add(phase.items.len());
                }
            }
        }
        count
    }

    pub(crate) fn task_ids(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.lists
            .iter()
            .chain(self.history.iter().map(|event| &event.projection))
            .filter_map(|list| list.task_id)
    }
}

fn invalid(message: &str) -> WorkflowError {
    WorkflowError::Validation(format!("Invalid todo archive: {message}"))
}

fn rows<T: DeserializeOwned>(db: &Connection, sql: &str, project: Uuid) -> Result<Vec<T>> {
    let mut statement = db.prepare(sql)?;
    let mut rows = statement.query([project.to_string()])?;
    let mut values = Vec::new();
    while let Some(row) = rows.next()? {
        if values.len() == MAX_ROWS {
            return Err(invalid("too many rows"));
        }
        let text: String = row.get(0)?;
        values.push(serde_json::from_str(&text)?);
    }
    Ok(values)
}

pub(crate) fn export_db(db: &Connection, project: Uuid) -> Result<TodoArchive> {
    let archive = TodoArchive {
        bindings: rows(
            db,
            "SELECT snapshot FROM todo_bindings WHERE project_id=?1 ORDER BY id",
            project,
        )?,
        lists: rows(
            db,
            "SELECT snapshot FROM todo_lists WHERE project_id=?1 ORDER BY id",
            project,
        )?,
        history: rows(
            db,
            "SELECT snapshot FROM todo_history WHERE project_id=?1 ORDER BY id",
            project,
        )?,
        transitions: rows(
            db,
            "SELECT snapshot FROM todo_transitions WHERE project_id=?1 ORDER BY operation_id",
            project,
        )?,
    };
    validate(&archive, project)?;
    Ok(archive)
}

fn positive(value: u64) -> Result<()> {
    if value == 0 || value > i64::MAX as u64 {
        return Err(invalid("invalid revision/event ID"));
    }
    Ok(())
}

fn text(value: &str, max: usize) -> Result<()> {
    if value.len() > max || value.contains('\0') {
        return Err(invalid("text exceeds limits or contains NUL"));
    }
    Ok(())
}

// Local UUID domains are distinct; an identity may recur only in snapshots of its own entity.
#[derive(Default)]
struct Domains(BTreeMap<Uuid, (&'static str, Uuid)>);
impl Domains {
    fn register(&mut self, id: Uuid, kind: &'static str, owner: Uuid) -> Result<()> {
        if id.is_nil() {
            return Err(invalid("nil local identity"));
        }
        match self.0.get(&id) {
            Some(existing) if *existing != (kind, owner) => {
                Err(invalid("UUID reused across identity domains or owners"))
            }
            Some(_) => Ok(()),
            None => {
                self.0.insert(id, (kind, owner));
                Ok(())
            }
        }
    }
}

fn validate_list(
    list: &TodoList,
    project: Uuid,
    bindings: &BTreeMap<Uuid, &TodoBinding>,
    domains: &mut Domains,
) -> Result<()> {
    let binding = bindings
        .get(&list.binding_id)
        .ok_or_else(|| invalid("dangling list binding"))?;
    if list.project_id != project
        || list.source_id != binding.source_id
        || list.source_instance_id.is_nil()
        || list.session_id.is_empty()
        || list.branch_id.is_empty()
        || list.native_revision.is_empty()
    {
        return Err(invalid("invalid list ownership or native identity"));
    }
    if list.source_sequence == 0 {
        return Err(invalid("zero source sequence"));
    }
    text(&list.session_id, 4096)?;
    text(&list.branch_id, 4096)?;
    text(&list.native_revision, 4096)?;
    if let Some(generation) = &list.generation_id {
        text(generation, 16_384)?;
    }
    domains.register(list.id, "list", project)?;
    if let Some(task) = list.task_id {
        domains.register(task, "task", project)?;
    }
    if list.task_id.is_some() && list.workflow.is_some() {
        return Err(invalid("list has both task and workflow ownership"));
    }
    if let Some(owner) = &list.workflow {
        domains.register(owner.run_id, "run", project)?;
        domains.register(owner.attempt_id, "attempt", owner.run_id)?;
        if owner.node_id.trim().is_empty() {
            return Err(invalid("invalid scoped workflow node identity"));
        }
        text(&owner.node_id, 128)?;
    }
    if list.phases.len() > MAX_TODO_PHASES {
        return Err(invalid("too many phases"));
    }
    if !list.present && !list.phases.is_empty() {
        return Err(invalid("absent native todo has phases"));
    }
    let mut content_bytes = 0usize;
    let mut phases = BTreeSet::new();
    let mut items = BTreeSet::new();
    let mut definitions = BTreeSet::new();
    for phase in &list.phases {
        domains.register(phase.id, "phase", list.id)?;
        if !phases.insert(phase.id) {
            return Err(invalid("duplicate phase identity"));
        }
        text(&phase.title, MAX_TODO_PHASE_BYTES)?;
        content_bytes = content_bytes.saturating_add(phase.title.len());
        let completed = phase
            .items
            .iter()
            .filter(|item| item.status == TodoStatus::Completed)
            .count();
        let abandoned = phase
            .items
            .iter()
            .filter(|item| item.status == TodoStatus::Abandoned)
            .count();
        if phase.completed != completed
            || phase.abandoned != abandoned
            || phase.closed != completed + abandoned
            || phase.total != phase.items.len()
        {
            return Err(invalid("phase counts disagree with full item state"));
        }
        for item in &phase.items {
            domains.register(item.id, "item", list.id)?;
            if !items.insert(item.id) {
                return Err(invalid("duplicate item identity"));
            }
            text(&item.content, MAX_TODO_ITEM_BYTES)?;
            if let Some(execution) = &item.execution {
                if list.task_id.is_none() && list.workflow.is_none() {
                    return Err(invalid(
                        "execution assignment has no task or workflow owner",
                    ));
                }
                domains.register(execution.definition_item_id, "authored_item", project)?;
                if !definitions.insert(execution.definition_item_id) {
                    return Err(invalid("authored item linked more than once in a list"));
                }
                execution
                    .assignment
                    .validate()
                    .map_err(|error| invalid(&error.to_string()))?;
            }
            content_bytes = content_bytes
                .saturating_add(item.content.len())
                .saturating_add(item.blocker.as_ref().map_or(0, String::len));
            if let Some(blocker) = &item.blocker {
                text(blocker, 16_384)?;
            }
        }
    }
    if items.len() > MAX_TODO_ITEMS {
        return Err(invalid("too many items"));
    }
    if content_bytes > todos::MAX_SNAPSHOT_BYTES {
        return Err(invalid("list content exceeds snapshot byte limit"));
    }
    Ok(())
}

fn same_list_identity(left: &TodoList, right: &TodoList) -> bool {
    left.id == right.id
        && left.project_id == right.project_id
        && left.source_id == right.source_id
        && left.binding_id == right.binding_id
        && left.source_instance_id == right.source_instance_id
        && left.session_id == right.session_id
        && left.branch_id == right.branch_id
        && left.generation_id == right.generation_id
        && left.task_id == right.task_id
        && left.workflow == right.workflow
}

fn validate_transition(
    transition: &TodoTransition,
    project: Uuid,
    lists: &BTreeMap<Uuid, &TodoList>,
    domains: &mut Domains,
) -> Result<()> {
    let list = lists
        .get(&transition.list_id)
        .ok_or_else(|| invalid("dangling transition list"))?;
    if transition.project_id != project
        || transition.source_id != list.source_id
        || transition.binding_id != list.binding_id
        || transition.request.request_id != transition.operation_id
        || transition.request.source_instance_id != list.source_instance_id
        || transition.request.session_id != list.session_id
        || transition.request.branch_id != list.branch_id
        || transition.request.generation_id != list.generation_id
        || transition.request.expected_revision.is_empty()
        || transition.updated_at_ms < transition.created_at_ms
        || transition.updated_at_ms > i64::MAX as u64
    {
        return Err(invalid(
            "inconsistent transition ownership, guards, or timestamps",
        ));
    }
    domains.register(transition.operation_id, "operation", transition.list_id)?;
    text(&transition.request.expected_revision, 4096)?;
    todos::validate_operation(&transition.request.operation)?;
    if let Some(receipt) = &transition.receipt {
        if receipt.request_id != transition.operation_id
            || receipt.outcome == TodoOutcome::Pending
            || receipt.snapshot.source_instance_id != list.source_instance_id
            || receipt.snapshot.session_id != list.session_id
        {
            return Err(invalid("inconsistent receipt identity or outcome"));
        }
        todos::validate_snapshot(&receipt.snapshot)?;
    }
    Ok(())
}

pub(crate) fn validate(archive: &TodoArchive, project: Uuid) -> Result<()> {
    if archive.record_count() > MAX_ROWS {
        return Err(invalid("too many records"));
    }
    // Project identity is already validated by the project store; its default project is nil.
    let mut domains = Domains(BTreeMap::from([(project, ("project", project))]));
    let mut bindings = BTreeMap::new();
    let mut bound_sources = BTreeSet::new();
    for binding in &archive.bindings {
        domains.register(binding.id, "binding", project)?;
        domains.register(binding.source_id, "source", project)?;
        positive(binding.revision)?;
        if binding.project_id != project
            || bindings.insert(binding.id, binding).is_some()
            || !bound_sources.insert(binding.source_id)
        {
            return Err(invalid("duplicate binding or invalid ownership"));
        }
    }
    let mut lists = BTreeMap::new();
    let mut sources = BTreeMap::new();
    let mut current_sources = BTreeSet::new();
    for list in &archive.lists {
        validate_list(list, project, &bindings, &mut domains)?;
        if lists.insert(list.id, list).is_some()
            || (list.current && !current_sources.insert(list.source_id))
        {
            return Err(invalid("duplicate list or multiple current source lists"));
        }
        let identity = (list.source_instance_id, &list.session_id);
        if sources
            .insert(list.source_id, identity)
            .is_some_and(|old| old != identity)
        {
            return Err(invalid("source native identity changed"));
        }
    }
    let mut transitions = BTreeMap::new();
    for transition in &archive.transitions {
        validate_transition(transition, project, &lists, &mut domains)?;
        if transitions
            .insert(transition.operation_id, transition)
            .is_some()
        {
            return Err(invalid("duplicate transition"));
        }
    }
    let mut events = BTreeSet::new();
    for event in &archive.history {
        positive(event.id)?;
        if event.source_sequence == 0 {
            return Err(invalid("zero source sequence"));
        }
        if !events.insert(event.id) || event.at_ms > i64::MAX as u64 || event.kind.is_empty() {
            return Err(invalid("duplicate event or invalid event metadata"));
        }
        let list = lists
            .get(&event.list_id)
            .ok_or_else(|| invalid("dangling history list"))?;
        validate_list(&event.projection, project, &bindings, &mut domains)?;
        todos::validate_snapshot(&event.snapshot)?;
        if !same_list_identity(list, &event.projection)
            || event.snapshot.source_instance_id != list.source_instance_id
            || event.snapshot.session_id != list.session_id
        {
            return Err(invalid("inconsistent history ownership/native identity"));
        }
        // Pending/memory publications and late receipts intentionally retain a different committed projection.
        if let Some(transition) = &event.transition {
            validate_transition(transition, project, &lists, &mut domains)?;
            let latest = transitions
                .get(&transition.operation_id)
                .ok_or_else(|| invalid("dangling history transition"))?;
            if transition.list_id != event.list_id || transition.request != latest.request {
                return Err(invalid("history transition request changed"));
            }
        }
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct TodoIds {
    sources: BTreeMap<Uuid, Uuid>,
    bindings: BTreeMap<Uuid, Uuid>,
    lists: BTreeMap<Uuid, Uuid>,
    phases: BTreeMap<Uuid, Uuid>,
    items: BTreeMap<Uuid, Uuid>,
    operations: BTreeMap<Uuid, Uuid>,
}
fn mapped(ids: &mut BTreeMap<Uuid, Uuid>, id: Uuid) -> Uuid {
    *ids.entry(id).or_insert_with(Uuid::new_v4)
}
impl TodoIds {
    fn list(
        &mut self,
        list: &mut TodoList,
        project: Uuid,
        tasks: &BTreeMap<Uuid, Uuid>,
        runs: &BTreeMap<Uuid, Uuid>,
        attempts: &BTreeMap<Uuid, Uuid>,
        definitions: &BTreeMap<Uuid, Uuid>,
    ) -> Result<()> {
        list.project_id = project;
        list.id = mapped(&mut self.lists, list.id);
        list.source_id = mapped(&mut self.sources, list.source_id);
        list.binding_id = mapped(&mut self.bindings, list.binding_id);
        list.task_id = list
            .task_id
            .map(|id| {
                tasks
                    .get(&id)
                    .copied()
                    .ok_or_else(|| invalid("dangling execution task association"))
            })
            .transpose()?;
        if let Some(owner) = &mut list.workflow {
            owner.run_id = runs
                .get(&owner.run_id)
                .copied()
                .ok_or_else(|| invalid("dangling workflow run association"))?;
            owner.attempt_id = attempts
                .get(&owner.attempt_id)
                .copied()
                .ok_or_else(|| invalid("dangling workflow attempt association"))?;
            // node_id is scoped authored text, not a globally remappable UUID.
        }
        list.current = false;
        list.synchronization = TodoSynchronization::Offline;
        for phase in &mut list.phases {
            phase.id = mapped(&mut self.phases, phase.id);
            for item in &mut phase.items {
                item.id = mapped(&mut self.items, item.id);
                if let Some(execution) = &mut item.execution {
                    execution.definition_item_id = definitions
                        .get(&execution.definition_item_id)
                        .copied()
                        .ok_or_else(|| invalid("dangling authored item association"))?;
                }
            }
        }
        Ok(())
    }
    fn transition(&mut self, transition: &mut TodoTransition, project: Uuid) {
        transition.project_id = project;
        transition.operation_id = mapped(&mut self.operations, transition.operation_id);
        transition.request.request_id = transition.operation_id;
        transition.list_id = mapped(&mut self.lists, transition.list_id);
        transition.source_id = mapped(&mut self.sources, transition.source_id);
        transition.binding_id = mapped(&mut self.bindings, transition.binding_id);
        if let Some(receipt) = &mut transition.receipt {
            receipt.request_id = transition.operation_id;
        }
        if matches!(
            transition.outcome,
            TodoOutcome::Pending | TodoOutcome::Uncertain
        ) {
            transition.outcome = TodoOutcome::Uncertain;
            transition.delivered = false;
            transition.reason = Some(ARCHIVED_REASON.into());
        }
    }
    pub(crate) fn remap(
        &mut self,
        archive: &mut TodoArchive,
        project: Uuid,
        tasks: &BTreeMap<Uuid, Uuid>,
        runs: &BTreeMap<Uuid, Uuid>,
        attempts: &BTreeMap<Uuid, Uuid>,
        definitions: &BTreeMap<Uuid, Uuid>,
    ) -> Result<()> {
        let original_project = archive
            .bindings
            .first()
            .map(|binding| binding.project_id)
            .or_else(|| archive.lists.first().map(|list| list.project_id))
            .or_else(|| {
                archive
                    .transitions
                    .first()
                    .map(|transition| transition.project_id)
            })
            .or_else(|| {
                archive
                    .history
                    .first()
                    .map(|event| event.projection.project_id)
            });
        if let Some(original_project) = original_project {
            validate(archive, original_project)?;
        }
        for binding in &mut archive.bindings {
            binding.project_id = project;
            binding.id = mapped(&mut self.bindings, binding.id);
            binding.source_id = mapped(&mut self.sources, binding.source_id);
            binding.active = false;
            binding.capability = TodoCapability::Observe;
        }
        for list in &mut archive.lists {
            self.list(list, project, tasks, runs, attempts, definitions)?;
        }
        for transition in &mut archive.transitions {
            self.transition(transition, project);
        }
        for event in &mut archive.history {
            event.list_id = mapped(&mut self.lists, event.list_id);
            self.list(
                &mut event.projection,
                project,
                tasks,
                runs,
                attempts,
                definitions,
            )?;
            if let Some(transition) = &mut event.transition {
                self.transition(transition, project);
            }
        }
        validate(archive, project)
    }
}

pub(crate) fn import_db(db: &Connection, archive: &TodoArchive) -> Result<()> {
    let Some(project) = archive
        .bindings
        .first()
        .map(|binding| binding.project_id)
        .or_else(|| archive.lists.first().map(|list| list.project_id))
        .or_else(|| {
            archive
                .transitions
                .first()
                .map(|transition| transition.project_id)
        })
        .or_else(|| {
            archive
                .history
                .first()
                .map(|event| event.projection.project_id)
        })
    else {
        return Ok(());
    };
    validate(archive, project)?;
    if archive
        .bindings
        .iter()
        .any(|binding| binding.active || binding.capability != TodoCapability::Observe)
        || archive
            .lists
            .iter()
            .chain(archive.history.iter().map(|event| &event.projection))
            .any(|list| list.current || list.synchronization != TodoSynchronization::Offline)
        || archive
            .transitions
            .iter()
            .chain(
                archive
                    .history
                    .iter()
                    .filter_map(|event| event.transition.as_ref()),
            )
            .any(|transition| {
                transition.outcome == TodoOutcome::Pending
                    || (transition.outcome == TodoOutcome::Uncertain
                        && (transition.delivered
                            || transition.reason.as_deref() != Some(ARCHIVED_REASON)))
            })
    {
        return Err(invalid("import has not been quarantined"));
    }
    for binding in &archive.bindings {
        db.execute("INSERT INTO todo_bindings(id,project_id,source_id,active,snapshot) VALUES (?1,?2,?3,0,?4)",
            params![binding.id.to_string(), project.to_string(), binding.source_id.to_string(), serde_json::to_string(binding)?])?;
    }
    for list in &archive.lists {
        db.execute("INSERT INTO todo_lists(id,project_id,source_id,binding_id,current,snapshot) VALUES (?1,?2,?3,?4,0,?5)",
            params![list.id.to_string(), project.to_string(), list.source_id.to_string(), list.binding_id.to_string(), serde_json::to_string(list)?])?;
    }
    for transition in &archive.transitions {
        let outcome = match transition.outcome {
            TodoOutcome::Applied => "applied",
            TodoOutcome::Replayed => "replayed",
            TodoOutcome::Rejected => "rejected",
            TodoOutcome::Uncertain => "uncertain",
            TodoOutcome::Pending => return Err(invalid("pending imported command")),
        };
        // No outbox request is reconstructed. The native request survives only inside read-only evidence.
        db.execute("INSERT INTO todo_transitions(operation_id,project_id,list_id,source_id,binding_id,outcome,delivered,request_json,snapshot) VALUES (?1,?2,?3,?4,?5,?6,0,'{}',?7)",
            params![transition.operation_id.to_string(), project.to_string(), transition.list_id.to_string(), transition.source_id.to_string(),
                transition.binding_id.to_string(), outcome, serde_json::to_string(transition)?])?;
    }
    let mut history: Vec<_> = archive.history.iter().collect();
    history.sort_by_key(|event| event.id);
    for event in history {
        let mut event = event.clone();
        db.execute(
            "INSERT INTO todo_history(project_id,list_id,snapshot) VALUES (?1,?2,?3)",
            params![
                project.to_string(),
                event.list_id.to_string(),
                serde_json::to_string(&event)?
            ],
        )?;
        event.id = db.last_insert_rowid() as u64;
        db.execute(
            "UPDATE todo_history SET snapshot=?1 WHERE id=?2",
            params![serde_json::to_string(&event)?, event.id],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Uuid, Uuid, TodoArchive) {
        let project = Uuid::new_v4();
        let task = Uuid::new_v4();
        let binding = TodoBinding {
            id: Uuid::new_v4(),
            project_id: project,
            source_id: Uuid::new_v4(),
            revision: 1,
            capability: TodoCapability::Edit,
            active: true,
            workspace: TodoWorkspaceWitness {
                endpoint: "http://localhost:1".into(),
                server_incarnation: "old-server".into(),
                workspace_id: "old-workspace".into(),
                cwd: "/archived".into(),
            },
        };
        let native = NativeTodoSnapshot {
            protocol_version: 1,
            source_instance_id: Uuid::new_v4(),
            session_id: "native-session".into(),
            session_file: Some("/archived/session.jsonl".into()),
            branch_id: "native-branch".into(),
            revision: "opaque-revision".into(),
            generation_id: Some("native-generation".into()),
            source_entry_id: Some("native-entry".into()),
            present: true,
            durability: TodoDurability::Committed,
            error: None,
            phases: vec![
                NativeTodoPhase {
                    name: "empty phase".into(),
                    tasks: vec![],
                },
                NativeTodoPhase {
                    name: "work".into(),
                    tasks: vec![NativeTodoItem {
                        content: "Full text\nwith detail".into(),
                        status: TodoStatus::Abandoned,
                        blocker: Some("native reason".into()),
                    }],
                },
            ],
        };
        let list = TodoList {
            id: Uuid::new_v4(),
            project_id: project,
            source_id: binding.source_id,
            binding_id: binding.id,
            task_id: Some(task),
            workflow: None,
            session_id: native.session_id.clone(),
            source_instance_id: native.source_instance_id,
            branch_id: native.branch_id.clone(),
            generation_id: native.generation_id.clone(),
            native_revision: native.revision.clone(),
            source_sequence: u64::MAX,
            present: true,
            current: true,
            synchronization: TodoSynchronization::Live,
            identity_ambiguous: false,
            phases: vec![
                TodoPhase {
                    id: Uuid::new_v4(),
                    title: "empty phase".into(),
                    closed: 0,
                    completed: 0,
                    abandoned: 0,
                    total: 0,
                    items: vec![],
                },
                TodoPhase {
                    id: Uuid::new_v4(),
                    title: "work".into(),
                    closed: 1,
                    completed: 0,
                    abandoned: 1,
                    total: 1,
                    items: vec![TodoItem {
                        id: Uuid::new_v4(),
                        content: native.phases[1].tasks[0].content.clone(),
                        status: TodoStatus::Abandoned,
                        blocker: Some("native reason".into()),
                        execution: None,
                    }],
                },
            ],
        };
        let operation = Uuid::new_v4();
        let pending = TodoTransition {
            operation_id: operation,
            project_id: project,
            list_id: list.id,
            source_id: list.source_id,
            binding_id: binding.id,
            request: NativeTodoTransitionRequest {
                request_id: operation,
                source_instance_id: native.source_instance_id,
                session_id: native.session_id.clone(),
                branch_id: native.branch_id.clone(),
                generation_id: native.generation_id.clone(),
                expected_revision: native.revision.clone(),
                operation: NativeTodoOperation {
                    op: TodoOp::Append,
                    list: None,
                    task: None,
                    phase: Some("empty phase".into()),
                    items: Some(vec!["new work".into()]),
                    reason: None,
                },
            },
            outcome: TodoOutcome::Pending,
            reason: None,
            delivered: true,
            receipt: None,
            created_at_ms: 1,
            updated_at_ms: 2,
        };
        let mut applied = pending.clone();
        applied.operation_id = Uuid::new_v4();
        applied.request.request_id = applied.operation_id;
        applied.outcome = TodoOutcome::Applied;
        applied.receipt = Some(NativeTodoTransitionReceipt {
            request_id: applied.operation_id,
            outcome: TodoOutcome::Applied,
            reason: Some("native accepted".into()),
            accepted_source_entry_id: Some("native-entry".into()),
            snapshot: native.clone(),
        });
        let event = TodoHistoryEvent {
            id: 50,
            list_id: list.id,
            source_sequence: u64::MAX,
            at_ms: 3,
            kind: "receipt".into(),
            snapshot: native,
            projection: list.clone(),
            transition: Some(applied.clone()),
        };
        (
            project,
            task,
            TodoArchive {
                bindings: vec![binding],
                lists: vec![list],
                history: vec![event],
                transitions: vec![pending, applied],
            },
        )
    }

    #[test]
    fn imported_native_evidence_has_fresh_ids_full_history_and_no_authority() {
        let (_, old_task, original) = fixture();
        let mut archive: TodoArchive =
            serde_json::from_str(&serde_json::to_string(&original).unwrap()).unwrap();
        let project = Uuid::new_v4();
        let task = Uuid::new_v4();
        TodoIds::default()
            .remap(
                &mut archive,
                project,
                &BTreeMap::from([(old_task, task)]),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
            )
            .unwrap();
        let db = Connection::open_in_memory().unwrap();
        todos::initialize(&db).unwrap();
        import_db(&db, &archive).unwrap();
        let imported = export_db(&db, project).unwrap();
        let list = &imported.lists[0];
        let old = &original.lists[0];
        assert_ne!(list.id, old.id);
        assert_ne!(list.source_id, old.source_id);
        assert_ne!(list.binding_id, old.binding_id);
        assert_ne!(list.phases[0].id, old.phases[0].id);
        assert_ne!(list.phases[1].items[0].id, old.phases[1].items[0].id);
        assert_eq!(list.task_id, Some(task));
        assert_eq!(list.source_instance_id, old.source_instance_id);
        assert_eq!(list.session_id, old.session_id);
        assert_eq!(list.generation_id, old.generation_id);
        assert!(!list.current);
        assert_eq!(list.synchronization, TodoSynchronization::Offline);
        assert_eq!(list.phases[0].items, vec![]);
        assert_eq!(
            list.phases[1].items[0].content,
            old.phases[1].items[0].content
        );
        assert_eq!(
            (
                list.phases[1].closed,
                list.phases[1].completed,
                list.phases[1].abandoned
            ),
            (1, 0, 1)
        );
        assert!(!imported.bindings[0].active);
        assert_eq!(imported.bindings[0].capability, TodoCapability::Observe);
        let event = &imported.history[0];
        assert_ne!(event.id, original.history[0].id);
        assert_eq!(event.snapshot, original.history[0].snapshot);
        assert_eq!(event.projection, *list);
        let applied = imported
            .transitions
            .iter()
            .find(|transition| transition.outcome == TodoOutcome::Applied)
            .unwrap();
        assert_eq!(event.transition.as_ref(), Some(applied));
        assert_ne!(applied.operation_id, original.transitions[1].operation_id);
        let receipt = applied.receipt.as_ref().unwrap();
        assert_eq!(receipt.request_id, applied.operation_id);
        assert_eq!(receipt.snapshot, original.history[0].snapshot);
        let uncertain = imported
            .transitions
            .iter()
            .find(|transition| transition.outcome == TodoOutcome::Uncertain)
            .unwrap();
        assert!(!uncertain.delivered);
        assert_eq!(uncertain.reason.as_deref(), Some(ARCHIVED_REASON));
        let authority: i64 = db.query_row(
            "SELECT (SELECT count(*) FROM todo_sources) + (SELECT count(*) FROM todo_binding_operations) +
             (SELECT count(*) FROM todo_transitions WHERE outcome='pending' OR delivered<>0 OR request_json<>'{}')",
            [], |row| row.get(0)).unwrap();
        assert_eq!(authority, 0);
        let stored_id: u64 = db
            .query_row("SELECT id FROM todo_history", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stored_id, event.id);
    }

    #[test]
    fn malformed_identity_and_counts_are_rejected_before_remapping() {
        let (project, task, original) = fixture();
        let mut bad = original.clone();
        bad.lists[0].phases[1].completed = 1;
        assert!(validate(&bad, project).is_err());
        bad = original.clone();
        bad.lists[0].phases[0].id = bad.lists[0].id;
        assert!(validate(&bad, project).is_err());
        bad = original;
        bad.transitions[0].request.request_id = Uuid::new_v4();
        assert!(
            TodoIds::default()
                .remap(
                    &mut bad,
                    Uuid::new_v4(),
                    &BTreeMap::from([(task, Uuid::new_v4())]),
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &BTreeMap::new()
                )
                .is_err()
        );
    }

    #[test]
    fn full_unicode_projection_uses_the_shared_item_byte_bound() {
        let (project, _, mut archive) = fixture();
        let content = format!("1. {}", "𐐷".repeat(5000));
        archive.lists[0].phases[1].items[0].content = content.clone();
        archive.history[0].projection = archive.lists[0].clone();
        validate(&archive, project).unwrap();
        archive.lists[0].phases[1].items[0].content = "x".repeat(MAX_TODO_ITEM_BYTES + 1);
        assert!(validate(&archive, project).is_err());
    }

    #[test]
    fn workflow_assignments_remap_separately_from_native_evidence_and_reject_domain_aliases() {
        let (project, _, mut archive) = fixture();
        let owner = TodoWorkflowOwner {
            run_id: Uuid::new_v4(),
            node_id: "authored-node/文字".into(),
            attempt_id: Uuid::new_v4(),
        };
        let definition = Uuid::new_v4();
        let assignment = crate::types::TodoItemExecution {
            instructions: "Full exact\ninstructions".into(),
            agent: crate::types::SpecialistAgent::Reviewer,
            model: "provider/exact".into(),
        };
        archive.lists[0].task_id = None;
        archive.lists[0].workflow = Some(owner.clone());
        archive.lists[0].phases[1].items[0].execution = Some(TodoExecutionLink {
            definition_item_id: definition,
            assignment: assignment.clone(),
        });
        archive.history[0].projection = archive.lists[0].clone();
        validate(&archive, project).unwrap();
        let mut bad = archive.clone();
        bad.lists[0].task_id = Some(Uuid::new_v4());
        assert!(validate(&bad, project).is_err());
        bad = archive.clone();
        bad.lists[0].phases[1].items[0]
            .execution
            .as_mut()
            .unwrap()
            .definition_item_id = bad.lists[0].phases[1].items[0].id;
        assert!(validate(&bad, project).is_err());
        bad = archive.clone();
        bad.lists[0].phases[1].items[0]
            .execution
            .as_mut()
            .unwrap()
            .assignment
            .model = "not-a-selector".into();
        assert!(validate(&bad, project).is_err());
        bad = archive.clone();
        bad.history[0].projection.workflow = None;
        bad.history[0].projection.task_id = Some(Uuid::new_v4());
        assert!(validate(&bad, project).is_err());
        let native = archive.history[0].snapshot.clone();
        let new_run = Uuid::new_v4();
        let new_attempt = Uuid::new_v4();
        let new_definition = Uuid::new_v4();
        TodoIds::default()
            .remap(
                &mut archive,
                Uuid::new_v4(),
                &BTreeMap::new(),
                &BTreeMap::from([(owner.run_id, new_run)]),
                &BTreeMap::from([(owner.attempt_id, new_attempt)]),
                &BTreeMap::from([(definition, new_definition)]),
            )
            .unwrap();
        let list = &archive.lists[0];
        assert_eq!(
            list.workflow,
            Some(TodoWorkflowOwner {
                run_id: new_run,
                attempt_id: new_attempt,
                node_id: owner.node_id
            })
        );
        let item = &list.phases[1].items[0];
        assert_ne!(item.id, new_definition);
        assert_eq!(
            item.execution,
            Some(TodoExecutionLink {
                definition_item_id: new_definition,
                assignment
            })
        );
        assert_eq!(archive.history[0].projection, *list);
        assert_eq!(archive.history[0].snapshot, native);
        assert!(!archive.bindings[0].active);
        assert!(!list.current);
        assert_eq!(list.synchronization, TodoSynchronization::Offline);
    }
}
