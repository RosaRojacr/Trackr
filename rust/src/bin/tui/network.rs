use std::{
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use herdr_trackr::questions::{Question, QuestionAnswer, QuestionList, QuestionStatus};
use herdr_trackr::types::{
    CreateProject, HerdrHierarchy, Project, ProjectChanges, ProjectGoals, ProjectList, UpdateProjectGoals,
    CompletionCheckState, SubmitCompletionCandidate,
    ProjectNativeSource, QueueState, ReorderTasks,
    Status, Task, TaskConfig, TaskKind, TaskList, UserMode, UserPresence,
};
use reqwest::{Method, blocking::Client};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{form::Form, models::Model};
use herdr_trackr::project_saves::{
    ArchivedProjectHistory, LoadedProject, ProjectSaveList, SavedProject,
};
use herdr_trackr::screenshots::{ScreenshotPrompt, ScreenshotState};
use herdr_trackr::window_control::{ScreenshotHotkeyAction, WindowAction};

pub(super) type ScreenshotForwarder = fn(ScreenshotHotkeyAction) -> anyhow::Result<bool>;

pub(super) enum LocalScreenshot {
    Suppressed,
    Unavailable(&'static str),
    Ready(Option<ScreenshotPrompt>),
}

pub enum Work {
    RefreshProjects,
    SelectProject(uuid::Uuid),
    ProjectScope(Option<uuid::Uuid>, u64),
    LoadBoard,
    ProjectCatalog(u64),
    CreateProject(CreateProject),
    RenameProject(uuid::Uuid, uuid::Uuid, Value),
    ReadProjectGoals(uuid::Uuid, uuid::Uuid),
    ReadOrchestrateGoals(uuid::Uuid, uuid::Uuid),
    SaveProjectGoals(uuid::Uuid, uuid::Uuid, UpdateProjectGoals),
    ReadCompletionCheck(uuid::Uuid, uuid::Uuid),
    SubmitCompletionCandidate(uuid::Uuid, uuid::Uuid, SubmitCompletionCandidate),
    ProjectParallelism(uuid::Uuid, u16),
    ProjectAgentLimit(uuid::Uuid, u16),
    DeleteProject(uuid::Uuid),
    ProjectActivity(u64, Vec<Project>),
    SaveProject(uuid::Uuid),
    ProjectSaves(u64),
    LoadProject(String),
    ProjectHistory(u64, uuid::Uuid),
    GoalAttempts(uuid::Uuid, uuid::Uuid),
    Window(WindowAction),
    WindowCapability,
    Refresh,
    FocusEpoch(u64),
    Hierarchy { epoch: u64, single_source: bool },
    Playback(bool),
    UserPresence(UserMode),
    Save(Box<Form>),
    ManagedAgent(super::roster::Request),
    NativeAgent(uuid::Uuid, super::roster::NativeRequest),
    GenerateList(Box<Form>),
    Duplicate(String),
    Reorder(ReorderTasks),
    SetStatus(uuid::Uuid, Status),
    Delete(String),
    CleanCompleted(uuid::Uuid, u64),
    Intervention(super::interventions::Request),
    Postpone(super::interventions::PostponeRequest),
    Connection(super::connection::Request),
    Todo(super::todos::Request),
    Screenshot(ScreenshotHotkeyAction, LocalScreenshot, ScreenshotForwarder),
    ScreenshotState,
}

pub enum Update {
    Scoped(uuid::Uuid, Box<Update>),
    ProjectRead(uuid::Uuid, u64, Box<Update>),
    ProjectSelected(uuid::Uuid, u64, Result<ProjectList, String>),
    ProjectChanges(Result<ProjectChanges, String>),
    ProjectMembership(Result<ProjectChanges, String>),
    ProjectCreated(uuid::Uuid, Result<Project, Failure>),
    ProjectRenamed(uuid::Uuid, uuid::Uuid, Result<Project, Failure>),
    ProjectGoals(uuid::Uuid, uuid::Uuid, Result<ProjectGoals, Failure>),
    OrchestrateGoals(uuid::Uuid, uuid::Uuid, Result<ProjectGoals, Failure>),
    CompletionCheck(uuid::Uuid, uuid::Uuid, Result<CompletionCheckState, Failure>),
    GoalsReview(uuid::Uuid, Result<herdr_trackr::types::WorkspaceGoalReview, Failure>),
    ProjectParallelism(uuid::Uuid, Result<Project, Failure>),
    ProjectAgentLimit(uuid::Uuid, Result<Project, Failure>),
    ProjectDeleted(uuid::Uuid, Result<ProjectList, String>),
    ProjectActivity(u64, super::interventions::Activity),
    ProjectSaved(Result<SavedProject, String>),
    ProjectSaves(u64, Result<ProjectSaveList, String>),
    ProjectLoaded(Result<LoadedProject, String>),
    ProjectHistory(u64, Result<ArchivedProjectHistory, String>),
    GoalAttempts(uuid::Uuid, Result<herdr_trackr::api::GoalAttemptList, String>),
    ProjectFilePicked(u64, super::project_files::PickerResult),
    Window(Result<(), String>),
    WindowCapability(bool),
    Snapshot(Result<TaskList, String>, Result<QueueState, String>),
    NativeTodos(Result<herdr_trackr::todos::TodoLists, String>),
    Hierarchy(u64, Result<HerdrHierarchy, String>),
    SingleSourceHierarchy(u64, Result<HerdrHierarchy, String>),
    AgentFocused(u64, Result<HerdrHierarchy, Failure>),
    Playback(Result<QueueState, String>),
    UserPresence(Result<UserPresence, String>),
    Saved(Box<Form>, Result<Task, String>),
    ManagedAgent(Result<super::roster::Change, Failure>),
    NativeAgent(Result<HerdrHierarchy, Failure>, Option<HerdrHierarchy>),
    ListGenerated(Box<Form>, Result<TaskList, String>),
    Duplicated(Result<Task, String>),
    Reordered(Option<uuid::Uuid>, Result<TaskList, Failure>),
    StatusChanged(
        uuid::Uuid,
        Result<herdr_trackr::types::TaskStatusResult, String>,
    ),
    Intervention(super::interventions::Response),
    Postponed(super::interventions::PostponeResponse),
    Deleted(String, Result<(), String>),
    Cleaned(uuid::Uuid, u64, Result<herdr_trackr::types::CleanupCompletedResponse, Failure>),
    ProjectNativeSource(uuid::Uuid, u64, Result<ProjectNativeSource, String>),
    Models(uuid::Uuid, u64, Result<Vec<Model>, String>),
    Connection(super::connection::Response),
    Todo(super::todos::Response),
    Screenshot { release: bool, message: Option<String> },
}

impl Update {
    pub fn changes_board(&self) -> bool {
        matches!(
            self,
            Self::Playback(_)
                | Self::UserPresence(_)
                | Self::Saved(_, _)
                | Self::ManagedAgent(_)
                | Self::NativeAgent(_, _)
                | Self::ListGenerated(_, _)
                | Self::Duplicated(_)
                | Self::Reordered(..)
                | Self::StatusChanged(_, _)
                | Self::Deleted(_, _)
                | Self::Cleaned(..)
        )
    }
}

#[derive(Debug)]
pub struct Failure {
    pub message: String,
    pub uncertain: bool,
}

#[derive(Clone)]
struct Api {
    client: Client,
    base: String,
    project_id: Option<uuid::Uuid>,
}

pub fn worker(base: String) -> anyhow::Result<(Sender<Work>, Sender<Update>, Receiver<Update>)> {
    let mut api = Api {
        client: Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(5))
            .build()?,
        base,
        project_id: None,
    };
    let (work_tx, work_rx) = mpsc::channel();
    let (update_tx, update_rx) = mpsc::channel();
    let changes_api = Api {
        client: Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()?,
        base: api.base.clone(),
        project_id: None,
    };
    // Membership reads begun before/during a create must not remove the local
    // provisional tab or overwrite the authoritative response afterwards.
    let membership_gate = Arc::new(Mutex::new((0_u64, 0_usize)));
    let changes_gate = Arc::clone(&membership_gate);
    let changes_updates = update_tx.clone();
    thread::spawn(move || {
        let mut after = None;
        let mut backoff = Duration::from_millis(250);
        loop {
            let generation = {
                let gate = changes_gate.lock().expect("workspace membership gate");
                if gate.1 > 0 {
                    drop(gate);
                    thread::sleep(Duration::from_millis(50));
                    after = None;
                    continue;
                }
                gate.0
            };
            let path = match after {
                Some(revision) => format!("/api/project-changes?after={revision}"),
                None => "/api/project-changes".into(),
            };
            let result = changes_api
                .get::<ProjectChanges>(&path)
                .map_err(|error| error.message);
            let gate = changes_gate.lock().expect("workspace membership gate");
            if gate.0 != generation || gate.1 > 0 {
                after = None;
                continue;
            }
            let failed = result.is_err();
            if let Ok(changes) = &result {
                after = Some(changes.revision);
                backoff = Duration::from_millis(250);
            }
            if changes_updates
                .send(Update::ProjectChanges(result))
                .is_err()
            {
                break;
            }
            drop(gate);
            if failed {
                thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
        }
    });
    // Project activity fans out across every project. Keep that read-only poll
    // off the ordered mutation worker, so a slow project cannot hold an answer
    // or playback action behind its remaining background requests.
    let (activity_tx, activity_rx) = mpsc::channel();
    let activity_updates = update_tx.clone();
    let mut activity_api = Api {
        client: api.client.clone(),
        base: api.base.clone(),
        project_id: None,
    };
    thread::spawn(move || {
        for (serial, projects, scope) in activity_rx {
            if let Some((id, epoch)) = scope {
                let review = activity_api.get(&format!("/api/projects/{id}/goals/review"));
                if activity_updates.send(Update::ProjectRead(id, epoch, Box::new(Update::GoalsReview(id, review)))).is_err() {
                    break;
                }
            }
            let activity = activity_api.project_activity(projects);
            if activity_updates
                .send(Update::ProjectActivity(serial, activity))
                .is_err()
            {
                break;
            }
        }
    });
    // Capture the local scope at ingress, not when a blocking write eventually
    // executes. All producers share this FIFO, including question/Todo
    // controls that send directly rather than going through App::send.
    let (ordered_tx, ordered_rx) = mpsc::channel();
    let (read_tx, read_rx) = mpsc::channel::<(uuid::Uuid, u64)>();
    let read_rx = Arc::new(Mutex::new(read_rx));
    // Bound the loaders and collapse superseded navigation, rather than creating
    // a thread or an ordered HTTP backlog for every key repeat.
    for _ in 0..2 {
        let reads = Arc::clone(&read_rx);
        let mut api = api.clone();
        let updates = update_tx.clone();
        thread::spawn(move || {
            loop {
                let (id, serial) = {
                    let reads = reads.lock().expect("project loader receiver");
                    let Ok(first) = reads.recv() else { break };
                    reads.try_iter().last().unwrap_or(first)
                };
                api.project_id = Some(id);
                let snapshot = api.snapshot();
                let lists = api
                    .get(&format!("/api/projects/{id}/todo-lists"))
                    .map_err(|error| error.message);
                if updates
                    .send(Update::ProjectRead(
                        id,
                        serial,
                        Box::new(Update::NativeTodos(lists)),
                    ))
                    .is_err()
                {
                    break;
                }
                // Snapshot settles refresh_pending only after native reads finish.
                if updates
                    .send(Update::ProjectRead(id, serial, Box::new(snapshot)))
                    .is_err()
                {
                    break;
                }
            }
        });
    }
    // Model discovery may block on OMP. Keep it off the mutation and board
    // workers, and collapse requests queued by rapid workspace navigation.
    let (catalog_tx, catalog_rx) = mpsc::channel::<(uuid::Uuid, u64)>();
    let mut catalog_api = api.clone();
    let catalog_updates = update_tx.clone();
    thread::spawn(move || {
        while let Ok(first) = catalog_rx.recv() {
            let (id, serial) = catalog_rx.try_iter().last().unwrap_or(first);
            catalog_api.project_id = Some(id);
            let source = catalog_api.get("/api/project-native-source").map_err(|e| e.message);
            if catalog_updates.send(Update::ProjectNativeSource(id, serial, source)).is_err() {
                break;
            }
            let models = catalog_api.get::<super::models::Catalog>("/api/models")
                .map(|catalog| catalog.models).map_err(|e| e.message);
            if catalog_updates.send(Update::Models(id, serial, models)).is_err() {
                break;
            }
        }
    });
    let (selection_tx, selection_rx) = mpsc::channel::<(uuid::Uuid, u64)>();
    let selection_api = api.clone();
    let selection_updates = update_tx.clone();
    thread::spawn(move || {
        while let Ok(first) = selection_rx.recv() {
            let (id, serial) = selection_rx.try_iter().last().unwrap_or(first);
            let result = selection_api
                .request(
                    Method::PUT,
                    "/api/projects/selected",
                    Some(json!({"project_id": id})),
                    false,
                )
                .map_err(|error| error.message);
            if selection_updates
                .send(Update::ProjectSelected(id, serial, result))
                .is_err()
            {
                break;
            }
        }
    });
    let ingress_gate = Arc::clone(&membership_gate);
    let focus_epoch = Arc::new(AtomicU64::new(0));
    let ingress_focus_epoch = Arc::clone(&focus_epoch);
    thread::spawn(move || {
        let mut scope = None;
        for work in work_rx {
            match work {
                Work::FocusEpoch(epoch) => ingress_focus_epoch.store(epoch, Ordering::Release),
                work @ Work::NativeAgent(_, super::roster::NativeRequest::Focus(epoch, ..)) => {
                    ingress_focus_epoch.store(epoch, Ordering::Release);
                    if ordered_tx.send((work, scope)).is_err() {
                        break;
                    }
                }
                Work::ProjectScope(id, serial) => scope = id.map(|id| (id, serial)),
                Work::LoadBoard => {
                    if let Some(scope) = scope {
                        if read_tx.send(scope).is_err() {
                            break;
                        }
                    }
                }
                Work::ProjectCatalog(serial) => {
                    if let Some((id, _)) = scope
                        && catalog_tx.send((id, serial)).is_err()
                    {
                        break;
                    }
                }
                Work::SelectProject(id) => {
                    if selection_tx
                        .send((id, scope.map_or(0, |(_, serial)| serial)))
                        .is_err()
                    {
                        break;
                    }
                }
                Work::ProjectActivity(serial, projects) => {
                    if activity_tx.send((serial, projects, scope)).is_err() {
                        break;
                    }
                }
                work @ Work::CreateProject(_) => {
                    let mut gate = ingress_gate.lock().expect("workspace membership gate");
                    gate.0 = gate.0.wrapping_add(1);
                    gate.1 += 1;
                    if ordered_tx
                        .send((work, scope))
                        .is_err()
                    {
                        break;
                    }
                }
                work => {
                    if ordered_tx.send((work, scope)).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let sender = update_tx.clone();
    thread::spawn(move || {
        for (work, scope) in ordered_rx {
            api.project_id = scope.map(|(id, _)| id);
            let scoped_id = api.project_id;
            let scoped = !matches!(
                &work,
                Work::RefreshProjects
                    | Work::SelectProject(_)
                    | Work::CreateProject(_)
                    | Work::RenameProject(_, _, _)
                    | Work::ReadProjectGoals(..)
                    | Work::ReadOrchestrateGoals(..)
                    | Work::SaveProjectGoals(..)
                    | Work::ReadCompletionCheck(..)
                    | Work::SubmitCompletionCandidate(..)
                    | Work::ProjectParallelism(_, _)
                    | Work::ProjectAgentLimit(_, _)
                    | Work::DeleteProject(_)
                    | Work::ProjectActivity(_, _)
                    | Work::CleanCompleted(..)
                    | Work::Intervention(_)
                    | Work::Postpone(_)
                    | Work::SaveProject(_)
                    | Work::ProjectSaves(_)
                    | Work::LoadProject(_)
                    | Work::ProjectHistory(_, _)
                    | Work::Window(_)
                    | Work::WindowCapability
                    | Work::UserPresence(_)
                    | Work::Todo(_)
                    | Work::Screenshot(..)
                    | Work::ScreenshotState
            );
            let update = match work {
                Work::FocusEpoch(_) | Work::ProjectScope(_, _) | Work::LoadBoard | Work::ProjectCatalog(_) | Work::SelectProject(_) | Work::ProjectActivity(_, _) => {
                    unreachable!("navigation and activity work is dispatched at ingress")
                }
                Work::ProjectParallelism(id, limit) => Update::ProjectParallelism(
                    id,
                    api.request(Method::PUT, &format!("/api/projects/{id}/parallelism"),
                        Some(json!({"max_parallel_tasks": limit})), false),
                ),
                Work::ProjectAgentLimit(id, limit) => Update::ProjectAgentLimit(
                    id,
                    api.request(Method::PUT, &format!("/api/projects/{id}/agent-limit"),
                        Some(json!({"max_agents": limit})), false),
                ),
                Work::UserPresence(mode) => Update::UserPresence(
                    api.request(Method::PUT, "/api/presence", Some(json!({"mode": mode})), false)
                        .map_err(|error| if error.uncertain {
                            format!("{} Mode change outcome unknown; refresh before trying again.", error.message)
                        } else { error.message }),
                ),
                Work::Screenshot(action, local, forward) => api.screenshot(action, local, forward),
                Work::ScreenshotState => Update::Screenshot {
                    release: true,
                    message: Some(Api::screenshot_message(api.get("/api/screenshots"))),
                },
                Work::WindowCapability => Update::WindowCapability(
                    herdr_trackr::window_control::capability().is_ok(),
                ),
                Work::SaveProject(id) => Update::ProjectSaved(
                    api.request(
                        Method::POST,
                        &format!("/api/project-saves?project_id={id}"),
                        Some(json!({})),
                        false,
                    )
                    .map_err(|error| error.message),
                ),
                Work::ProjectSaves(request) => Update::ProjectSaves(
                    request,
                    api.get("/api/project-saves").map_err(|error| error.message),
                ),
                Work::LoadProject(filename) => {
                    let result: Result<LoadedProject, String> = api.request(
                        Method::POST,
                        "/api/project-load",
                        Some(json!({"filename": filename})),
                        false,
                    ).map_err(|error| {
                        if error.uncertain {
                            format!("{} Import outcome unknown; refresh projects before retrying to avoid duplicate imports.", error.message)
                        } else {
                            error.message
                        }
                    });
                    Update::ProjectLoaded(result)
                }
                Work::GoalAttempts(request, task) => Update::GoalAttempts(
                    request,
                    api.get(&format!("/api/tasks/{task}/goal-attempts"))
                        .map_err(|error| error.message),
                ),
                Work::ProjectHistory(request, id) => Update::ProjectHistory(
                    request,
                    api.get(&format!("/api/project-history?project_id={id}"))
                        .map_err(|error| error.message),
                ),
                Work::Window(action) => Update::Window(
                    herdr_trackr::window_control::perform(action).map_err(|error| error.to_string()),
                ),
                Work::RefreshProjects => {
                    let result: Result<ProjectChanges, String> =
                        api.get("/api/project-changes").map_err(|error| error.message);
                    Update::ProjectMembership(result)
                }
                Work::CreateProject(request) => {
                    Update::ProjectCreated(request.operation_id, api.create_project(request))
                }
                Work::RenameProject(id, operation_id, body) => Update::ProjectRenamed(
                    id,
                    operation_id,
                    api.request(Method::PATCH, &format!("/api/projects/{id}"), Some(body), true),
                ),
                Work::ReadProjectGoals(id, session) | Work::ReadOrchestrateGoals(id, session) => {
                    let goals = api.get(&format!("/api/projects/{id}/goals"));
                    let update = if matches!(work, Work::ReadProjectGoals(..)) {
                        Update::ProjectGoals(id, session, goals)
                    } else {
                        Update::OrchestrateGoals(id, session, goals)
                    };
                    // Resolve the enrollment lock before delivering editable goals.
                    let check = api.get(&format!("/api/projects/{id}/completion-check"));
                    if sender.send(Update::CompletionCheck(id, session, check)).is_err() { break; }
                    update
                }
                Work::ReadCompletionCheck(id, session) => Update::CompletionCheck(
                    id, session, api.get(&format!("/api/projects/{id}/completion-check")),
                ),
                Work::SubmitCompletionCandidate(id, session, body) => Update::CompletionCheck(
                    id, session, api.request(Method::PUT, &format!("/api/projects/{id}/completion-check/candidate"),
                        Some(json!(body)), false),
                ),
                Work::SaveProjectGoals(id, session, body) => Update::ProjectGoals(
                    id, session, api.request(Method::PUT, &format!("/api/projects/{id}/goals"),
                        Some(json!(body)), false),
                ),
                Work::DeleteProject(id) => {
                    let result: Result<ProjectList, String> = api
                        .request(
                            Method::DELETE,
                            &format!("/api/projects/{id}"),
                            None,
                            false,
                        )
                        .map_err(|error| error.message);
                    Update::ProjectDeleted(id, result)
                }
                Work::Todo(request) => Update::Todo(super::todos::Response {
                    project: request.project,
                    purpose: request.purpose,
                    result: api.request::<Value>(request.method, &request.path, request.body, false),
                }),
                Work::Connection(request) => {
                    let result = if request.method == Method::DELETE {
                        api.delete(&request.path).map(|()| Value::Null)
                    } else {
                        api.request::<Value>(request.method, &request.path, request.body, false)
                    };
                    Update::Connection(super::connection::Response {
                        purpose: request.purpose,
                        result,
                    })
                }
                Work::Refresh => {
                    let snapshot = api.snapshot();
                    if let Some((id, serial)) = scope {
                        let lists = api.get(&format!("/api/projects/{id}/todo-lists"))
                            .map_err(|error| error.message);
                        let _ = sender.send(Update::ProjectRead(
                            id, serial, Box::new(Update::NativeTodos(lists)),
                        ));
                    }
                    snapshot
                }
                Work::Hierarchy { epoch, single_source } => {
                    let result = api.hierarchy(single_source).map_err(|error| error.message);
                    if single_source { Update::SingleSourceHierarchy(epoch, result) }
                    else { Update::Hierarchy(epoch, result) }
                }
                Work::Playback(playing) => Update::Playback(
                    api.request(
                        Method::POST,
                        "/api/queue",
                        Some(json!({"playing": playing})),
                        false,
                    )
                    .map_err(|error| error.message),
                ),
                Work::Duplicate(id) => Update::Duplicated(
                    api.request(
                        Method::POST,
                        &format!("/api/tasks/{id}/duplicate"),
                        Some(json!({})),
                        false,
                    )
                    .map_err(|error| {
                        if error.uncertain {
                            "Duplicate outcome unknown; refresh before trying again.".into()
                        } else {
                            error.message
                        }
                    }),
                ),
                Work::Reorder(order) => Update::Reordered(
                    order.lane_move.as_ref().map(|movement| movement.task_id),
                    api.request(Method::PUT, "/api/tasks/order", Some(json!(order)), false),
                ),
                Work::SetStatus(id, status) => Update::StatusChanged(
                    id,
                    api.request(
                        Method::PATCH,
                        &format!("/api/tasks/{id}/status"),
                        Some(json!({"status": status})),
                        false,
                    )
                    .map_err(|error| {
                        if error.uncertain {
                            format!("Status outcome unknown: {} Review refreshed task and queue state before another move. No retry was made.", error.message)
                        } else {
                            error.message
                        }
                    }),
                ),
                Work::Intervention(request) => {
                    let result = api.intervention(request.key, &request.answer);
                    Update::Intervention(super::interventions::Response {
                        serial: request.serial,
                        key: request.key,
                        result,
                    })
                }
                Work::Postpone(request) => {
                    let previous_project = api.project_id;
                    api.project_id = Some(request.project_id);
                    let result = api.request(
                        Method::POST,
                        "/api/queue",
                        Some(json!({"playing": false})),
                        false,
                    );
                    api.project_id = previous_project;
                    Update::Postponed(super::interventions::PostponeResponse {
                        serial: request.serial,
                        key: request.key,
                        project_id: request.project_id,
                        result,
                    })
                }
                Work::CleanCompleted(project, epoch) => {
                    Update::Cleaned(project, epoch, api.clean_completed(project))
                }
                Work::Delete(id) => {
                    let result = api.delete(&format!("/api/tasks/{id}")).map_err(|error| {
                        if error.uncertain {
                            "Delete outcome unknown; refresh the board before trying again.".into()
                        } else {
                            error.message
                        }
                    });
                    Update::Deleted(id, result)
                }
                Work::ManagedAgent(request) => {
                    use super::roster::Change;
                    let result = match request {
                        super::roster::Request::Create(body) =>
                            api.request(Method::POST, "/api/managed-agents", Some(body), false).map(Change::Saved),
                        super::roster::Request::Edit(id, body) =>
                            api.request(Method::PUT, &format!("/api/managed-agents/{id}"), Some(body), false).map(Change::Saved),
                        super::roster::Request::Playback(id, playing) =>
                            api.request(Method::POST, &format!("/api/managed-agents/{id}/playback"), Some(json!({"playing": playing})), false).map(Change::Saved),
                        super::roster::Request::Delete(id) =>
                            api.delete(&format!("/api/managed-agents/{id}")).map(|()| Change::Deleted(id)),
                    };
                    Update::ManagedAgent(result)
                }
                Work::NativeAgent(project, request @ super::roster::NativeRequest::Focus(epoch, ..)) => {
                    if epoch != focus_epoch.load(Ordering::Acquire) {
                        continue;
                    }
                    Update::AgentFocused(epoch, api.native_agent(project, request))
                }
                Work::NativeAgent(project, request) => {
                    let result = api.native_agent(project, request);
                    // Never retry a mutation whose outcome may be unknown.
                    // Read back live hierarchy even for native agents without tasks.
                    let readback = result.is_err().then(|| api.get("/api/hierarchy").ok()).flatten();
                    Update::NativeAgent(result, readback)
                }
                Work::Save(mut form) => {
                    let result = api.save(&mut form).map_err(|error| {
                        if error.uncertain {
                            format!("{} Outcome unknown; cancel and refresh before making another save. Confirmed creations are retained.", error.message)
                        } else if form.notice.is_empty() { error.message }
                        else { format!("{} {} Already-created items are retained for retry.", error.message, form.notice) }
                    });
                    Update::Saved(form, result)
                }
                Work::GenerateList(mut form) => {
                    let result = api.generate_list(&mut form).map_err(|error| {
                        if error.uncertain {
                            format!(
                                "{} Outcome unknown; cancel and refresh before creating another list.",
                                error.message
                            )
                        } else if form.notice.is_empty() {
                            error.message
                        } else {
                            format!(
                                "{} {} Already-created hierarchy items are retained for retry.",
                                error.message, form.notice
                            )
                        }
                    });
                    Update::ListGenerated(form, result)
                }
            };
            let update = match scoped_id.filter(|_| scoped) {
                Some(id) if matches!(&update, Update::Snapshot(_, _)) => {
                    Update::ProjectRead(id, scope.unwrap().1, Box::new(update))
                }
                Some(id) => Update::Scoped(id, Box::new(update)),
                None => update,
            };
            if matches!(&update, Update::ProjectCreated(_, _)) {
                let mut gate = membership_gate.lock().expect("workspace membership gate");
                gate.0 = gate.0.wrapping_add(1);
                gate.1 -= 1;
                if sender.send(update).is_err() {
                    break;
                }
                continue;
            }
            if sender.send(update).is_err() {
                break;
            }
        }
    });
    Ok((work_tx, update_tx, update_rx))
}

impl Api {
    fn hierarchy(&self, single_source: bool) -> Result<HerdrHierarchy, Failure> {
        let path = "/api/hierarchy";
        if !single_source {
            return self.get(path);
        }
        // The historical single-source inventory permits following external
        // focus into another workspace. Its reply is still selection-scoped.
        self.require_project_scope(path)?;
        self.request_at(Method::GET, path, format!("{}{path}", self.base), None, false)
    }

    fn create_project(&self, request: CreateProject) -> Result<Project, Failure> {
        let body = match request.name {
            Some(name) => json!({"name": name, "operation_id": request.operation_id}),
            None => json!({"operation_id": request.operation_id}),
        };
        self.request(Method::POST, "/api/projects", Some(body), true)
    }

    fn screenshot(
        &self,
        action: ScreenshotHotkeyAction,
        local: LocalScreenshot,
        forward: ScreenshotForwarder,
    ) -> Update {
        let release = matches!(local, LocalScreenshot::Ready(_));
        let message = match forward(action) {
            Ok(true) => Some("Screenshot action sent to the active Trace Helper window.".into()),
            Err(error) => Some(format!("Screenshot routing rejected: {error:#}")),
            Ok(false) => match local {
                LocalScreenshot::Suppressed => None,
                LocalScreenshot::Unavailable(message) => Some(message.into()),
                LocalScreenshot::Ready(target) => {
                    let (path, body) = match action {
                        ScreenshotHotkeyAction::Take => ("/api/screenshots/take", Some(json!({}))),
                        ScreenshotHotkeyAction::Prompt => (
                            "/api/screenshots/prompt",
                            target.map(|target| serde_json::to_value(target).expect("serializable screenshot target")),
                        ),
                        ScreenshotHotkeyAction::Clear => ("/api/screenshots/clear", Some(json!({}))),
                    };
                    Some(Self::screenshot_message(self.request(Method::POST, path, body, false)))
                }
            },
        };
        Update::Screenshot { release, message }
    }

    fn screenshot_message(result: Result<ScreenshotState, Failure>) -> String {
        match result {
            Ok(state) => format!(
                "Screenshots: {} Armed · {} Archived{} · {}",
                state.armed.len(), state.archived_count,
                state.pending_prompt.map(|id| format!(" · prompt {id} unconfirmed")).unwrap_or_default(),
                state.directory,
            ),
            Err(error) => format!("Screenshots: {}{}", error.message, if error.uncertain {
                " Read Screenshots state before another prompt; no retry was made."
            } else { "" }),
        }
    }

    fn snapshot(&self) -> Update {
        Update::Snapshot(
            self.get("/api/tasks").map_err(|error| error.message),
            self.get("/api/queue").map_err(|error| error.message),
        )
    }

    fn project_activity(&mut self, projects: Vec<Project>) -> super::interventions::Activity {
        self.project_id = None;
        let questions = self
            .get::<QuestionList>("/api/questions")
            .map(|list| list.questions)
            .map_err(|error| error.message);
        let snapshots = (|| {
            let mut states = Vec::with_capacity(projects.len());
            for project in projects {
                self.project_id = Some(project.id);
                let queue = self.get("/api/queue")?;
                let tasks: TaskList = self.get("/api/tasks")?;
                let generations = self.get("/api/connection-generations")?;
                let decisions = self.get("/api/connection-decisions")?;
                states.push(super::interventions::ActivitySnapshot {
                    project,
                    queue,
                    tasks: tasks.tasks,
                    managed_agents: tasks.managed_agents,
                    task_numbers: Vec::new(),
                    generations,
                    decisions,
                });
            }
            Ok(states)
        })()
        .map_err(|error: Failure| error.message);
        super::interventions::Activity {
            snapshots,
            questions,
        }
    }

    fn intervention(&self, id: uuid::Uuid, answer: &QuestionAnswer) -> Result<Question, Failure> {
        let path = format!("/api/questions/{id}");
        let current: Question = self.get(&path)?;
        if current.status != QuestionStatus::Pending {
            return Ok(current);
        }
        let body = serde_json::to_value(answer).map_err(|error| Failure {
            message: format!("Cannot encode answer: {error}"),
            uncertain: false,
        })?;
        match self.request(Method::POST, &format!("{path}/answer"), Some(body), false) {
            Ok(question) => Ok(question),
            Err(failure) => {
                // An answer elsewhere may win between the GET and POST; reconcile only
                // this immutable ID and never resubmit against a replacement request.
                if let Ok(question) = self.get::<Question>(&path)
                    && question.status != QuestionStatus::Pending
                {
                    return Ok(question);
                }
                Err(failure)
            }
        }
    }

    fn project_scoped_path(path: &str) -> bool {
        let bare = path.split('?').next().unwrap_or(path);
        matches!(
            bare,
            "/api/queue"
                | "/api/hierarchy"
                | "/api/hierarchy/tabs"
                | "/api/hierarchy/agents"
                | "/api/spaces"
                | "/api/models"
                | "/api/project-native-source"
                | "/api/tasks"
                | "/api/task-lists"
                | "/api/connections"
                | "/api/connection-decisions"
                | "/api/connection-generations"
        ) || bare.starts_with("/api/tasks/")
            || bare.starts_with("/api/connections/")
            || bare.starts_with("/api/connection-decisions/")
            || bare.starts_with("/api/connection-generations/")
            || bare.starts_with("/api/hierarchy/agents/")
    }

    fn scoped_url(&self, path: &str) -> String {
        match self.project_id.filter(|_| Self::project_scoped_path(path)) {
            Some(id) => format!(
                "{}{}{}project_id={id}",
                self.base,
                path,
                if path.contains('?') { "&" } else { "?" }
            ),
            None => format!("{}{path}", self.base),
        }
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Failure> {
        self.request(Method::GET, path, None, false)
    }

    fn clean_completed(
        &self,
        project: uuid::Uuid,
    ) -> Result<herdr_trackr::types::CleanupCompletedResponse, Failure> {
        if self.project_id != Some(project) {
            return Err(Failure {
                message: "Clean-up project changed; no tasks were deleted.".into(),
                uncertain: false,
            });
        }
        self.request(Method::DELETE, "/api/tasks/completed", None, false)
    }

    fn native_agent(
        &self,
        project: uuid::Uuid,
        request: super::roster::NativeRequest,
    ) -> Result<HerdrHierarchy, Failure> {
        if self.project_id != Some(project) {
            return Err(Failure {
                message: "The selected project changed. Reopen the native agent from its project."
                    .into(),
                uncertain: false,
            });
        }
        let mut url = reqwest::Url::parse("http://localhost/api/hierarchy/agents/")
            .expect("native agent URL");
        let (method, body) = match request {
            super::roster::NativeRequest::Edit(id, update) => {
                url.path_segments_mut()
                    .expect("hierarchy path")
                    .pop_if_empty()
                    .push(&id);
                (
                    Method::PUT,
                    Some(serde_json::to_value(update).expect("native name update")),
                )
            }
            super::roster::NativeRequest::Focus(_, id, target) => {
                url.path_segments_mut()
                    .expect("hierarchy path")
                    .pop_if_empty()
                    .push(&id)
                    .push("focus");
                (Method::POST, Some(serde_json::to_value(target).expect("native focus target")))
            }
            super::roster::NativeRequest::Delete(id, target, occupancy) => {
                url.path_segments_mut()
                    .expect("hierarchy path")
                    .pop_if_empty()
                    .push(&id);
                url.query_pairs_mut()
                    .append_pair("workspace_id", &target.workspace_id)
                    .append_pair("tab_id", &target.tab_id)
                    .append_pair("expected_name", &target.expected_name);
                url.query_pairs_mut().append_pair("expected_occupancy_id", &occupancy.to_string());
                (Method::DELETE, None)
            }
        };
        let path = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        self.request(method, &path, body, true)
    }

    fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        hierarchy_write: bool,
    ) -> Result<T, Failure> {
        self.require_project_scope(path)?;
        self.request_at(method, path, self.scoped_url(path), body, hierarchy_write)
    }

    fn request_at<T: DeserializeOwned>(
        &self, method: Method, path: &str, url: String, body: Option<Value>, hierarchy_write: bool,
    ) -> Result<T, Failure> {
        let writing = method != Method::GET;
        let mut request = self.client.request(method, url);
        // The scoped OMP catalog command alone can take 15 seconds, in
        // addition to source resolution. It runs on a dedicated read worker.
        if path == "/api/models" {
            request = request.timeout(Duration::from_secs(60));
        }
        if hierarchy_write
            || writing
                && (path == "/api/tasks"
                    || path.starts_with("/api/tasks/")
                    || path == "/api/managed-agents"
                    || path == "/api/queue"
                    || path == "/api/projects"
                    || path.starts_with("/api/projects/")
                    || path == "/api/project-load"
                    || path.starts_with("/api/screenshots/")
                    || path.starts_with("/api/managed-agents/"))
        {
            request = request.timeout(Duration::from_secs(120));
        }
        if path.starts_with("/api/project-saves?") {
            request = request.timeout(Duration::from_secs(60));
        }
        if path == "/api/task-lists" {
            request = request.timeout(Duration::from_secs(30 * 60));
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().map_err(|error| Failure {
            message: if error.is_timeout() {
                "The backend did not respond in time.".into()
            } else {
                "Could not reach the backend.".into()
            },
            uncertain: writing && !error.is_connect(),
        })?;
        let status = response.status();
        let bytes = response.bytes().map_err(|_| Failure {
            message: "Could not read the backend response.".into(),
            uncertain: writing,
        })?;
        if !status.is_success() {
            let detail = serde_json::from_slice::<Value>(&bytes).ok();
            let message = detail
                .as_ref()
                .and_then(|value| value.get("detail"))
                .and_then(|value| {
                    value
                        .as_str()
                        .or_else(|| value.get("message").and_then(Value::as_str))
                })
                .map(str::to_owned)
                .unwrap_or_else(|| format!("The backend rejected the request ({status})."));
            return Err(Failure {
                message,
                // A received planner rejection confirms no generated tasks, but admission
                // may already have saved goals. The form requires a fresh goals read.
                uncertain: path != "/api/task-lists" && writing && !status.is_client_error(),
            });
        }
        serde_json::from_slice(&bytes).map_err(|_| Failure {
            message: "The backend returned an invalid response.".into(),
            uncertain: writing,
        })
    }

    fn require_project_scope(&self, path: &str) -> Result<(), Failure> {
        if self.project_id.is_none() && Self::project_scoped_path(path) {
            return Err(Failure {
                message: "Wait for workspace creation to be confirmed, or select an existing workspace before submitting work.".into(),
                uncertain: false,
            });
        }
        Ok(())
    }

    fn delete(&self, path: &str) -> Result<(), Failure> {
        self.require_project_scope(path)?;
        let response = self
            .client
            .delete(self.scoped_url(path))
            .timeout(Duration::from_secs(
                if path.starts_with("/api/tasks/") || path.starts_with("/api/managed-agents/") {
                    120
                } else {
                    60
                },
            ))
            .send()
            .map_err(|error| Failure {
                message: "Could not complete deletion.".into(),
                uncertain: !error.is_connect(),
            })?;
        if response.status().is_success() {
            return Ok(());
        }
        let status = response.status();
        let payload = response.json::<Value>().unwrap_or(Value::Null);
        let message = payload
            .pointer("/detail/message")
            .and_then(Value::as_str)
            .or_else(|| payload.get("detail").and_then(Value::as_str))
            .unwrap_or("The backend rejected deletion.")
            .to_owned();
        Err(Failure {
            message,
            uncertain: status.is_server_error(),
        })
    }

    fn save(&self, form: &mut Form) -> Result<Task, Failure> {
        if form.uncertain {
            return Err(Failure {
                message:
                    "A previous save has an unknown outcome. Cancel and refresh before saving again."
                        .into(),
                uncertain: true,
            });
        }
        let result = self.save_inner(form);
        if result.as_ref().is_err_and(|error| error.uncertain) {
            form.uncertain = true;
        }
        result
    }

    fn generate_list(&self, form: &mut Form) -> Result<TaskList, Failure> {
        if form.uncertain {
            return Err(Failure {
                message: "A previous list request has an unknown outcome. Cancel and refresh before creating another list.".into(),
                uncertain: true,
            });
        }
        let result = self.generate_list_inner(form);
        if result.as_ref().is_err_and(|error| error.uncertain) {
            form.uncertain = true;
        }
        result
    }

    fn validate_form(form: &Form) -> Result<(), Failure> {
        form.validation().map_or(Ok(()), |error| {
            Err(Failure {
                message: error.into(),
                uncertain: false,
            })
        })
    }

    fn prepare_context(&self, form: &mut Form) -> Result<(), Failure> {
        Self::validate_form(form)?;
        if form.requires_target() {
            // Refresh without changing the exact target retained by the draft.
            form.hierarchy = self.get("/api/hierarchy")?;
            Self::validate_form(form)?;
        }
        Ok(())
    }

    fn save_inner(&self, form: &mut Form) -> Result<Task, Failure> {
        self.prepare_context(form)?;
        let task_config = match form.task_kind {
            TaskKind::AgenticLoop => Some(TaskConfig::AgenticLoop {
                loop_pattern: form.loop_pattern,
                end_condition: form.end_condition.text.trim().to_owned(),
                time_limit_minutes: form.time_limit_minutes,
                max_iterations: form.max_iterations,
                poll_interval_seconds: (form.loop_pattern
                    == herdr_trackr::types::AgenticLoopPattern::Monitor)
                    .then_some(form.poll_interval_seconds),
                verification_command: (form.loop_pattern
                    == herdr_trackr::types::AgenticLoopPattern::VerifyRepair)
                    .then(|| form.verification_command.text.trim().to_owned()),
                verification_timeout_seconds: (form.loop_pattern
                    == herdr_trackr::types::AgenticLoopPattern::VerifyRepair)
                    .then_some(form.verification_timeout_seconds),
                fallback_agent: (form.loop_pattern
                    == herdr_trackr::types::AgenticLoopPattern::EscalationFallback)
                    .then_some(form.fallback_agent),
                fallback_model: (form.loop_pattern
                    == herdr_trackr::types::AgenticLoopPattern::EscalationFallback)
                    .then(|| form.fallback_model.clone())
                    .flatten(),
                escalate_after_iterations: (form.loop_pattern
                    == herdr_trackr::types::AgenticLoopPattern::EscalationFallback)
                    .then_some(form.escalate_after_iterations),
            }),
            TaskKind::AskUser => {
                let agent_id = form.agent_id().ok_or_else(|| Failure {
                    message: "A Ask User agent is required.".into(),
                    uncertain: false,
                })?;
                let agent_name = form
                    .hierarchy
                    .agents
                    .iter()
                    .find(|agent| agent.id == agent_id)
                    .map(|agent| agent.name.clone())
                    .ok_or_else(|| Failure {
                        message: "The selected Ask User agent is unavailable.".into(),
                        uncertain: false,
                    })?;
                Some(TaskConfig::AskUser {
                    tab_id: form.tab_id().unwrap_or_default().to_owned(),
                    agent_id: agent_id.to_owned(),
                    agent_name,
                })
            }
            TaskKind::Standard if form.has_checklist() => Some(
                TaskConfig::TodoList {
                    phases: form.todo_phases(),
                }
                .normalize()
                .map_err(|error| Failure {
                    message: error.to_string(),
                    uncertain: false,
                })?,
            ),
            TaskKind::Standard if form.has_subagents() => Some(TaskConfig::Subagents {
                agents: form.subagents(),
            }),
            _ => None,
        };
        let mut body = json!({
            "title": form.title.text,
            "description": form.description.expanded_text(),
        });
        let model = form.uses_model().then_some(form.model.as_deref()).flatten();
        let assignment = form.assignment();
        let base = form.edit_base.as_ref();
        if let Some(base) = base {
            body["expected_content_sha256"] = json!(base.content_digest);
        }
        if base.is_none_or(|base| base.images_digest != herdr_trackr::types::task_images_sha256(&form.images)) {
            body["images"] = json!(form.images);
        }
        let kind_changed = base.is_none_or(|base| base.kind != form.task_kind);
        if kind_changed {
            body["task_kind"] = json!(form.task_kind);
        }
        if kind_changed || base.is_some_and(|base| base.config != task_config) {
            body["task_config"] = json!(task_config);
        }
        if base.is_none_or(|base| base.trigger != form.trigger_mode) {
            body["trigger_mode"] = json!(form.trigger_mode);
        }
        if kind_changed || base.is_some_and(|base| base.agent != assignment) {
            body["agent_id"] = json!(assignment);
            body["model"] = json!(model);
        } else if assignment.is_none() && form.uses_model() && base.is_some_and(|base| base.model.as_deref() != model) {
            body["model"] = json!(model);
        }
        if form.task_id.is_none() || form.prerequisites_edited {
            body["prerequisite_ids"] = json!(form.prerequisite_ids);
        }
        // Workspace and cwd are inherited exclusively by the backend from the project.
        if let Some(id) = &form.task_id {
            self.request(
                Method::PATCH,
                &format!("/api/tasks/{id}"),
                Some(body),
                false,
            )
        } else {
            self.request(Method::POST, "/api/tasks", Some(body), false)
        }
    }

    fn generate_list_inner(&self, form: &mut Form) -> Result<TaskList, Failure> {
        let Some(draft) = form.goals.as_deref() else {
            return Err(Failure { message: "No Orchestrate draft is open.".into(), uncertain: false });
        };
        if self.project_id != Some(draft.project_id) {
            return Err(Failure { message: "Workspace changed. Your goals draft was not submitted.".into(), uncertain: false });
        }
        self.prepare_context(form)?;
        let ask_user_target = if form.requires_target() {
            let agent_id = form.agent_id().ok_or_else(|| Failure {
                message: "An Ask User target is required.".into(),
                uncertain: false,
            })?;
            let agent = form
                .hierarchy
                .agents
                .iter()
                .find(|agent| agent.id == agent_id)
                .ok_or_else(|| Failure {
                    message: "The selected Ask User target is unavailable.".into(),
                    uncertain: false,
                })?;
            Some(json!({
                "tab_id": form.tab_id(),
                "agent_id": agent.id,
                "agent_name": agent.name,
            }))
        } else {
            None
        };
        let goals = form.goals.as_mut().expect("Orchestrate draft checked above");
        let super::form::GoalsBase::Ready(revision) = goals.base else {
            return Err(Failure { message: "Read current workspace goals before orchestrating.".into(), uncertain: false });
        };
        // The response returns tasks, not a new goals revision. Even a planning
        // failure can follow a successful goals write. Never silently rebase.
        goals.base = super::form::GoalsBase::Reopen;
        self.request(
            Method::POST,
            "/api/task-lists",
            Some(json!({
                "goals": goals.input.text,
                "expected_goals_revision": revision,
                "model": form.model,
                "usage_policy": form.usage_policy,
                "task_type_preferences": form.task_type_preferences,
                "ask_user_target": ask_user_target,
            })),
            false,
        ).map_err(|mut error| {
            error.message.push_str(" Draft kept. Copy it before reopening Orchestrate to read the current goals.");
            error
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{form::Field, input::Input};
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        time::Instant,
    };

    #[test]
    fn project_cleanup_waits_for_its_confirmed_lifecycle_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = Api {
            client: Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            base: format!("http://{}", listener.local_addr().unwrap()),
            project_id: None,
        };
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                header.push(byte[0]);
            }
            thread::sleep(Duration::from_millis(5250));
            let body = r#"{"accepted":true}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let result = api.request::<Value>(
            Method::DELETE,
            "/api/projects/00000000-0000-4000-8000-000000000001",
            None,
            false,
        );
        server.join().unwrap();
        assert_eq!(result.unwrap()["accepted"], true);
    }

    #[test]
    fn background_activity_and_membership_watch_do_not_block_explicit_playback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let accept = || {
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => return stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "HTTP request was not dispatched");
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("{error}"),
                    }
                }
            };
            let request = |stream: &mut std::net::TcpStream| {
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    header.push(byte[0]);
                }
                let header = String::from_utf8(header).unwrap();
                let length = header
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                let mut body = vec![0; length];
                stream.read_exact(&mut body).unwrap();
                (header.lines().next().unwrap().to_owned(), body)
            };
            let respond = |stream: &mut std::net::TcpStream, body: String| {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                ).unwrap();
            };
            let mut watch = None;
            let mut activity = None;
            while watch.is_none() || activity.is_none() {
                let mut stream = accept();
                match request(&mut stream).0.as_str() {
                    "GET /api/project-changes HTTP/1.1" => watch = Some(stream),
                    "GET /api/projects/00000000-0000-0000-0000-000000000001/goals/review HTTP/1.1" => {
                        respond(&mut stream, json!({
                            "revision": 11, "decision_required": true, "reason": "Goals are not actionable."
                        }).to_string());
                    }
                    "GET /api/questions HTTP/1.1" => activity = Some(stream),
                    path => panic!("unexpected background read: {path}"),
                }
            }
            let mut activity = activity.unwrap();
            held_tx.send(()).unwrap();
            let mut action = accept();
            let (path, body) = request(&mut action);
            assert_eq!(
                path,
                "POST /api/queue?project_id=00000000-0000-0000-0000-000000000001 HTTP/1.1"
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                json!({"playing": false})
            );
            respond(
                &mut action,
                serde_json::to_string(&QueueState::default()).unwrap(),
            );
            release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            respond(&mut activity, json!({"questions": []}).to_string());
            watch.unwrap()
        });
        let (work, _, updates) = worker(base).unwrap();
        let project = uuid::Uuid::from_u128(1);
        work.send(Work::ProjectScope(Some(project), 1)).unwrap();
        work.send(Work::ProjectActivity(1, Vec::new())).unwrap();
        held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(updates.recv_timeout(Duration::from_secs(2)),
            Ok(Update::ProjectRead(id, 1, update)) if id == project
                && matches!(&*update, Update::GoalsReview(id, Ok(review)) if *id == project
                    && review.revision == 11 && review.decision_required)));
        work.send(Work::Playback(false)).unwrap();
        let playback = updates.recv_timeout(Duration::from_secs(2));
        release_tx.send(()).unwrap();
        let _watch = server.join().unwrap();
        assert!(
            matches!(playback, Ok(Update::Scoped(_, update)) if matches!(&*update, Update::Playback(Ok(queue)) if !queue.playing))
        );
        assert!(matches!(
            updates.recv_timeout(Duration::from_secs(3)),
            Ok(Update::ProjectActivity(1, activity))
                if activity.questions.is_ok() && activity.snapshots.is_ok()
        ));
    }

    #[test]
    fn navigation_reads_bypass_a_slow_project_and_queued_writes_keep_their_owner() {
        let first = uuid::Uuid::from_u128(11);
        let second = uuid::Uuid::from_u128(12);
        let task_id = uuid::Uuid::from_u128(13);
        let question_id = uuid::Uuid::from_u128(14);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let accept = || {
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => return stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "missing scoped HTTP request");
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("{error}"),
                    }
                }
            };
            let request = |stream: &mut std::net::TcpStream| {
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    header.push(byte[0]);
                }
                let header = String::from_utf8(header).unwrap();
                let length = header
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                let mut body = vec![0; length];
                stream.read_exact(&mut body).unwrap();
                (header.lines().next().unwrap().to_owned(), body)
            };
            let respond = |stream: &mut std::net::TcpStream, value: Value| {
                let body = value.to_string();
                write!(stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                ).unwrap();
            };
            let tasks = json!({"ordering_version": 0, "tasks": [], "afk_deletions": []});
            let queue = serde_json::to_value(QueueState::default()).unwrap();
            let question = json!({
                "id": question_id, "project_id": first,
                "source": {"kind":"omp", "session_id":"s", "tool_call_id":"call"},
                "title":"Question", "intent":"Choose", "questions":[], "choices":[],
                "status":"pending", "answer":null, "error":null,
            });
            let mut watch = None;
            let mut held = None;
            while watch.is_none() || held.is_none() {
                let mut stream = accept();
                let path = request(&mut stream).0;
                if path == "GET /api/project-changes HTTP/1.1" {
                    watch = Some(stream);
                } else {
                    assert_eq!(path, format!("GET /api/tasks?project_id={first} HTTP/1.1"));
                    held = Some(stream);
                }
            }
            let mut held = held.unwrap();
            held_tx.send(()).unwrap();
            let mut writes = Vec::new();
            for _ in 0..8 {
                let mut stream = accept();
                let (path, body) = request(&mut stream);
                if path == format!("GET /api/tasks?project_id={second} HTTP/1.1") {
                    respond(&mut stream, tasks.clone());
                } else if path == format!("GET /api/queue?project_id={second} HTTP/1.1") {
                    respond(&mut stream, queue.clone());
                } else if path == format!("GET /api/projects/{second}/todo-lists HTTP/1.1") {
                    respond(&mut stream, json!({"lists":[]}));
                } else if path == format!("DELETE /api/tasks/{task_id}?project_id={first} HTTP/1.1")
                {
                    writes.push(path);
                    respond(&mut stream, Value::Null);
                } else if path == format!("POST /api/queue?project_id={second} HTTP/1.1") {
                    assert_eq!(
                        serde_json::from_slice::<Value>(&body).unwrap(),
                        json!({"playing":true})
                    );
                    writes.push(path);
                    respond(&mut stream, queue.clone());
                } else if path == format!("POST /api/projects/{first}/todo-bindings HTTP/1.1") {
                    writes.push(path);
                    respond(&mut stream, json!({}));
                } else if path == format!("GET /api/questions/{question_id} HTTP/1.1") {
                    respond(&mut stream, question.clone());
                } else if path == format!("POST /api/questions/{question_id}/answer HTTP/1.1") {
                    assert_eq!(
                        serde_json::from_slice::<Value>(&body).unwrap(),
                        json!({"kind":"chat"})
                    );
                    writes.push(path);
                    let mut answered = question.clone();
                    answered["status"] = json!("answered");
                    answered["answer"] = json!({"kind":"chat"});
                    respond(&mut stream, answered);
                } else {
                    panic!("request was retargeted: {path}");
                }
            }
            release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            respond(&mut held, tasks);
            let mut stream = accept();
            assert_eq!(
                request(&mut stream).0,
                format!("GET /api/queue?project_id={first} HTTP/1.1")
            );
            respond(&mut stream, queue);
            let mut stream = accept();
            assert_eq!(
                request(&mut stream).0,
                format!("GET /api/projects/{first}/todo-lists HTTP/1.1")
            );
            respond(&mut stream, json!({"lists":[]}));
            (writes, watch.unwrap())
        });
        let (work, _, updates) = worker(base).unwrap();
        work.send(Work::ProjectScope(Some(first), 1)).unwrap();
        work.send(Work::LoadBoard).unwrap();
        held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        work.send(Work::Delete(task_id.to_string())).unwrap();
        work.send(Work::ProjectScope(Some(second), 2)).unwrap();
        work.send(Work::LoadBoard).unwrap();
        work.send(Work::Playback(true)).unwrap();
        work.send(Work::Todo(super::super::todos::Request {
            project: first,
            purpose: super::super::todos::Purpose::Mutation(None),
            method: Method::POST,
            path: format!("/api/projects/{first}/todo-bindings"),
            body: Some(json!({})),
        }))
        .unwrap();
        work.send(Work::Intervention(super::super::interventions::Request {
            serial: 1,
            key: question_id,
            answer: QuestionAnswer::Chat,
        }))
        .unwrap();
        let mut loaded_second = false;
        let mut loaded_todos = false;
        for _ in 0..6 {
            match updates.recv_timeout(Duration::from_secs(3)).unwrap() {
                Update::ProjectRead(id, 2, update) if id == second => match *update {
                    Update::Snapshot(Ok(_), Ok(_)) => loaded_second = true,
                    Update::NativeTodos(Ok(_)) => loaded_todos = true,
                    _ => panic!("selected project read failed"),
                },
                Update::Scoped(id, update) if id == first => {
                    assert!(matches!(*update, Update::Deleted(_, Ok(()))));
                }
                Update::Scoped(id, update) if id == second => {
                    assert!(matches!(*update, Update::Playback(Ok(_))));
                }
                Update::Todo(response) => {
                    assert_eq!(response.project, first);
                    assert!(response.result.is_ok());
                }
                Update::Intervention(response) => {
                    assert_eq!(response.key, question_id);
                    assert!(response.result.is_ok());
                }
                _ => panic!("unexpected update before releasing the old read"),
            }
        }
        assert!(
            loaded_second && loaded_todos,
            "the selected board must load while the old project is blocked"
        );
        release_tx.send(()).unwrap();
        let (writes, _watch) = server.join().unwrap();
        assert_eq!(
            writes,
            vec![
                format!("DELETE /api/tasks/{task_id}?project_id={first} HTTP/1.1"),
                format!("POST /api/queue?project_id={second} HTTP/1.1"),
                format!("POST /api/projects/{first}/todo-bindings HTTP/1.1"),
                format!("POST /api/questions/{question_id}/answer HTTP/1.1"),
            ]
        );
    }

    struct Response {
        request: &'static str,
        status: &'static str,
        body: String,
    }

    fn response(request: &'static str, status: &'static str, body: Value) -> Response {
        Response {
            request,
            status,
            body: body.to_string(),
        }
    }

    fn server(responses: Vec<Response>) -> (Api, thread::JoinHandle<Vec<Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut bodies = Vec::new();
            for response in responses {
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                Instant::now() < deadline,
                                "Missing request: {}",
                                response.request
                            );
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    header.push(byte[0]);
                }
                let header = String::from_utf8(header).unwrap();
                let (method, path) = response.request.split_once(' ').unwrap();
                let expected = if Api::project_scoped_path(path) {
                    format!(
                        "{method} {path}{}project_id=00000000-0000-0000-0000-000000000001 HTTP/1.1",
                        if path.contains('?') { "&" } else { "?" },
                    )
                } else {
                    format!("{} HTTP/1.1", response.request)
                };
                assert_eq!(header.lines().next().unwrap(), expected);
                let length = header
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                let mut body = vec![0; length];
                stream.read_exact(&mut body).unwrap();
                bodies.push(if body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body).unwrap()
                });
                write!(stream, "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.status, response.body.len(), response.body).unwrap();
            }
            bodies
        });
        let api = Api {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap(),
            base,
            project_id: Some(uuid::Uuid::from_u128(1)),
        };
        (api, server)
    }

    #[test]
    fn blocked_screenshot_forwarding_leaves_input_live_and_keeps_queued_authority() {
        use super::super::{DashboardView, KanbanAgent, tests::app};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use std::sync::OnceLock;

        static FORWARD: OnceLock<(Sender<ScreenshotHotkeyAction>, Mutex<Receiver<()>>)> = OnceLock::new();
        fn forward(action: ScreenshotHotkeyAction) -> anyhow::Result<bool> {
            let (started, gate) = FORWARD.get().unwrap();
            started.send(action).unwrap();
            match action {
                ScreenshotHotkeyAction::Prompt => {
                    gate.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(false)
                }
                ScreenshotHotkeyAction::Take => Ok(true),
                ScreenshotHotkeyAction::Clear => anyhow::bail!("disposable helper rejected Clear"),
            }
        }

        let (started, actions) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        FORWARD.set((started, Mutex::new(gate))).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let (work, _, updates) = worker(format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let accept = || {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                        break stream;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "missing screenshot fixture request");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        };
        let (mut app, _requests) = app(false);
        app.form = None;
        app.work = work;
        app.forward_screenshot = forward;
        let project = app.project_id.unwrap();
        let owner = uuid::Uuid::from_u128(16);
        app.kanban_agent = Some(KanbanAgent::Managed(owner));
        app.work.send(Work::ProjectScope(Some(project), 0)).unwrap();
        let _watch = accept(); // Independent, held open: no competing watch updates.
        let hotkey = |code| KeyEvent::new(KeyCode::Char(code), KeyModifiers::ALT | KeyModifiers::SHIFT);
        assert!(!app.key(hotkey('x')));
        let wait = Duration::from_secs(3);
        assert_eq!(actions.recv_timeout(wait).unwrap().code(), ScreenshotHotkeyAction::Prompt.code());
        assert!(app.screenshot_busy);
        let next = uuid::Uuid::from_u128(17);
        app.project_id = Some(next);
        app.kanban_agent = Some(KanbanAgent::Managed(uuid::Uuid::from_u128(18)));
        app.work.send(Work::ProjectScope(Some(next), 1)).unwrap();
        let switch = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE);
        assert!(!app.key(switch));
        assert_eq!(app.dashboard_view, DashboardView::Dag);
        assert!(!app.key(switch));
        assert_eq!(app.dashboard_view, DashboardView::Kanban);
        assert!(!app.key(hotkey('z')));
        assert!(!app.key(hotkey('c')));
        assert!(actions.try_recv().is_err(), "forwarding must stay ordered behind the held action");
        release.send(()).unwrap();

        let mut prompt = accept();
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            prompt.read_exact(&mut byte).unwrap();
            header.push(byte[0]);
        }
        let header = String::from_utf8(header).unwrap();
        assert_eq!(header.lines().next(), Some("POST /api/screenshots/prompt HTTP/1.1"));
        let length = header.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse().unwrap())
        }).unwrap();
        let mut body = vec![0; length];
        prompt.read_exact(&mut body).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"project_id": project, "owner": {"kind": "managed", "id": owner}}));
        let state = json!({"directory":"/disposable","armed":[],"archived_count":1,"pending_prompt":null}).to_string();
        write!(prompt, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{state}", state.len()).unwrap();

        assert_eq!(actions.recv_timeout(wait).unwrap().code(), ScreenshotHotkeyAction::Take.code());
        assert_eq!(actions.recv_timeout(wait).unwrap().code(), ScreenshotHotkeyAction::Clear.code());
        for (release, phrase) in [(true, "1 Archived"), (false, "active Trace Helper"), (false, "rejected Clear")] {
            let Update::Screenshot { release: observed, message: Some(message) } = updates.recv_timeout(wait).unwrap() else {
                panic!("expected unscoped screenshot result");
            };
            assert_eq!(observed, release);
            assert!(message.contains(phrase), "{message}");
        }
        assert!(actions.try_recv().is_err());
        assert!(matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
    }

    #[test]
    fn clean_completed_sends_one_bodyless_project_scoped_request() {
        let id = uuid::Uuid::from_u128(7);
        let project = uuid::Uuid::from_u128(1);
        let (api, server) = server(vec![response(
            "DELETE /api/tasks/completed",
            "200 OK",
            json!({"deleted_ids": [id]}),
        )]);
        assert!(api.clean_completed(uuid::Uuid::from_u128(2)).is_err());
        assert_eq!(api.clean_completed(project).unwrap().deleted_ids, [id]);
        assert_eq!(server.join().unwrap(), [Value::Null]);
    }

    #[test]
    fn unconfirmed_workspace_cannot_fall_back_to_the_servers_selected_project() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let api = Api {
            client: Client::new(),
            base: format!("http://{}", listener.local_addr().unwrap()),
            project_id: None,
        };
        let failure = api
            .request::<Value>(Method::POST, "/api/tasks", Some(json!({})), false)
            .unwrap_err();
        assert!(!failure.uncertain);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn create_posts_only_the_operation_and_optional_name_without_a_source() {
        let operation_id = uuid::Uuid::from_u128(45);
        for name in [None, Some("Design")] {
            let (mut api, server) = server(vec![response("POST /api/projects", "409 Conflict", json!({"detail":"Rejected"}))]);
            api.project_id = None;
            let failure = api.create_project(CreateProject { name: name.map(str::to_owned), operation_id }).unwrap_err();
            assert!(!failure.uncertain);
            let expected = match name {
                Some(name) => json!({"name": name, "operation_id": operation_id}),
                None => json!({"operation_id": operation_id}),
            };
            assert_eq!(server.join().unwrap(), [expected]);
        }
    }

    #[test]
    fn native_routes_include_selected_project_and_never_use_selection_for_creation() {
        let api = Api { base: "http://fixture".into(), client: Client::new(), project_id: Some(uuid::Uuid::from_u128(81)) };
        for path in ["/api/project-native-source", "/api/hierarchy", "/api/hierarchy/tabs", "/api/hierarchy/agents", "/api/spaces", "/api/models"] {
            assert_eq!(api.scoped_url(path), format!("http://fixture{path}?project_id={}", api.project_id.unwrap()));
        }
        assert_eq!(api.scoped_url("/api/projects"), "http://fixture/api/projects");
    }

    #[test]
    fn native_mutations_encode_exact_opaque_identity_and_project_scope() {
        use herdr_trackr::types::{FocusNativeAgent, NativeAgentTarget, UpdateNativeAgent};
        let (api, server) = server(vec![
            response(
                "PUT /api/hierarchy/agents/pane%20%2F%3F%23%25",
                "200 OK",
                hierarchy(),
            ),
            response(
                "DELETE /api/hierarchy/agents/pane%20%2F%3F%23%25?workspace_id=workspace+%26&tab_id=tab%2F%3F&expected_name=Name+%26%3F&expected_occupancy_id=00000000-0000-0000-0000-00000000002a",
                "200 OK",
                hierarchy(),
            ),
            response(
                "POST /api/hierarchy/agents/pane%20%2F%3F%23%25/focus",
                "200 OK",
                hierarchy(),
            ),
        ]);
        let project = uuid::Uuid::from_u128(1);
        let renamed = api
            .native_agent(
                project,
                super::super::roster::NativeRequest::Edit(
                    "pane /?#%".into(),
                    UpdateNativeAgent {
                        workspace_id: "workspace &".into(),
                        tab_id: "tab/?".into(),
                        expected_name: "Name &?".into(),
                        expected_occupancy_id: uuid::Uuid::from_u128(42),
                        name: " Renamed ".into(),
                    },
                ),
            )
            .unwrap();
        assert_eq!(renamed.agents[0].id, "a-new");
        let deleted = api
            .native_agent(
                project,
                super::super::roster::NativeRequest::Delete(
                    "pane /?#%".into(),
                    NativeAgentTarget {
                        workspace_id: "workspace &".into(),
                        tab_id: "tab/?".into(),
                        expected_name: "Name &?".into(),
                    },
                    uuid::Uuid::from_u128(42),
                ),
            )
            .unwrap();
        assert_eq!(deleted.workspaces[0].id, "w-new");
        api.native_agent(
            project,
            super::super::roster::NativeRequest::Focus(7, "pane /?#%".into(), FocusNativeAgent {
                workspace_id: "workspace &".into(),
                tab_id: "tab/?".into(),
                expected_name: "Name &?".into(),
                expected_occupancy_id: uuid::Uuid::from_u128(42),
            }),
        ).unwrap();
        let bodies = server.join().unwrap();
        assert_eq!(
            bodies[0],
            json!({
                "workspace_id": "workspace &", "tab_id": "tab/?",
                "expected_name": "Name &?", "name": " Renamed ",
                "expected_occupancy_id": "00000000-0000-0000-0000-00000000002a",
            })
        );
        assert!(bodies[1].is_null());
        assert_eq!(bodies[2], json!({
            "workspace_id": "workspace &", "tab_id": "tab/?", "expected_name": "Name &?",
            "expected_occupancy_id": "00000000-0000-0000-0000-00000000002a",
        }));
    }

    #[test]
    fn native_mutation_cannot_retarget_a_new_selected_project() {
        use herdr_trackr::types::NativeAgentTarget;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let api = Api {
            client: Client::new(),
            base: format!("http://{}", listener.local_addr().unwrap()),
            project_id: Some(uuid::Uuid::from_u128(2)),
        };
        let failure = api
            .native_agent(
                uuid::Uuid::from_u128(1),
                super::super::roster::NativeRequest::Delete(
                    "pane".into(),
                    NativeAgentTarget {
                        workspace_id: "workspace".into(),
                        tab_id: "tab".into(),
                        expected_name: "Name".into(),
                    },
                    uuid::Uuid::from_u128(42),
                ),
            )
            .unwrap_err();
        assert!(!failure.uncertain);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    fn hierarchy() -> Value {
        json!({
            "workspaces": [{"id":"w-new","name":"Workspace","endpoint":"http://127.0.0.1:7777","server_incarnation":"test-incarnation"}],
            "tabs": [{"id":"t-new","workspace_id":"w-new","name":"Tab"}],
            "panes": [{"id":"p-new","workspace_id":"w-new","tab_id":"t-new","name":"Pane"}],
            "agents": [{"id":"a-new","workspace_id":"w-new","tab_id":"t-new","pane_id":"p-new","name":"agent"}]
        })
    }

    fn task() -> Value {
        json!({
            "id":"00000000-0000-0000-0000-000000000001",
            "title":"Task","description":"Draft description","model":"provider/old",
            "space_id":"w-new","space_name":"New space","task_kind":"standard",
            "task_config":null,"subtasks":[],"status":"todo","execution_state":"idle","execution_error":null,"execution_output":null
        })
    }

    fn project() -> Project {
        Project {
            max_agents: 16,
            id: uuid::Uuid::from_u128(1),
            name: "Project".into(),
            max_parallel_tasks: 1,
            workspace_binding: herdr_trackr::types::WorkspaceBinding {
                status: herdr_trackr::types::WorkspaceBindingStatus::Ready,
                workspace_id: Some("w-new".into()),
                cwd: Some("/project".into()),
                ..Default::default()
            },
        }
    }

    fn draft(edit: bool) -> Form {
        let mut saved: Task = serde_json::from_value(task()).unwrap();
        saved.space_id = None;
        saved.space_name = None;
        let mut form = Form::new(
            herdr_trackr::types::TaskKind::Standard,
            edit.then_some(&saved),
            saved.model.as_deref(),
            HerdrHierarchy::default(),
            &[],
        );
        form.title = Input::new("Task");
        form.description = Input::new("Draft description");
        form.inherit_project(Some(&project()));
        super::super::tests::assign_form_owner(&mut form);
        form
    }

    #[test]
    fn orchestrate_submits_exact_loaded_revision_and_never_rebases_after_conflict() {
        use super::super::form::GoalsBase;

        for text in ["", " \tShip 🎯\r\n "] {
            let project = project();
            let mut form = Form::new_orchestrate(
                project.id, uuid::Uuid::new_v4(), Some("provider/model"),
                serde_json::from_value(hierarchy()).unwrap(), &[], Default::default(), Default::default(),
            );
            form.inherit_project(Some(&project));
            let goals = form.goals.as_mut().unwrap();
            goals.base = GoalsBase::Ready(12);
            goals.input = Input::new(text);
            let (api, handle) = server(vec![
                response("GET /api/hierarchy", "200 OK", hierarchy()),
                response("POST /api/task-lists", "409 Conflict", json!({"detail":"Workspace goals changed."})),
            ]);
            let err = api.generate_list(&mut form).unwrap_err();
            assert!(err.message.contains("Workspace goals changed."));
            let bodies = handle.join().unwrap();
            let body = &bodies[1];
            assert_eq!(body["expected_goals_revision"], 12);
            assert_eq!(body["goals"], text);
            assert_eq!(body["model"], "provider/model");
            assert_eq!(body["ask_user_target"]["agent_id"], "a-new");
            assert!(body.get("title").is_none() && body.get("description").is_none());
            let goals = form.goals.as_ref().unwrap();
            assert_eq!(goals.base, GoalsBase::Reopen);
            assert_eq!(goals.input.text, text);
            assert!(!form.enabled(Field::Save));
        }
    }

    fn task_request(edit: bool) -> &'static str {
        if edit {
            "PATCH /api/tasks/00000000-0000-0000-0000-000000000001"
        } else {
            "POST /api/tasks"
        }
    }

    #[test]
    fn authoring_subagents_sends_only_the_selected_plan_and_can_explicitly_clear_it() {
        for edit in [false, true] {
            let mut form = draft(edit);
            form.change(Field::NativePlan, true, &[]);
            form.change(Field::NativePlan, true, &[]);
            assert!(form.has_subagents());
            for name in ["Inspect", "Verify"] {
                form.action(Field::SubagentAdd);
                assert!(form.input(Field::SubagentRole).unwrap().text.is_empty());
                for (field, text) in [(Field::SubagentName, name), (Field::SubagentRole, "custom-Role_2"), (Field::SubagentTask, "  check this\nline  ")] {
                    *form.input_mut(field).unwrap() = Input::new(text);
                }
            }
            let plan = json!({"type":"subagents","agents":[
                {"name":"Inspect","agent":"custom-Role_2","task":"check this\nline"},
                {"name":"Verify","agent":"custom-Role_2","task":"check this\nline"}
            ]});
            let mut saved = task();
            saved["task_config"] = plan.clone();
            let (api, handle) = server(vec![response(task_request(edit), "200 OK", saved)]);
            let returned = api.save(&mut form).unwrap_or_else(|e| panic!("{}", e.message));
            let bodies = handle.join().unwrap();
            assert_eq!(bodies[0]["task_config"], plan);
            assert!(bodies[0].get("subagents").is_none());
            let mut reopened = Form::new(TaskKind::Standard, Some(&returned), None, Default::default(), &[]);
            reopened.inherit_project(Some(&project()));
            assert!(reopened.has_subagents());
            reopened.change(Field::NativePlan, false, &[]);
            assert!(reopened.has_checklist());
            reopened.change(Field::NativePlan, true, &[]);
            assert_eq!(reopened.subagents(), form.subagents());
            reopened.action(Field::SubagentRemove);
            assert_eq!(reopened.subagents()[0].name, "Verify");
            reopened.action(Field::SubagentRemove);
            assert!(!reopened.has_subagents() && !reopened.has_checklist());
            let (api, handle) = server(vec![response(task_request(true), "200 OK", task())]);
            api.save(&mut reopened).unwrap_or_else(|e| panic!("{}", e.message));
            assert_eq!(handle.join().unwrap()[0]["task_config"], Value::Null);
        }
    }

    #[test]
    fn stale_native_title_edit_omits_execution_authority() {
        let template = draft(false);
        let mut original: Task = serde_json::from_value(task()).unwrap();
        original.agent_id = template.assignment();
        original.prerequisite_ids = vec![uuid::Uuid::from_u128(2)];
        let mut form = Form::new(TaskKind::Standard, Some(&original), original.model.as_deref(), Default::default(), &[]);
        form.inherit_project(Some(&project()));
        super::super::tests::assign_form_owner(&mut form);
        form.title = Input::new("Only title edited");
        form.merge_prerequisites(&[]);
        let (api, handle) = server(vec![response(task_request(true), "200 OK", task())]);
        api.save(&mut form).unwrap_or_else(|error| panic!("{}", error.message));
        let bodies = handle.join().unwrap();
        for field in ["agent_id", "model", "prerequisite_ids", "trigger_mode", "task_config", "task_kind", "images"] {
            assert!(bodies[0].get(field).is_none(), "stale {field} must not be overwritten");
        }
        assert_eq!(bodies[0]["expected_content_sha256"].as_str().unwrap().len(), 64);

        form.trigger_mode = herdr_trackr::types::TaskTriggerMode::ConnectionOnlyEntryFifoExit;
        let (api, handle) = server(vec![response(task_request(true), "200 OK", task())]);
        api.save(&mut form).unwrap_or_else(|error| panic!("{}", error.message));
        let bodies = handle.join().unwrap();
        assert_eq!(bodies[0]["trigger_mode"], "connection_only_entry_fifo_exit");
        assert!(bodies[0].get("agent_id").is_none());
    }

    #[test]
    fn prerequisite_choices_are_atomic_on_create_update_and_explicit_clear() {
        for edit in [false, true] {
            let mut prerequisite: Task = serde_json::from_value(task()).unwrap();
            prerequisite.id = uuid::Uuid::from_u128(2);
            let mut form = draft(edit);
            form.merge_prerequisites(&[prerequisite.clone()]);
            form.action(Field::TogglePrerequisite);
            let mut saved = task();
            saved["prerequisite_ids"] = json!([prerequisite.id]);
            let (api, handle) = server(vec![response(task_request(edit), "200 OK", saved)]);
            let returned = api
                .save(&mut form)
                .unwrap_or_else(|error| panic!("{}", error.message));
            assert_eq!(returned.prerequisite_ids, vec![prerequisite.id]);
            let bodies = handle.join().unwrap();
            assert_eq!(bodies[0]["prerequisite_ids"], json!([prerequisite.id]));
            assert!(bodies[0].get("blocked_by").is_none());

            form.task_id = Some(returned.id.to_string());
            form.action(Field::TogglePrerequisite);
            let (api, handle) = server(vec![response(task_request(true), "200 OK", task())]);
            api.save(&mut form)
                .unwrap_or_else(|error| panic!("{}", error.message));
            assert_eq!(handle.join().unwrap()[0]["prerequisite_ids"], json!([]));
        }
    }

    #[test]
    fn prompt_user_to_complete_task_save_needs_no_hierarchy_and_sends_no_execution_context() {
        let mut response_task = task();
        response_task["task_kind"] = json!("prompt_user_to_complete_task");
        response_task["model"] = Value::Null;
        response_task["space_id"] = Value::Null;
        response_task["space_name"] = Value::Null;
        let (api, server) = server(vec![response("POST /api/tasks", "200 OK", response_task)]);
        let mut form = Form::new(
            TaskKind::PromptUserToCompleteTask,
            None,
            None,
            HerdrHierarchy::default(),
            &[],
        );
        form.title = Input::new("Inspect the physical device");
        api.save(&mut form)
            .unwrap_or_else(|error| panic!("{}", error.message));
        let bodies = server.join().unwrap();
        assert_eq!(bodies[0]["model"], Value::Null);
        assert!(bodies[0].get("space_id").is_none());
        assert!(bodies[0].get("space_name").is_none());
        assert_eq!(bodies[0]["task_config"], Value::Null);
    }

    #[test]
    fn rejected_task_save_can_retry_without_losing_the_draft() {
        for edit in [false, true] {
            let responses = vec![
                response(
                    task_request(edit),
                    "409 Conflict",
                    json!({"detail":{"message":"Temporary task conflict."}}),
                ),
                response(task_request(edit), "200 OK", task()),
            ];
            let (api, server) = server(responses);
            let mut form = draft(edit);
            let first = api.save(&mut form).unwrap_err();
            assert!(!first.uncertain && !form.uncertain);
            form.title = Input::new("Revised task");
            api.save(&mut form)
                .unwrap_or_else(|error| panic!("{}", error.message));
            let bodies = server.join().unwrap();
            let submitted = bodies.last().unwrap();
            assert_eq!(submitted["title"], "Revised task");
            assert_eq!(submitted["description"], "Draft description");
            if edit {
                assert!(submitted.get("model").is_none(), "retain the server's latest model on a title-only edit");
            } else {
                assert_eq!(submitted["model"], "provider/old");
            }
            assert!(submitted.get("space_id").is_none());
            assert!(submitted.get("space_name").is_none());
            assert!(submitted.get("tab_id").is_none());
        }
    }

    #[test]
    fn ask_user_save_rejects_removed_or_reparented_targets_before_any_write() {
        for edit in [false, true] {
            for changed in [Field::Tab, Field::Agent] {
                for removed in [false, true] {
                    let mut fresh = hierarchy();
                    match (changed, removed) {
                        (Field::Tab, true) => fresh["tabs"] = json!([]),
                        (Field::Tab, false) => fresh["tabs"][0]["workspace_id"] = json!("other"),
                        (Field::Agent, true) => fresh["agents"] = json!([]),
                        (Field::Agent, false) => fresh["agents"][0]["tab_id"] = json!("other"),
                        _ => unreachable!(),
                    }
                    let (api, server) =
                        server(vec![response("GET /api/hierarchy", "200 OK", fresh)]);
                    let mut form = draft(edit);
                    form.task_kind = TaskKind::AskUser;
                    form.merge_hierarchy(serde_json::from_value(hierarchy()).unwrap());
                    let failure = api.save(&mut form).unwrap_err();
                    assert!(!failure.uncertain && !form.uncertain);
                    assert_eq!(form.tab_id(), Some("t-new"));
                    assert_eq!(form.agent_id(), Some("a-new"));
                    server.join().unwrap();
                }
            }
        }
    }

    #[test]
    fn failed_or_unreadable_task_write_responses_block_repeat_submission() {
        for edit in [false, true] {
            for status in ["200 OK", "500 Internal Server Error", "302 Found"] {
                let (api, server) = server(vec![Response {
                    request: task_request(edit),
                    status,
                    body: "not valid JSON".into(),
                }]);
                let mut form = draft(edit);
                assert!(api.save(&mut form).unwrap_err().uncertain);
                server.join().unwrap();
                assert!(form.uncertain);
                assert!(api.save(&mut form).unwrap_err().uncertain);
            }
        }
    }
    #[test]
    fn loop_save_serializes_only_the_selected_patterns_configuration() {
        let models = vec![
            Model {
                selector: "provider/root".into(),
                name: "Root".into(),
            },
            Model {
                selector: "provider/fallback".into(),
                name: "Fallback".into(),
            },
        ];
        let mut form = Form::new(
            TaskKind::AgenticLoop,
            None,
            None,
            HerdrHierarchy::default(),
            &models,
        );
        form.inherit_project(Some(&project()));
        form.title = Input::new("Repair the release");
        form.end_condition = Input::new("Verification succeeds");
        form.model = Some("provider/root".into());
        super::super::tests::assign_form_owner(&mut form);
        for _ in 0..5 {
            form.change(Field::LoopPattern, true, &models);
        }
        form.verification_command = Input::new("cargo test\n--workspace");
        form.verification_timeout_seconds = 120;

        let mut verify_response = task();
        verify_response["task_kind"] = json!("agentic_loop");
        verify_response["model"] = json!("provider/root");
        verify_response["task_config"] = json!({
            "type":"agentic_loop",
            "loop_pattern":"verify_repair",
            "end_condition":"Verification succeeds",
            "time_limit_minutes":60,
            "max_iterations":10,
            "poll_interval_seconds":null,
            "verification_command":"cargo test\n--workspace",
            "verification_timeout_seconds":120,
            "fallback_agent":null,
            "fallback_model":null,
            "escalate_after_iterations":null
        });
        let (api, verify_server) =
            server(vec![response("POST /api/tasks", "200 OK", verify_response)]);
        api.save(&mut form)
            .unwrap_or_else(|error| panic!("{}", error.message));
        let bodies = verify_server.join().unwrap();
        let config = &bodies[0]["task_config"];
        assert_eq!(config["verification_command"], "cargo test\n--workspace");
        assert_eq!(config["verification_timeout_seconds"], 120);
        assert_eq!(config["fallback_model"], Value::Null);

        form.change(Field::LoopPattern, true, &models);
        form.change(Field::LoopPattern, true, &models);
        form.fallback_agent = herdr_trackr::types::SpecialistAgent::Reviewer;
        form.fallback_model = Some("provider/fallback".into());
        form.escalate_after_iterations = 3;
        let mut fallback_response = task();
        fallback_response["task_kind"] = json!("agentic_loop");
        fallback_response["model"] = json!("provider/root");
        fallback_response["task_config"] = json!({
            "type":"agentic_loop",
            "loop_pattern":"escalation_fallback",
            "end_condition":"Verification succeeds",
            "time_limit_minutes":60,
            "max_iterations":10,
            "poll_interval_seconds":null,
            "verification_command":null,
            "verification_timeout_seconds":null,
            "fallback_agent":"reviewer",
            "fallback_model":"provider/fallback",
            "escalate_after_iterations":3
        });
        let (api, fallback_server) = server(vec![response(
            "POST /api/tasks",
            "200 OK",
            fallback_response,
        )]);
        api.save(&mut form)
            .unwrap_or_else(|error| panic!("{}", error.message));
        let bodies = fallback_server.join().unwrap();
        let config = &bodies[0]["task_config"];
        assert_eq!(config["verification_command"], Value::Null);
        assert_eq!(config["fallback_agent"], "reviewer");
        assert_eq!(config["fallback_model"], "provider/fallback");
        assert_eq!(config["escalate_after_iterations"], 3);
    }
}
