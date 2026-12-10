use std::{path::PathBuf, sync::Arc};

use axum::{
    Json, Router,
    extract::{FromRequest, FromRequestParts, Path, State, rejection::JsonRejection},
    http::{HeaderValue, Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use serde_json::json;
use uuid::Uuid;

use crate::{
    executor::VerifiedOmpExecutor,
    herdr::{self, Herdr, HerdrError},
    project_saves::{
        self, ArchivedProjectHistory, LoadProject, LoadedProject, ProjectSaveList, SaveError,
        SavedProject,
    },
    questions::{
        self, CancelQuestion, PublishQuestion, Question, QuestionAnswer, QuestionList,
        QuestionSession, QuestionSessionInput,
    },
    queue::{ProjectQueues, QueueError},
    routing::{
        Connection, Decision, DecisionControl, Empty, Generation, GenerationInput, ResolveInput,
        SaveBody,
    },
    routing_code::{self, BrowseInput, BrowseResponse, InspectInput, InspectResponse},
    store::{self, StoreError},
    todos::{
        self, BindTodoSource, CreateTodoTransition, TodoBinding, TodoBindings, TodoCommands,
        TodoHistory, TodoHistoryQuery, TodoLists, TodoPublication, TodoReceiptInput, TodoSource,
        TodoSourceToken, TodoSources, TodoTransition, TodoTransitions, UnbindTodoSource,
    },
    types::{
        AssignContextSpace, CleanupCompletedResponse, ContextSpace, ContextSpaceList, CreateAgent, CreateContextSpace,
        CreateManagedAgent, CreateProject, CreateTab, CreateTask, CreateTaskList, HerdrHierarchy,
        FocusNativeAgent, ManagedAgent, ManagedAgentList, NativeAgentTarget, Project, ProjectChanges,
        ProjectChangesQuery, ProjectList, ProjectParallelism, QueueControl, QueueState,
        ReorderTasks, SelectProject, SetStatus, SpaceList, Task, TaskContextSpaceList, TaskList,
        TaskStatusResult, UpdateContextSpace, UpdateManagedAgent, UpdateNativeAgent, UpdateProject,
        UpdateTask, ValidationError,
    },
    usage::{UsageGuardPolicy, UsageMonitor, UsageStatus},
    execution_support::ExecutionError,
};

#[derive(Clone)]
pub struct AppState {
    pub database: PathBuf,
    pub save_directory: PathBuf,
    pub herdr: Herdr,
    pub queue: ProjectQueues,
    pub usage: UsageMonitor,
    pub(crate) inspection_executor: Arc<VerifiedOmpExecutor>,
    pub(crate) workspace_operations: Arc<tokio::sync::Mutex<()>>,
    workspace_errors: Arc<std::sync::Mutex<std::collections::BTreeMap<&'static str, String>>>,
    workspace_changes: tokio::sync::watch::Sender<ProjectChanges>,
    screenshots: Arc<crate::screenshots::Screenshots>,
}

impl AppState {
    pub fn new(
        database: PathBuf,
        workdir: PathBuf,
        save_directory: PathBuf,
        api_url: String,
        extension_state: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let herdr = Herdr::new(workdir.clone());
        Self::new_with_herdr(
            database,
            workdir,
            save_directory,
            api_url,
            herdr,
            extension_state,
        )
    }

    pub(crate) fn new_with_herdr(
        database: PathBuf,
        workdir: PathBuf,
        save_directory: PathBuf,
        api_url: String,
        herdr: Herdr,
        extension_state: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let checks = crate::completion_checks::Registry::enroll_startup(&database)?;
        crate::questions::recover(&database)?;
        crate::todos::recover(&database)?;
        let editor = crate::inspection::start_operator_listener(&database, &workdir, &api_url);
        let broker = crate::native_launch::Broker::bind(editor)?;
        let usage = UsageMonitor::start(database.clone(), workdir.clone());
        let guard = usage.gate();
        let executor = Arc::new(VerifiedOmpExecutor::new(
            database.clone(),
            workdir.clone(),
            guard.clone(),
            api_url,
        ));
        let initial = ProjectChanges {
            revision: Uuid::new_v4(),
            listing: ProjectList {
                projects: Vec::new(),
                selected_project_id: None,
            },
            error: Some("Connecting to Herdr.".into()),
        };
        let (workspace_changes, _) = tokio::sync::watch::channel(initial);
        let state = Self {
            database: database.clone(),
            save_directory,
            herdr,
            inspection_executor: executor.clone(),
            queue: ProjectQueues::new_with_checks(database, executor, guard, checks),
            usage,
            workspace_operations: Arc::new(tokio::sync::Mutex::new(())),
            workspace_errors: Default::default(),
            workspace_changes,
            screenshots: Arc::new(crate::screenshots::Screenshots::new(&workdir)),
        };
        if let Some(broker) = broker { broker.serve(state.clone()); }
        match state.herdr.sources() {
            Ok(sources) => {
                for source in sources {
                    let role = if source.is_private_editor() { "Editable" } else if source.is_coexistence() { "legacy" } else { "single" };
                    state.publish_workspaces(Some((role, Some("Connecting to Herdr.".into()))));
                    tokio::spawn(watch_workspaces(state.clone(), source, role));
                }
            }
            Err(error) => state.publish_workspaces(Some(("configuration", Some(error.to_string())))),
        }
        tokio::spawn(crate::native_tasks::watch(
            state.database.clone(),
            state.herdr.clone(),
            extension_state,
        ));
        Ok(state)
    }
}

impl AppState {
    fn publish_workspaces(&self, update: Option<(&'static str, Option<String>)>) {
        // Keep degradation visible across healthy peer events and ordinary API
        // mutations. A watcher may clear only its own failure.
        let mut errors = self.workspace_errors.lock().expect("workspace error lock");
        if let Some((role, error)) = update {
            if let Some(error) = error {
                errors.insert(role, error);
            } else {
                errors.remove(role);
            }
        }
        let error = (!errors.is_empty()).then(|| errors.iter()
            .map(|(role, message)| format!("{role}: {message}")).collect::<Vec<_>>().join("; "));
        match current_projects(&self.database) {
            Ok(listing) => {
                self.workspace_changes.send_if_modified(|current| {
                    if current.listing == listing && current.error == error {
                        return false;
                    }
                    current.listing = listing;
                    current.error = error;
                    current.revision = Uuid::new_v4();
                    true
                });
            }
            Err(failure) => {
                let error = Some(
                    failure
                        .detail
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| failure.detail.to_string()),
                );
                self.workspace_changes.send_if_modified(|current| {
                    if current.error == error {
                        return false;
                    }
                    current.error = error;
                    current.revision = Uuid::new_v4();
                    true
                });
            }
        }
    }

    fn source_unavailable(&self, source: &Herdr, message: &str) {
        if let Some(endpoint) = source.configured_endpoint()
            && let Err(error) = crate::project_binding::source_unavailable(&self.database, endpoint, message)
        {
            eprintln!("Could not record workspace source unavailability: {error}");
        }
    }

    async fn synchronize_workspaces(&self, source: &Herdr) -> Result<(), ApiError> {
        use crate::types::WorkspaceBindingStatus as Status;
        let (endpoint, _) = crate::project_binding::discover_source(&self.database, source).await
            .inspect_err(|error| self.source_unavailable(source, &error.to_string()))?;
        let mut failure = None;
        let accepts_unbound = source.accepts_new_workspaces();
        for (id, status) in crate::project_binding::synchronization_candidates(&self.database, &endpoint, accepts_unbound)? {
            let result: Result<(), ApiError> = async {
                if status == Status::Ready {
                    self.queue.wake_workspace_reconciliation(id);
                } else if status == Status::Missing || crate::project_binding::is_empty_seed(&self.database, id)? {
                    // A missing workspace is not authority to dismantle its enrolled queue.
                    if store::completion_checks::is_enrolled(&self.database, id)? {
                        return Ok(());
                    }
                    self.queue.remove_project(id).await?;
                    store::retire_workspace(&self.database, id, &endpoint, accepts_unbound)?;
                } else {
                    let project = crate::project_binding::provision(&self.database, source, id).await?;
                    if project.workspace_binding.status == Status::Ready {
                        self.queue.wake_workspace_reconciliation(id);
                    }
                }
                Ok(())
            }
            .await;
            if let Err(error) = result {
                eprintln!(
                    "Project {} synchronization failed: {}",
                    id, error.detail
                );
                failure.get_or_insert(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

async fn watch_workspaces(state: AppState, selected: Herdr, role: &'static str) {
    let unavailable = |error: HerdrError| {
        let reason = error.to_string();
        state.source_unavailable(&selected, &reason);
        reason
    };
    loop {
        let result: Result<(), String> = async {
            let mut events = selected
                .binding_connection()
                .await.map_err(&unavailable)?
                .workspace_events()
                .await.map_err(&unavailable)?;
            let endpoint = events.endpoint.clone();
            let incarnation = events.incarnation.clone();
            let source = selected.pinned(endpoint.clone(), incarnation.clone());
            let (invalidations, mut observed) = tokio::sync::watch::channel(None::<String>);
            let reader = tokio::spawn(async move {
                loop {
                    match events.next().await {
                        Ok(()) => {
                            invalidations.send_replace(None);
                        }
                        Err(error) => {
                            invalidations.send_replace(Some(error.to_string()));
                            break;
                        }
                    }
                }
            });
            let synchronized = async {
                // One inventory per authenticated subscription. Poll this future
                // only after a successful snapshot; dropping it cancels any
                // pending reads/retries when this specific source disconnects.
                let recovery = state.inspection_executor.restore_owner_contexts(&source, &endpoint, &incarnation, None);
                tokio::pin!(recovery);
                let mut recovering = true;
                loop {
                    // Mark the observed boundary BEFORE snapshotting. Events
                    // received during the read force another canonical refresh.
                    if let Some(error) = observed.borrow_and_update().clone() {
                        return Err(unavailable(HerdrError::BindingConflict(error)));
                    }
                    {
                        let _operation = state.workspace_operations.lock().await;
                        state.synchronize_workspaces(&source).await.map_err(|error| {
                            error.detail.as_str().map(str::to_owned).unwrap_or_else(|| error.detail.to_string())
                        })?;
                        state.publish_workspaces(Some((role, None)));
                    }
                    loop {
                        tokio::select! {
                            changed = observed.changed() => {
                                changed.map_err(|_| unavailable(HerdrError::Unavailable))?;
                                break;
                            }
                            result = &mut recovery, if recovering => {
                                if let Err(error) = result { eprintln!("Owner Context recovery is unavailable for this source: {error}"); }
                                recovering = false;
                            }
                        }
                    }
                }
            }
            .await;
            reader.abort();
            synchronized
        }
        .await;
        if let Err(error) = result {
            state.publish_workspaces(Some((role, Some(error))));
        }
        // Backoff is only for unavailable/rejected sources, never normal
        // membership delivery. A reconnect always subscribes before snapshot.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

async fn get_user_presence(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
) -> Result<Json<crate::types::UserPresence>, ApiError> {
    Ok(Json(crate::presence::get(&state.database)?))
}

async fn set_user_presence(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(presence): ApiJson<crate::types::UserPresence>,
) -> Result<Json<crate::types::UserPresence>, ApiError> {
    Ok(Json(state.queue.set_user_presence(presence).await?))
}

async fn get_maintenance(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
) -> Result<Json<crate::maintenance::MaintenanceState>, ApiError> {
    Ok(Json(state.queue.maintenance_state()?))
}

async fn acquire_maintenance(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(request): ApiJson<crate::maintenance::MaintenanceRequest>,
) -> Result<Json<crate::maintenance::MaintenanceState>, ApiError> {
    Ok(Json(
        state
            .queue
            .acquire_maintenance(request.operation_id)
            .await?,
    ))
}

async fn release_maintenance(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(request): ApiJson<crate::maintenance::MaintenanceRequest>,
) -> Result<Json<crate::maintenance::MaintenanceState>, ApiError> {
    Ok(Json(
        state
            .queue
            .release_maintenance(request.operation_id)
            .await?,
    ))
}

impl From<crate::screenshots::ScreenshotError> for ApiError {
    fn from(error: crate::screenshots::ScreenshotError) -> Self {
        let status = match &error {
            crate::screenshots::ScreenshotError::Conflict(_) => StatusCode::CONFLICT,
            crate::screenshots::ScreenshotError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            crate::screenshots::ScreenshotError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self {
            status,
            detail: json!(error.to_string()),
        }
    }
}

async fn import_task_images(
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<crate::types::TaskImageImportRequest>,
) -> Result<Json<crate::types::TaskImageImportResponse>, ApiError> {
    let images = tokio::task::spawn_blocking(move || {
        crate::task_images::import_task_image_paths(&input.paths)
    })
    .await
    .map_err(|error| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        detail: json!(format!("Image import worker failed: {error}")),
    })??;
    Ok(Json(crate::types::TaskImageImportResponse { images }))
}

async fn screenshot_state(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
) -> Result<Json<crate::screenshots::ScreenshotState>, ApiError> {
    let _lock = state.screenshots.lock()?;
    Ok(Json(state.screenshots.state()?))
}

async fn take_screenshot(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(_): ApiJson<Empty>,
) -> Result<Json<crate::screenshots::ScreenshotState>, ApiError> {
    let _lock = state.screenshots.lock()?;
    Ok(Json(state.screenshots.take().await?))
}

async fn clear_screenshots(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(_): ApiJson<Empty>,
) -> Result<Json<crate::screenshots::ScreenshotState>, ApiError> {
    let _lock = state.screenshots.lock()?;
    Ok(Json(state.screenshots.clear()?))
}

async fn prompt_agent_with_screenshots(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<crate::screenshots::ScreenshotPrompt>,
) -> Result<Json<crate::screenshots::ScreenshotState>, ApiError> {
    use crate::screenshots::{ScreenshotError, ScreenshotOwner};
    let _lock = state.screenshots.lock()?;
    let _workspace = state.workspace_operations.lock().await;
    let project =
        crate::project_binding::authorize(&state.database, &state.herdr, input.project_id).await?;
    let binding = project.workspace_binding;
    let source = pin_binding(&state.herdr, &binding)?;
    let mut hierarchy = source.hierarchy().await?;
    store::annotate_hierarchy(&state.database, Some(input.project_id), &mut hierarchy)?;
    let target = match input.owner {
        ScreenshotOwner::Managed { id } => {
            store::get_managed_agent_in(&state.database, input.project_id, id)?;
            let mut matches = hierarchy.agents.iter().filter(|agent| {
                agent.managed_agent_id == Some(id)
                    && Some(agent.workspace_id.as_str()) == binding.workspace_id.as_deref()
            });
            let agent = matches.next().ok_or_else(|| ScreenshotError::Conflict("Header-selected managed agent has no live owned runtime; no screenshots were sent.".into()))?;
            if matches.next().is_some() {
                return Err(ScreenshotError::Conflict(
                    "Header-selected owner has multiple live runtimes; no screenshots were sent."
                        .into(),
                )
                .into());
            }
            (
                agent.pane_id.clone(),
                NativeAgentTarget {
                    workspace_id: agent.workspace_id.clone(),
                    tab_id: agent.tab_id.clone(),
                    expected_name: agent.name.clone(),
                },
            )
        }
        ScreenshotOwner::Native {
            pane_id,
            workspace_id,
            tab_id,
            expected_name,
        } => {
            if Some(workspace_id.as_str()) != binding.workspace_id.as_deref() {
                return Err(ScreenshotError::Conflict(
                    "Selected agent is outside the selected project workspace.".into(),
                )
                .into());
            }
            (
                pane_id,
                NativeAgentTarget {
                    workspace_id,
                    tab_id,
                    expected_name,
                },
            )
        }
    };
    let witness = source
        .native_agent_witness(
            &target.0,
            &target.1,
            binding.durable_id.expect("ready durable id"),
        )
        .await?;
    Ok(Json(
        state
            .screenshots
            .prompt(&source, &target.0, witness.session_file(), None)
            .await?,
    ))
}

async fn list_questions(State(state): State<AppState>) -> Result<Json<QuestionList>, ApiError> {
    Ok(Json(questions::list(&state.database)?))
}
async fn get_question(
    ApiQuestionId(id): ApiQuestionId,
    State(state): State<AppState>,
) -> Result<Json<Question>, ApiError> {
    Ok(Json(questions::get(&state.database, id)?))
}
async fn publish_question(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<PublishQuestion>,
) -> Result<Json<Question>, ApiError> {
    Ok(Json(questions::publish(&state.database, input)?))
}
async fn register_question_session(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<QuestionSessionInput>,
) -> Result<Json<QuestionSession>, ApiError> {
    Ok(Json(questions::register_session(&state.database, input)?))
}
async fn close_question_session(
    ApiQuestionId(instance): ApiQuestionId,
    State(state): State<AppState>,
    ApiJson(_): ApiJson<Empty>,
) -> Result<Json<Empty>, ApiError> {
    questions::close_session(&state.database, instance)?;
    Ok(Json(Empty {}))
}
async fn cancel_question(
    ApiQuestionId(id): ApiQuestionId,
    State(state): State<AppState>,
    ApiJson(input): ApiJson<CancelQuestion>,
) -> Result<Json<Question>, ApiError> {
    Ok(Json(questions::cancel(&state.database, id, input)?))
}
async fn answer_question(
    ApiQuestionId(id): ApiQuestionId,
    State(state): State<AppState>,
    ApiJson(answer): ApiJson<QuestionAnswer>,
) -> Result<Json<Question>, ApiError> {
    let question = questions::get(&state.database, id)?;
    Ok(Json(if let Some(project) = question.project_id {
        state
            .queue
            .for_project(project)?
            .answer_question(id, answer)
            .await?
    } else {
        questions::reserve(&state.database, id, &answer)?
    }))
}

struct ApiQuestionId(Uuid);
impl<S: Send + Sync> FromRequestParts<S> for ApiQuestionId {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Path(value) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| {
                ValidationError::new("question/session instance ID must be a valid UUID")
            })?;
        Uuid::parse_str(&value).map(Self).map_err(|_| {
            ValidationError::new("question/session instance ID must be a valid UUID").into()
        })
    }
}

async fn list_todo_sources(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
) -> Result<Json<TodoSources>, ApiError> {
    Ok(Json(todos::sources(&state.database)?))
}

async fn publish_todo_source(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<TodoPublication>,
) -> Result<Json<TodoSource>, ApiError> {
    Ok(Json(todos::publish(&state.database, input)?))
}

async fn close_todo_source(
    ApiTodoSourceId(source): ApiTodoSourceId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<TodoSourceToken>,
) -> Result<Json<TodoSource>, ApiError> {
    Ok(Json(todos::close(&state.database, source, input)?))
}

async fn list_todo_bindings(
    ApiProjectId(project): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
) -> Result<Json<TodoBindings>, ApiError> {
    Ok(Json(todos::bindings(&state.database, project)?))
}

async fn bind_todo_source(
    ApiProjectId(project): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<BindTodoSource>,
) -> Result<Json<TodoBinding>, ApiError> {
    Ok(Json(todos::bind(&state.database, project, input)?))
}

async fn unbind_todo_source(
    ApiTodoProjectResource(project, binding): ApiTodoProjectResource,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<UnbindTodoSource>,
) -> Result<Json<TodoBinding>, ApiError> {
    Ok(Json(todos::unbind(
        &state.database,
        project,
        binding,
        input,
    )?))
}

async fn list_todo_lists(
    ApiProjectId(project): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
) -> Result<Json<TodoLists>, ApiError> {
    Ok(Json(todos::lists(&state.database, project)?))
}

async fn todo_history(
    ApiTodoProjectResource(project, list): ApiTodoProjectResource,
    State(state): State<AppState>,
    Query(query): Query<TodoHistoryQuery>,
) -> Result<Json<TodoHistory>, ApiError> {
    Ok(Json(todos::history(&state.database, project, list, query)?))
}

async fn list_todo_transitions(
    ApiTodoProjectResource(project, list): ApiTodoProjectResource,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
) -> Result<Json<TodoTransitions>, ApiError> {
    Ok(Json(todos::transitions(&state.database, project, list)?))
}

async fn create_todo_transition(
    ApiTodoProjectResource(project, list): ApiTodoProjectResource,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<CreateTodoTransition>,
) -> Result<Json<TodoTransition>, ApiError> {
    Ok(Json(todos::transition(
        &state.database,
        project,
        list,
        input,
    )?))
}

async fn poll_todo_source(
    ApiTodoSourceId(source): ApiTodoSourceId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<TodoSourceToken>,
) -> Result<Json<TodoCommands>, ApiError> {
    Ok(Json(todos::poll(&state.database, source, input)?))
}

async fn receipt_todo_source(
    ApiTodoSourceId(source): ApiTodoSourceId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<TodoReceiptInput>,
) -> Result<Json<TodoTransition>, ApiError> {
    Ok(Json(todos::receipt(&state.database, source, input)?))
}

struct ApiTodoSourceId(Uuid);
impl<S: Send + Sync> FromRequestParts<S> for ApiTodoSourceId {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Path(value) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| ValidationError::new("todo source ID must be a valid UUID"))?;
        Uuid::parse_str(&value)
            .map(Self)
            .map_err(|_| ValidationError::new("todo source ID must be a valid UUID").into())
    }
}

struct ApiTodoProjectResource(Uuid, Uuid);
impl<S: Send + Sync> FromRequestParts<S> for ApiTodoProjectResource {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Path((project, resource)) = Path::<(String, String)>::from_request_parts(parts, state)
            .await
            .map_err(|_| {
                ValidationError::new("project and todo resource IDs must be valid UUIDs")
            })?;
        Ok(Self(
            Uuid::parse_str(&project)
                .map_err(|_| ValidationError::new("project ID must be a valid UUID"))?,
            Uuid::parse_str(&resource)
                .map_err(|_| ValidationError::new("todo resource ID must be a valid UUID"))?,
        ))
    }
}

async fn static_asset(Path(asset): Path<String>) -> Response {
    let (content_type, content) = match asset.as_str() {
        "app.js" => (
            "text/javascript; charset=utf-8",
            include_str!("../static/app.js"),
        ),
        "keyboard-navigation.js" => (
            "text/javascript; charset=utf-8",
            include_str!("../static/keyboard-navigation.js"),
        ),
        "image-composer.js" => (
            "text/javascript; charset=utf-8",
            include_str!("../static/image-composer.js"),
        ),
        "style.css" => (
            "text/css; charset=utf-8",
            include_str!("../static/style.css"),
        ),
        "index.html" => (
            "text/html; charset=utf-8",
            include_str!("../static/index.html"),
        ),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, content_type)], content).into_response()
}

pub fn router(state: AppState) -> Router {
    let router = Router::new()
        .route(
            "/",
            get(|| async { Html(include_str!("../static/index.html")) }),
        )
        .route("/static/{asset}", get(static_asset));
    macro_rules! register_api_routes {
        ($($path:literal $([$scope:ident])? {
            $($method:ident $handler:ident [$($input:ty)?] => [$($output:ty)?],
                $status:literal, [$($error:literal),*], $summary:literal;)+
        })+) => {
            router$(.route(
                $path,
                axum::routing::MethodRouter::new()$(.$method($handler))+
            ))+
        };
    }
    crate::api_routes::api_routes!(register_api_routes)
        .layer(axum::extract::DefaultBodyLimit::max(48 * 1024 * 1024))
        .layer(middleware::from_fn(api_boundary))
        .with_state(state)
}

async fn api_boundary(request: Request<axum::body::Body>, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let hostname = host
        .parse::<axum::http::uri::Authority>()
        .ok()
        .map(|authority| authority.host().to_owned())
        .unwrap_or_default();
    if !matches!(
        hostname.as_str(),
        "127.0.0.1" | "localhost" | "[::1]" | "::1"
    ) {
        return error(StatusCode::BAD_REQUEST, json!("Invalid host header"));
    }
    let is_api = request.uri().path().starts_with("/api/");
    if is_api
        && matches!(
            *request.method(),
            Method::POST | Method::PUT | Method::PATCH | Method::DELETE
        )
    {
        if let Some(origin) = request.headers().get(header::ORIGIN) {
            let scheme = request.uri().scheme_str().unwrap_or("http");
            let expected = format!("{scheme}://{host}");
            if origin.to_str().ok() != Some(expected.as_str()) {
                return error(StatusCode::FORBIDDEN, json!("Origin is not allowed"));
            }
        }
        if *request.method() != Method::DELETE
            && request
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .map(str::trim)
                != Some("application/json")
        {
            return error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                json!("Content-Type must be application/json"),
            );
        }
    }
    let mut response = next.run(request).await;
    if is_api {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

struct Query<T>(T);

impl<S, T> FromRequestParts<S> for Query<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        axum::extract::Query::<T>::from_request_parts(parts, state)
            .await
            .map(|query| Self(query.0))
            .map_err(|error| ApiError {
                status: StatusCode::BAD_REQUEST,
                detail: json!(error.body_text()),
            })
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectQuery {
    project_id: Option<Uuid>,
}

fn project(database: &std::path::Path, query: ProjectQuery) -> Result<Uuid, ApiError> {
    let id = match query.project_id {
        Some(id) => id,
        None => current_projects(database)?
            .selected_project_id
            .ok_or_else(|| ValidationError::new("No workspace is selected."))?,
    };
    store::require_project(database, id)?;
    if crate::project_binding::project(database, id)?
        .workspace_binding
        .status
        == crate::types::WorkspaceBindingStatus::Missing
    {
        return Err(StoreError::ProjectNotFound.into());
    }
    Ok(id)
}

fn current_projects(database: &std::path::Path) -> Result<ProjectList, ApiError> {
    let (mut projects, selected) = store::projects(database)?;
    let committed_imports = if projects.iter().any(|project| {
        project.workspace_binding.workspace_id.is_none()
            && project.workspace_binding.status != crate::types::WorkspaceBindingStatus::Missing
    }) {
        Some(project_saves::committed_imports(database)?)
    } else {
        None
    };
    projects.retain(|project| {
        project.workspace_binding.status != crate::types::WorkspaceBindingStatus::Missing
            && (project.workspace_binding.workspace_id.is_some()
                || committed_imports.as_ref().is_some_and(|ids| ids.contains(&project.id)))
    });
    let selected_project_id = selected
        .filter(|id| projects.iter().any(|project| project.id == *id))
        .or_else(|| projects.first().map(|project| project.id));
    Ok(ProjectList {
        projects,
        selected_project_id,
    })
}

async fn list_projects(State(state): State<AppState>) -> Result<Json<ProjectList>, ApiError> {
    Ok(Json(current_projects(&state.database)?))
}

async fn get_project_native_source(
    State(state): State<AppState>,
    Query(query): Query<crate::types::ProjectNativeSourceQuery>,
) -> Result<Json<crate::types::ProjectNativeSource>, ApiError> {
    use crate::types::{ProjectEditorCapability as Editor, ProjectNativeSource, ProjectSourceKind as Source};
    let project = crate::project_binding::project(&state.database, query.project_id)?;
    if project.workspace_binding.status == crate::types::WorkspaceBindingStatus::Missing {
        return Err(StoreError::ProjectNotFound.into());
    }
    let coexistence = state.herdr.is_coexistence();
    let (source, editor) = if coexistence {
        // Source status describes an enrollment, never a guess from a save or
        // permission to use a future workspace before provisioning succeeds.
        let selected = crate::project_binding::source_for_binding(&state.herdr, &project.workspace_binding)?;
        if selected.is_private_editor() {
            (Source::PrivateEditor, Editor::RequiresLiveAttestation)
        } else {
            (Source::Legacy, Editor::NotInstrumented)
        }
    } else {
        let configured = std::env::var_os(crate::context_client::TRUSTED_LOCAL_SOCKET).is_some()
            || std::env::var_os("TRACKR_CONTEXT_OPERATOR_SOCKET").is_some();
        (Source::Single, if configured { Editor::RequiresLiveAttestation } else { Editor::NotInstrumented })
    };
    Ok(Json(ProjectNativeSource { source, editor, private_creation_enabled: coexistence }))
}

async fn project_changes(
    State(state): State<AppState>,
    Query(query): Query<ProjectChangesQuery>,
) -> Result<Json<ProjectChanges>, ApiError> {
    let mut changes = state.workspace_changes.subscribe();
    let revision = changes.borrow_and_update().revision;
    if query.after == Some(revision) {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(20), changes.changed()).await;
    }
    let response = changes.borrow_and_update().clone();
    Ok(Json(response))
}

async fn create_project(
    State(state): State<AppState>,
    Query(query): Query<crate::types::CreateProjectQuery>,
    ApiJson(input): ApiJson<CreateProject>,
) -> Result<(StatusCode, Json<Project>), ApiError> {
    let _operation = state.workspace_operations.lock().await;
    if let Some(assertion) = query.native_source
        && (assertion == crate::types::NativeSourceChoice::PrivateEditor) != state.herdr.is_coexistence()
    {
        return Err(StoreError::ProjectConflict(
            "The requested source does not match this installation's source for new workspaces; nothing was created or replayed.".into(),
        ).into());
    }
    let project = crate::project_binding::create(&state.database, &state.herdr, input).await?;
    state.queue.for_project(project.id)?;
    state.publish_workspaces(None);
    Ok((StatusCode::CREATED, Json(project)))
}

async fn select_project(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<SelectProject>,
) -> Result<Json<ProjectList>, ApiError> {
    project(
        &state.database,
        ProjectQuery {
            project_id: Some(input.project_id),
        },
    )?;
    store::select_project(&state.database, input.project_id)?;
    state.publish_workspaces(None);
    Ok(Json(current_projects(&state.database)?))
}

async fn update_project(
    ApiProjectId(id): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<UpdateProject>,
) -> Result<Json<Project>, ApiError> {
    let _operation = state.workspace_operations.lock().await;
    let project = crate::project_binding::rename(&state.database, &state.herdr, id, input).await?;
    state.publish_workspaces(None);
    Ok(Json(project))
}

async fn get_project_goals(
    ApiProjectId(id): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
) -> Result<Json<crate::types::ProjectGoals>, ApiError> {
    Ok(Json(store::project_goals(&state.database, id)?))
}

async fn get_project_goals_review(
    ApiProjectId(id): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
) -> Result<Json<crate::types::WorkspaceGoalReview>, ApiError> {
    Ok(Json(store::workspace_goals::review(&state.database, id)?))
}

async fn get_completion_check(
    ApiProjectId(id): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
) -> Result<Json<crate::types::CompletionCheckState>, ApiError> {
    Ok(Json(store::completion_checks::state(&state.database, id)?))
}

async fn submit_completion_candidate(
    ApiProjectId(id): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<crate::types::SubmitCompletionCandidate>,
) -> Result<Json<crate::types::CompletionCheckState>, ApiError> {
    Ok(Json(state.queue.for_project(id)?.submit_completion_candidate(input).await?))
}

async fn set_project_goals(
    ApiProjectId(id): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<crate::types::UpdateProjectGoals>,
) -> Result<Json<crate::types::ProjectGoals>, ApiError> {
    Ok(Json(state.queue.for_project(id)?.set_goals(input).await?))
}

async fn control_project_parallelism(
    ApiProjectId(id): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<ProjectParallelism>,
) -> Result<Json<Project>, ApiError> {
    input.validate()?;
    let project = state
        .queue
        .for_project(id)?
        .control_parallelism(input)
        .await?;
    state.publish_workspaces(None);
    Ok(Json(project))
}

async fn control_project_agent_limit(
    ApiProjectId(id): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<crate::types::ProjectAgentLimit>,
) -> Result<Json<Project>, ApiError> {
    let project = store::control_agent_limit_in(&state.database, id, input)?;
    state.publish_workspaces(None);
    Ok(Json(project))
}

async fn reconcile_project(
    ApiProjectId(id): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(_): ApiJson<Empty>,
) -> Result<Json<Project>, ApiError> {
    let _operation = state.workspace_operations.lock().await;
    let project = crate::project_binding::reconcile(&state.database, &state.herdr, id).await?;
    state.publish_workspaces(None);
    if project.workspace_binding.status == crate::types::WorkspaceBindingStatus::Ready {
        state.queue.reconcile_project(id)?;
    }
    Ok(Json(project))
}

async fn delete_project(
    ApiProjectId(id): ApiProjectId,
    State(state): State<AppState>,
    Query(_): Query<Empty>,
) -> Result<Json<ProjectList>, ApiError> {
    let _operation = state.workspace_operations.lock().await;
    store::completion_checks::require_removable(&state.database, id)?;
    let project = crate::project_binding::project(&state.database, id)?;
    let endpoint = project.workspace_binding.endpoint.as_deref().ok_or_else(||
        StoreError::ProjectConflict("Cannot close a workspace without its enrolled source.".into()))?;
    if state.herdr.is_coexistence() {
        // Refuse a foreign/replaced source before tearing down even a local
        // queue. Close validates the same source again after owner cleanup.
        let selected = crate::project_binding::source_for_binding(&state.herdr, &project.workspace_binding)?;
        crate::project_binding::discover(&state.database, &selected).await?;
        let project = crate::project_binding::project(&state.database, id)?;
        if project.workspace_binding.workspace_id.is_none()
            || project.workspace_binding.operation.as_ref().is_some_and(|op| matches!(op.state.as_str(), "pending" | "uncertain"))
        {
            return Err(StoreError::ProjectConflict("Cannot close a workspace with an unresolved identity or operation.".into()).into());
        }
    }
    state.queue.remove_project(id).await?;
    crate::project_binding::close(&state.database, &state.herdr, id).await?;
    store::retire_workspace(&state.database, id, endpoint, false)?;
    state.publish_workspaces(None);
    Ok(Json(current_projects(&state.database)?))
}

async fn save_project(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(_): ApiJson<Empty>,
) -> Result<(StatusCode, Json<SavedProject>), ApiError> {
    let saved = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
        let project_id = project(&state.database, query)?;
        Ok(project_saves::save(
            &state.database,
            &state.save_directory,
            project_id,
        )?)
    })
    .await??;
    Ok((StatusCode::CREATED, Json(saved)))
}

async fn list_project_saves(
    State(state): State<AppState>,
    Query(_): Query<ProjectQuery>,
) -> Result<Json<ProjectSaveList>, ApiError> {
    let saves =
        tokio::task::spawn_blocking(move || project_saves::list(&state.save_directory)).await??;
    Ok(Json(saves))
}

async fn load_project(
    State(state): State<AppState>,
    Query(_): Query<Empty>,
    ApiJson(input): ApiJson<LoadProject>,
) -> Result<(StatusCode, Json<LoadedProject>), ApiError> {
    let _operation = state.workspace_operations.lock().await;
    let directory = state.save_directory.clone();
    // Reject malformed saves before discovery can change unrelated memberships.
    let prepared = tokio::task::spawn_blocking(move || {
        project_saves::prepare_import(&directory, &input.filename)
    })
    .await??;
    let source = state.herdr.for_new_workspace()
        .map_err(|error| StoreError::ProjectConflict(error.to_string()))?;
    source.require_visible_creation().await.map_err(|error| StoreError::ProjectConflict(error.to_string()))?;
    crate::project_binding::discover(&state.database, &source).await?;
    let database = state.database.clone();
    let mut loaded = tokio::task::spawn_blocking(move || {
        project_saves::import_prepared(&database, prepared)
    })
    .await??;
    let id = loaded.project.id;
    match crate::project_binding::provision(&state.database, &source, id).await {
        Ok(project) => loaded.project = project,
        Err(error) => {
            loaded.warnings.push(format!(
                "Import {id} is committed; the native workspace was not confirmed: {error}. Refresh Projects to inspect this exact project; do not repeat Load."
            ));
            match crate::project_binding::project(&state.database, id) {
                Ok(project) => loaded.project = project,
                Err(error) => loaded.warnings.push(format!(
                    "Could not read back updated workspace state for import {id}: {error}."
                )),
            }
        }
    }
    state.publish_workspaces(None);
    Ok((StatusCode::CREATED, Json(loaded)))
}

async fn project_history(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<ArchivedProjectHistory>, ApiError> {
    let history = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
        let project_id = match query.project_id {
            Some(id) => id,
            None => project(&state.database, query)?,
        };
        Ok(project_saves::history(&state.database, project_id)?)
    })
    .await??;
    Ok(Json(history))
}

async fn usage_state(State(state): State<AppState>) -> Json<UsageStatus> {
    Json(state.usage.state())
}

async fn set_usage_policy(
    State(state): State<AppState>,
    ApiJson(policy): ApiJson<UsageGuardPolicy>,
) -> Result<Json<UsageStatus>, ApiError> {
    Ok(Json(state.usage.set_policy(policy).await?))
}

async fn queue_state(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<QueueState>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .state()
            .await,
    ))
}

async fn control_queue(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(control): ApiJson<QueueControl>,
) -> Result<Json<QueueState>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .set_playing(control.playing)
            .await?,
    ))
}

async fn list_spaces(State(state): State<AppState>, Query(query): Query<ProjectQuery>) -> Result<Json<SpaceList>, ApiError> {
    let (source, scope) = hierarchy_scope(&state, query.project_id).await?;
    let mut spaces = source.spaces().await?;
    if let Some(p) = scope { spaces.retain(|w| Some(w.id.as_str()) == p.workspace_binding.workspace_id.as_deref()); }
    Ok(Json(SpaceList { spaces }))
}

fn pin_binding(root: &Herdr, binding: &crate::types::WorkspaceBinding) -> Result<Herdr, ApiError> {
    let endpoint = binding.endpoint.as_ref().ok_or_else(|| StoreError::ProjectConflict("Missing bound endpoint.".into()))?;
    let incarnation = binding.server_incarnation.as_ref().ok_or_else(|| StoreError::ProjectConflict("Missing bound incarnation.".into()))?;
    let source = root.for_endpoint(endpoint)?;
    Ok(source.pinned(endpoint.clone(), incarnation.clone()))
}

async fn hierarchy_scope(state: &AppState, project: Option<Uuid>) -> Result<(Herdr, Option<Project>), ApiError> {
    if let Some(id) = project {
        let p = crate::project_binding::authorize(&state.database, &state.herdr, id).await?;
        Ok((pin_binding(&state.herdr, &p.workspace_binding)?, Some(p)))
    } else {
        Ok((state.herdr.clone(), None))
    }
}

fn restrict_hierarchy(h: &mut HerdrHierarchy, workspace: &str) {
    h.workspaces.retain(|w| w.id == workspace);
    h.tabs.retain(|t| t.workspace_id == workspace);
    h.panes.retain(|p| p.workspace_id == workspace);
    h.agents.retain(|a| a.workspace_id == workspace);
    if h.focused_agent_id.as_ref().is_some_and(|id| !h.agents.iter().any(|a| a.id == *id)) {
        h.focused_agent_id = None;
    }
}

async fn hierarchy(State(state): State<AppState>, Query(query): Query<ProjectQuery>) -> Result<Json<HerdrHierarchy>, ApiError> {
    let (source, scope) = hierarchy_scope(&state, query.project_id).await?;
    let mut h = source.hierarchy().await?;
    if let Some(p) = scope { restrict_hierarchy(&mut h, p.workspace_binding.workspace_id.as_deref().expect("ready workspace")); }
    owned_hierarchy(&state, query.project_id, h)
}

fn owned_hierarchy(
    state: &AppState,
    project: Option<Uuid>,
    mut hierarchy: HerdrHierarchy,
) -> Result<Json<HerdrHierarchy>, ApiError> {
    store::annotate_hierarchy(&state.database, project, &mut hierarchy)?;
    Ok(Json(hierarchy))
}

fn mutation_hierarchy(state: &AppState, project: Uuid, binding: &crate::types::WorkspaceBinding, mut h: HerdrHierarchy) -> Result<Json<HerdrHierarchy>, ApiError> {
    if state.herdr.is_coexistence() { restrict_hierarchy(&mut h, binding.workspace_id.as_deref().expect("ready workspace")); }
    owned_hierarchy(state, Some(project), h)
}

async fn hierarchy_owner(
    state: &AppState,
    project: Option<Uuid>,
    workspace: &str,
) -> Result<(Herdr, Project), ApiError> {
    if project.is_some() {
        let (source, scope) = hierarchy_scope(state, project).await?;
        let owner = scope.expect("scoped project");
        if owner.workspace_binding.workspace_id.as_deref() != Some(workspace) {
            return Err(StoreError::ProjectConflict("Target is outside the selected workspace.".into()).into());
        }
        return Ok((source, owner));
    }
    if state.herdr.is_coexistence() {
        return Err(ValidationError::new("project_id is required for native creation in coexistence mode").into());
    }
    let connection = state.herdr.binding_connection().await?;
    let (projects, _) = store::projects(&state.database)?;
    let project = projects
        .into_iter()
        .find(|project| {
            let binding = &project.workspace_binding;
            binding.workspace_id.as_deref() == Some(workspace)
                && binding.endpoint.as_deref() == Some(connection.endpoint.as_str())
                && binding.server_incarnation.as_deref() == Some(connection.incarnation.as_str())
        })
        .ok_or_else(|| {
            StoreError::ProjectConflict(
                "Bind this exact workspace to a project before creating tabs or agents.".into(),
            )
        })?;
    let project =
        crate::project_binding::authorize(&state.database, &state.herdr, project.id).await?;
    let pinned = state
        .herdr
        .pinned(connection.endpoint, connection.incarnation);
    Ok((pinned, project))
}

async fn create_tab(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<CreateTab>,
) -> Result<Json<HerdrHierarchy>, ApiError> {
    let workspace = herdr::validate_name(input.workspace_id)?;
    let (herdr, project) = hierarchy_owner(&state, query.project_id, &workspace).await?;
    let binding = &project.workspace_binding;
    mutation_hierarchy(
        &state, project.id, binding,
        herdr
            .create_tab(
                workspace,
                herdr::validate_name(input.name)?,
                std::path::Path::new(binding.cwd.as_deref().expect("ready cwd")),
            )
            .await?,
    )
}

async fn create_agent(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<CreateAgent>,
) -> Result<Json<HerdrHierarchy>, ApiError> {
    let pane = herdr::validate_name(input.pane_id)?;
    if query.project_id.is_none() && state.herdr.is_coexistence() {
        return Err(ValidationError::new("project_id is required for native creation in coexistence mode").into());
    }
    let (source, scope) = hierarchy_scope(&state, query.project_id).await?;
    let hierarchy = source.hierarchy().await?;
    let workspace = hierarchy
        .panes
        .iter()
        .find(|item| item.id == pane)
        .ok_or(HerdrError::InvalidResponse)?
        .workspace_id
        .clone();
    let (herdr, project) = if let Some(project) = scope {
        if project.workspace_binding.workspace_id.as_deref() != Some(&workspace) {
            return Err(StoreError::ProjectConflict("Target pane is outside the addressed project.".into()).into());
        }
        (source, project)
    } else {
        hierarchy_owner(&state, None, &workspace).await?
    };
    let binding = &project.workspace_binding;
    crate::project_binding::require_agent_creation_source(&herdr, binding).await?;
    let cwd = std::path::Path::new(binding.cwd.as_deref().expect("ready cwd"));
    let catalog = crate::model_catalog::discover_for(&herdr, Some(cwd), None)
        .await
        .map_err(QueueError::Unavailable)?;
    if !catalog["models"].as_array().is_some_and(|models| {
        models
            .iter()
            .any(|model| model["selector"].as_str() == Some(input.model.as_str()))
    }) {
        return Err(ValidationError::new(
            "model must be an exact credential-available selector from /api/models",
        )
        .into());
    }
    mutation_hierarchy(
        &state, project.id, binding,
        herdr
            .create_agent(
                pane,
                herdr::validate_agent_name(input.name)?,
                input.model,
                &workspace,
                cwd,
            )
            .await?,
    )
}

struct ApiNativeAgentId(String);

impl<S: Send + Sync> FromRequestParts<S> for ApiNativeAgentId {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Path(id) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| ValidationError::new("native agent ID must be an exact opaque pane ID"))?;
        validate_native_identifier(&id)?;
        Ok(Self(id))
    }
}

fn validate_native_identifier(value: &str) -> Result<(), ValidationError> {
    if value.is_empty() || value.chars().any(char::is_control) {
        Err(ValidationError::new(
            "native identities must be nonempty and contain no controls",
        ))
    } else {
        Ok(())
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteNativeAgentQuery {
    project_id: Option<Uuid>,
    workspace_id: String,
    tab_id: String,
    expected_name: String,
    expected_occupancy_id: Option<Uuid>,
}

async fn native_agent_owner(
    state: &AppState,
    project_id: Uuid,
    target: &NativeAgentTarget,
) -> Result<(Herdr, crate::types::WorkspaceBinding), ApiError> {
    validate_native_identifier(&target.workspace_id)?;
    validate_native_identifier(&target.tab_id)?;
    validate_native_identifier(&target.expected_name)?;
    let before = crate::project_binding::require_ready(&state.database, project_id)?;
    let binding = &before.workspace_binding;
    let configured = crate::project_binding::source_for_binding(&state.herdr, binding)?;
    let source = configured.binding_connection().await?;
    if binding.workspace_id.as_deref() != Some(target.workspace_id.as_str())
        || binding.endpoint.as_deref() != Some(source.endpoint.as_str())
        || binding.server_incarnation.as_deref() != Some(source.incarnation.as_str())
    {
        return Err(StoreError::ProjectConflict(
            "This native agent does not belong to the addressed project's exact live workspace."
                .into(),
        )
        .into());
    }
    let pinned = configured.pinned(source.endpoint, source.incarnation);
    let authorized =
        crate::project_binding::authorize(&state.database, &pinned, project_id).await?;
    if authorized.workspace_binding.workspace_id != binding.workspace_id
        || authorized.workspace_binding.endpoint != binding.endpoint
        || authorized.workspace_binding.server_incarnation != binding.server_incarnation
        || authorized.workspace_binding.durable_id != binding.durable_id
    {
        return Err(StoreError::ProjectConflict(
            "The project workspace identity changed; refresh before editing its native agents."
                .into(),
        )
        .into());
    }
    Ok((pinned, authorized.workspace_binding))
}

async fn mutate_native_agent(
    state: &AppState,
    project_id: Uuid,
    id: String,
    target: NativeAgentTarget,
    expected_occupancy_id: Option<Uuid>,
    name: Option<String>,
) -> Result<Json<HerdrHierarchy>, ApiError> {
    // Share the project/workspace mutation boundary and serialize competing
    // rename/delete requests through final authoritative readback.
    let _operation = state.workspace_operations.lock().await;
    let (herdr, binding) = native_agent_owner(state, project_id, &target).await?;
    let durable_id = binding.durable_id.ok_or_else(|| {
        StoreError::ProjectConflict("The native workspace has no persisted identity.".into())
    })?;
    let witness = match herdr.native_agent_witness(&id, &target, durable_id).await {
        Ok(witness) => witness,
        Err(herdr::HerdrError::NativeAgentNotFound)
            if name.is_none() && expected_occupancy_id.is_none() =>
        {
            // No selected occupancy means historical absence only. An extant
            // pane, even a returned shell, is not authority to stop its owner.
            let hierarchy = herdr.confirm_native_agent_absent(&id, &target, durable_id, false).await?;
            if crate::project_binding::require_ready(&state.database, project_id)?.workspace_binding
                != binding
            {
                return Err(StoreError::ProjectConflict(
                    "Project workspace authority changed before native deletion.".into(),
                )
                .into());
            }
            store::delete_native_agent_projection(
                &state.database,
                project_id,
                binding.endpoint.as_deref().expect("ready endpoint"),
                durable_id,
                &id,
                &target.tab_id,
                None,
            )?;
            return mutation_hierarchy(state, project_id, &binding, hierarchy);
        }
        Err(error) => return Err(error.into()),
    };
    witness.require_selected_occupancy(expected_occupancy_id)?;
    let current = crate::project_binding::require_ready(&state.database, project_id)?;
    if current.workspace_binding != binding {
        return Err(StoreError::ProjectConflict(
            "Project workspace authority changed before native mutation.".into(),
        )
        .into());
    }
    if name.is_none()
        && let Some((slot, runtime)) = store::native_owned_runtime(
            &state.database,
            project_id,
            binding.endpoint.as_deref().expect("ready endpoint"),
            binding
                .server_incarnation
                .as_deref()
                .expect("ready incarnation"),
            &witness.workspace_id,
            &witness.pane_id,
            &witness.tab_id,
            &target.expected_name,
        )?
    {
        // Owned native rows (including shared-model workers) use the queue's
        // cancellation authority, never raw pane.close over a running claim.
        state
            .queue
            .for_project(project_id)?
            .delete_owned_runtime(slot, runtime)
            .await?;
        let hierarchy = herdr
            .confirm_native_agent_absent(&id, &target, durable_id, true)
            .await?;
        store::delete_native_agent_projection(
            &state.database,
            project_id,
            binding.endpoint.as_deref().expect("ready endpoint"),
            durable_id,
            &id,
            &target.tab_id,
            witness.session_file(),
        )?;
        return mutation_hierarchy(state, project_id, &binding, hierarchy);
    }
    if store::native_agent_is_owned(
        &state.database,
        binding.endpoint.as_deref().expect("ready endpoint"),
        binding
            .server_incarnation
            .as_deref()
            .expect("ready incarnation"),
        &witness.workspace_id,
        &witness.pane_id,
        &witness.tab_id,
        witness.session_file(),
    )? {
        return Err(StoreError::ProjectConflict(
            "This physical agent is a managed, shared or quarantined runtime; native mutation is forbidden."
                .into(),
        ).into());
    }
    let hierarchy = herdr
        .mutate_native_agent(
            &witness,
            name.as_deref(),
            std::path::Path::new(binding.cwd.as_deref().expect("ready cwd")),
        )
        .await?;
    if name.is_none() {
        store::delete_native_agent_projection(
            &state.database,
            project_id,
            binding.endpoint.as_deref().expect("ready endpoint"),
            durable_id,
            &id,
            &target.tab_id,
            witness.session_file(),
        )?;
    }
    mutation_hierarchy(state, project_id, &binding, hierarchy)
}

async fn focus_native_agent(
    ApiNativeAgentId(id): ApiNativeAgentId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<FocusNativeAgent>,
) -> Result<Json<HerdrHierarchy>, ApiError> {
    let project = query.project_id.ok_or_else(|| ValidationError::new("project_id is required for focus"))?;
    let target = NativeAgentTarget {
        workspace_id: input.workspace_id,
        tab_id: input.tab_id,
        expected_name: input.expected_name,
    };
    let _operation = state.workspace_operations.lock().await;
    let (source, binding) = native_agent_owner(&state, project, &target).await?;
    let witness = source.native_agent_witness(&id, &target, binding.durable_id.expect("ready durable id")).await?;
    let require_source = || -> Result<(), ApiError> {
        if crate::project_binding::require_ready(&state.database, project)?.workspace_binding != binding {
            return Err(StoreError::ProjectConflict("Project workspace changed during agent focus; refresh.".into()).into());
        }
        store::require_focusable_owner(
            &state.database, project, binding.endpoint.as_deref().expect("ready endpoint"),
            binding.server_incarnation.as_deref().expect("ready incarnation"), &witness,
        )?;
        Ok(())
    };
    require_source()?;
    let hierarchy = source.focus_native_agent(&target, &witness, input.expected_occupancy_id).await?;
    if require_source().is_err() {
        return Err(herdr::HerdrError::OperationUncertain(
            "Project or agent ownership changed during focus; refresh before selecting again.".into(),
        ).into());
    }
    mutation_hierarchy(&state, project, &binding, hierarchy)
}

async fn update_native_agent(
    ApiNativeAgentId(id): ApiNativeAgentId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<UpdateNativeAgent>,
) -> Result<Json<HerdrHierarchy>, ApiError> {
    let name = herdr::validate_agent_name(input.name)?;
    if state.herdr.is_coexistence() && query.project_id.is_none() {
        return Err(ValidationError::new("project_id is required for native mutation in coexistence mode").into());
    }
    let project_id = project(&state.database, query)?;
    mutate_native_agent(
        &state,
        project_id,
        id,
        NativeAgentTarget {
            workspace_id: input.workspace_id,
            tab_id: input.tab_id,
            expected_name: input.expected_name,
        },
        Some(input.expected_occupancy_id),
        Some(name),
    )
    .await
}

async fn delete_native_agent(
    ApiNativeAgentId(id): ApiNativeAgentId,
    State(state): State<AppState>,
    Query(query): Query<DeleteNativeAgentQuery>,
) -> Result<Json<HerdrHierarchy>, ApiError> {
    if state.herdr.is_coexistence() && query.project_id.is_none() {
        return Err(ValidationError::new("project_id is required for native mutation in coexistence mode").into());
    }
    let project_id = project(
        &state.database,
        ProjectQuery {
            project_id: query.project_id,
        },
    )?;
    mutate_native_agent(
        &state,
        project_id,
        id,
        NativeAgentTarget {
            workspace_id: query.workspace_id,
            tab_id: query.tab_id,
            expected_name: query.expected_name,
        },
        query.expected_occupancy_id,
        None,
    )
    .await
}

struct ApiManagedAgentId(Uuid);

impl<S: Send + Sync> FromRequestParts<S> for ApiManagedAgentId {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Path(value) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| ValidationError::new("managed agent ID must be a valid UUID"))?;
        Uuid::parse_str(&value)
            .map(Self)
            .map_err(|_| ValidationError::new("managed agent ID must be a valid UUID").into())
    }
}

async fn list_managed_agents(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<ManagedAgentList>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .managed_agents()
            .await?,
    ))
}

async fn create_managed_agent(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<CreateManagedAgent>,
) -> Result<(StatusCode, Json<ManagedAgent>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(
            state
                .queue
                .for_project(project(&state.database, query)?)?
                .create_managed_agent(input, state.herdr)
                .await?,
        ),
    ))
}

async fn get_managed_agent(
    ApiManagedAgentId(id): ApiManagedAgentId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<ManagedAgent>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .managed_agent(id)
            .await?,
    ))
}

async fn update_managed_agent(
    ApiManagedAgentId(id): ApiManagedAgentId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<UpdateManagedAgent>,
) -> Result<Json<ManagedAgent>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .update_managed_agent(id, input)
            .await?,
    ))
}

async fn control_managed_agent(
    ApiManagedAgentId(id): ApiManagedAgentId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<crate::types::ControlManagedAgent>,
) -> Result<Json<ManagedAgent>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .control_managed_agent(id, input)
            .await?,
    ))
}

async fn delete_managed_agent(
    ApiManagedAgentId(id): ApiManagedAgentId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<StatusCode, ApiError> {
    state
        .queue
        .for_project(project(&state.database, query)?)?
        .delete_managed_agent(id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_context_spaces(
    State(state): State<AppState>,
) -> Result<Json<ContextSpaceList>, ApiError> {
    Ok(Json(store::list_context_spaces(&state.database)?))
}

async fn create_context_space(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<CreateContextSpace>,
) -> Result<(StatusCode, Json<ContextSpace>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(store::create_context_space(&state.database, input)?),
    ))
}

async fn get_context_space(
    ApiContextSpaceId(id): ApiContextSpaceId,
    State(state): State<AppState>,
) -> Result<Json<ContextSpace>, ApiError> {
    Ok(Json(store::get_context_space(&state.database, id)?))
}

async fn update_context_space(
    ApiContextSpaceId(id): ApiContextSpaceId,
    State(state): State<AppState>,
    ApiJson(input): ApiJson<UpdateContextSpace>,
) -> Result<Json<ContextSpace>, ApiError> {
    Ok(Json(store::update_context_space(
        &state.database,
        id,
        input,
    )?))
}

async fn delete_context_space(
    ApiContextSpaceId(id): ApiContextSpaceId,
    State(state): State<AppState>,
) -> Result<StatusCode, ApiError> {
    store::delete_context_space(&state.database, id)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn read_task_context(
    ApiTaskId(task): ApiTaskId,
    State(state): State<AppState>,
    query: Result<axum::extract::Query<ProjectQuery>, axum::extract::rejection::QueryRejection>,
    request: axum::extract::Request,
) -> Result<Json<crate::inspection::ContextReport>, ApiError> {
    // Never echo parser messages from a credential-bearing request, even on bad input.
    let project = query.ok().and_then(|query| query.project_id).ok_or_else(|| ApiError {
        status: StatusCode::BAD_REQUEST,
        detail: json!("A single explicit project_id UUID is required"),
    })?;
    let body = axum::body::to_bytes(request.into_body(), 16 * 1024).await
        .map_err(|_| ValidationError::new("Invalid context read request"))?;
    let request = serde_json::from_slice(&body)
        .map_err(|_| ValidationError::new("Invalid context read request"))?;
    crate::inspection::read(&state.database, &state.inspection_executor, project, task, request)
        .await
        .map(Json)
        .map_err(|error| {
            use crate::inspection::InspectionError::*;
            let (status, code) = match error {
                Denied => (StatusCode::FORBIDDEN, "context_denied"),
                NotFound => (StatusCode::NOT_FOUND, "context_not_found"),
                Internal => (StatusCode::INTERNAL_SERVER_ERROR, "context_internal"),
            };
            ApiError { status, detail: json!({"code":code,"message":error.to_string()}) }
        })
}

async fn draft_request<T: serde::de::DeserializeOwned>(
    query: Result<axum::extract::Query<ProjectQuery>, axum::extract::rejection::QueryRejection>,
    request: axum::extract::Request,
    limit: usize,
) -> Result<(Uuid, T), ApiError> {
    // There is no authenticated browser reader. Do not accept a browser bearer.
    if request.headers().contains_key(header::ORIGIN) || request.headers().contains_key("sec-fetch-site") {
        return Err(draft_error(crate::inspection::draft::DraftError::Denied));
    }
    let project = query.ok().and_then(|query| query.project_id).ok_or_else(|| ApiError {
        status: StatusCode::BAD_REQUEST,
        detail: json!("A single explicit project_id UUID is required"),
    })?;
    let body = axum::body::to_bytes(request.into_body(), limit).await
        .map_err(|_| ValidationError::new("Invalid context draft request"))?;
    let input = serde_json::from_slice(&body).map_err(|_| ValidationError::new("Invalid context draft request"))?;
    Ok((project, input))
}

async fn open_task_context_draft(
    ApiTaskId(task): ApiTaskId,
    State(state): State<AppState>,
    query: Result<axum::extract::Query<ProjectQuery>, axum::extract::rejection::QueryRejection>,
    request: axum::extract::Request,
) -> Result<Json<crate::inspection::draft::DraftSlot>, ApiError> {
    let (project, input): (_, crate::inspection::ContextReadRequest) = draft_request(query, request, 16 * 1024).await?;
    crate::inspection::draft::open(&state.database, project, task, &input.owner, &input.grant)
        .await.map(Json).map_err(draft_error)
}

async fn save_task_context_draft(
    ApiTaskId(task): ApiTaskId,
    State(state): State<AppState>,
    query: Result<axum::extract::Query<ProjectQuery>, axum::extract::rejection::QueryRejection>,
    request: axum::extract::Request,
) -> Result<Json<crate::inspection::draft::ContextDraft>, ApiError> {
    let (project, input) = draft_request(query, request, crate::inspection::draft::BODY_LIMIT).await?;
    crate::inspection::draft::save(&state.database, &state.inspection_executor, project, task, input)
        .await.map(Json).map_err(draft_error)
}

fn draft_error(error: crate::inspection::draft::DraftError) -> ApiError {
    use crate::inspection::draft::DraftError::*;
    let (status, code) = match error {
        Denied => (StatusCode::FORBIDDEN, "context_denied"),
        Conflict => (StatusCode::CONFLICT, "context_draft_conflict"),
        Invalid(_) => (StatusCode::UNPROCESSABLE_ENTITY, "context_draft_invalid"),
        Internal => (StatusCode::INTERNAL_SERVER_ERROR, "context_internal"),
    };
    ApiError { status, detail: json!({"code":code,"message":error.to_string()}) }
}

#[derive(serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct GoalAttemptList {
    pub attempts: Vec<crate::types::GoalAttempt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recoveries: Vec<crate::types::WorkerRecovery>,
}

async fn list_task_goal_attempts(
    ApiTaskId(id): ApiTaskId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<GoalAttemptList>, ApiError> {
    let project = project(&state.database, query)?;
    let attempts = store::goal_attempts_in(&state.database, project, id)?;
    let recoveries = store::worker_recoveries(&state.database, project, id)?;
    Ok(Json(GoalAttemptList { attempts, recoveries }))
}

async fn list_task_context_spaces(
    ApiTaskId(id): ApiTaskId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<TaskContextSpaceList>, ApiError> {
    Ok(Json(store::task_context_spaces_in(
        &state.database,
        project(&state.database, query)?,
        id,
    )?))
}

async fn assign_task_context_space(
    ApiTaskId(id): ApiTaskId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<AssignContextSpace>,
) -> Result<Json<Task>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .assign_context_space(id, input)
            .await?,
    ))
}

async fn unassign_task_context_space(
    ApiTaskContextId {
        task_id,
        context_space_id,
    }: ApiTaskContextId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<Task>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .unassign_context_space(task_id, context_space_id)
            .await?,
    ))
}

async fn list_tasks(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<TaskList>, ApiError> {
    let project_id = project(&state.database, query)?;
    let mut snapshot = store::snapshot_in_at(&state.database, project_id, Some(crate::execution_support::now_ms()))?;
    let queue = state.queue.for_project(project_id)?;
    queue.overlay_task_snapshots(&mut snapshot.tasks);
    Ok(Json(snapshot))
}

async fn create_task(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<CreateTask>,
) -> Result<(StatusCode, Json<Task>), ApiError> {
    let project_id = project(&state.database, query)?;
    Ok((
        StatusCode::CREATED,
        Json(
            state
                .queue
                .for_project(project_id)?
                .create(input, state.herdr)
                .await?,
        ),
    ))
}

async fn duplicate_task(
    ApiTaskId(id): ApiTaskId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(_input): ApiJson<Empty>,
) -> Result<(StatusCode, Json<Task>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(
            state
                .queue
                .for_project(project(&state.database, query)?)?
                .duplicate(id)
                .await?,
        ),
    ))
}

async fn reorder_tasks(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<ReorderTasks>,
) -> Result<Json<TaskList>, ApiError> {
    let queue = state.queue.for_project(project(&state.database, query)?)?;
    let mut snapshot = queue.reorder(input).await?;
    queue.overlay_task_snapshots(&mut snapshot.tasks);
    Ok(Json(snapshot))
}

async fn create_task_list(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<CreateTaskList>,
) -> Result<(StatusCode, Json<TaskList>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(
            state
                .queue
                .for_project(project(&state.database, query)?)?
                .generate_list(input, state.herdr)
                .await?,
        ),
    ))
}

async fn update_task(
    ApiTaskId(id): ApiTaskId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<UpdateTask>,
) -> Result<Json<Task>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .update(id, input, state.herdr)
            .await?,
    ))
}

async fn set_task_status(
    ApiTaskId(id): ApiTaskId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(change): ApiJson<SetStatus>,
) -> Result<Json<TaskStatusResult>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .set_status(id, change.status)
            .await?,
    ))
}

async fn delete_task(
    ApiTaskId(id): ApiTaskId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<StatusCode, ApiError> {
    state
        .queue
        .for_project(project(&state.database, query)?)?
        .delete(id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn cleanup_completed_tasks(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    request: Request<axum::body::Body>,
) -> Result<Json<CleanupCompletedResponse>, ApiError> {
    if query.project_id.is_none() {
        return Err(ValidationError::new("project_id is required for Done cleanup").into());
    }
    if axum::body::to_bytes(request.into_body(), 0).await.is_err() {
        return Err(ValidationError::new("Done cleanup does not accept a body or task/owner filters").into());
    }
    let project_id = project(&state.database, query)?;
    Ok(Json(state.queue.for_project(project_id)?.cleanup_completed().await?))
}

async fn list_models(State(state): State<AppState>, Query(query): Query<ProjectQuery>) -> Result<Json<serde_json::Value>, ApiError> {
    let (source, scope) = hierarchy_scope(&state, query.project_id).await?;
    Ok(Json(
        crate::model_catalog::discover_for(&source, scope.as_ref().and_then(|p| p.workspace_binding.cwd.as_deref()).map(std::path::Path::new), None)
            .await
            .map_err(QueueError::Unavailable)?,
    ))
}
async fn connection_defaults(
    State(state): State<AppState>,
) -> Result<Json<crate::routing::ConnectionDefaults>, ApiError> {
    Ok(Json(crate::routing::defaults(&state.database)?))
}

async fn browse_connection_files(
    ApiJson(input): ApiJson<BrowseInput>,
) -> Result<Json<BrowseResponse>, ApiError> {
    Ok(Json(routing_code::browse(input).await?))
}
async fn inspect_connection_file(
    ApiJson(input): ApiJson<InspectInput>,
) -> Result<Json<InspectResponse>, ApiError> {
    Ok(Json(routing_code::inspect(input).await?))
}

async fn list_connections(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(
        json!({"connections":state.queue.for_project(project(&state.database, query)?)?.connections().await?}),
    ))
}
async fn create_connection(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<SaveBody>,
) -> Result<Json<Connection>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .save_connection(None, input)
            .await?,
    ))
}
async fn get_connection(
    ApiConnectionId(id): ApiConnectionId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<Connection>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .connection(id)
            .await?,
    ))
}
async fn update_connection(
    ApiConnectionId(id): ApiConnectionId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<SaveBody>,
) -> Result<Json<Connection>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .save_connection(Some(id), input)
            .await?,
    ))
}
async fn delete_connection(
    ApiConnectionId(id): ApiConnectionId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<StatusCode, ApiError> {
    state
        .queue
        .for_project(project(&state.database, query)?)?
        .delete_connection(id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn create_connection_generation(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<GenerationInput>,
) -> Result<Json<Generation>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .generate_connection(input.configuration)
            .await?,
    ))
}
async fn list_connection_generations(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(
        json!({"generations":state.queue.for_project(project(&state.database, query)?)?.connection_generations().await?}),
    ))
}
async fn get_connection_generation(
    ApiConnectionId(id): ApiConnectionId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<Generation>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .connection_generation(id)
            .await?,
    ))
}
async fn cancel_connection_generation(
    ApiConnectionId(id): ApiConnectionId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(_): ApiJson<Empty>,
) -> Result<Json<Generation>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .cancel_connection_generation(id)
            .await?,
    ))
}
async fn list_connection_decisions(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(
        json!({"decisions":state.queue.for_project(project(&state.database, query)?)?.connection_decisions().await?}),
    ))
}
async fn resolve_connection_decision(
    ApiConnectionId(id): ApiConnectionId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<ResolveInput>,
) -> Result<Json<Decision>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .resolve_connection_decision(id, input.choice)
            .await?,
    ))
}
async fn control_connection_decision(
    ApiConnectionId(id): ApiConnectionId,
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
    ApiJson(input): ApiJson<DecisionControl>,
) -> Result<Json<Decision>, ApiError> {
    Ok(Json(
        state
            .queue
            .for_project(project(&state.database, query)?)?
            .control_connection_decision(id, input)
            .await?,
    ))
}

struct ApiProjectId(Uuid);
impl<S: Send + Sync> FromRequestParts<S> for ApiProjectId {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Path(value) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| ValidationError::new("project ID must be a valid UUID"))?;
        Uuid::parse_str(&value)
            .map(Self)
            .map_err(|_| ValidationError::new("project ID must be a valid UUID").into())
    }
}

struct ApiConnectionId(Uuid);
impl<S: Send + Sync> FromRequestParts<S> for ApiConnectionId {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Path(value) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| ValidationError::new("connection resource ID must be a valid UUID"))?;
        Uuid::parse_str(&value)
            .map(Self)
            .map_err(|_| ValidationError::new("connection resource ID must be a valid UUID").into())
    }
}

struct ApiTaskId(Uuid);
impl<S: Send + Sync> FromRequestParts<S> for ApiTaskId {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Path(value) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| ValidationError::new("task ID must be a valid UUID"))?;
        Uuid::parse_str(&value)
            .map(Self)
            .map_err(|_| ValidationError::new("task ID must be a valid UUID").into())
    }
}

struct ApiContextSpaceId(Uuid);
impl<S: Send + Sync> FromRequestParts<S> for ApiContextSpaceId {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Path(value) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| ValidationError::new("context space ID must be a valid UUID"))?;
        Uuid::parse_str(&value)
            .map(Self)
            .map_err(|_| ValidationError::new("context space ID must be a valid UUID").into())
    }
}

struct ApiTaskContextId {
    task_id: Uuid,
    context_space_id: Uuid,
}
impl<S: Send + Sync> FromRequestParts<S> for ApiTaskContextId {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Path((task_id, context_space_id)) =
            Path::<(String, String)>::from_request_parts(parts, state)
                .await
                .map_err(|_| {
                    ValidationError::new("task ID and context space ID must be valid UUIDs")
                })?;
        Ok(Self {
            task_id: Uuid::parse_str(&task_id)
                .map_err(|_| ValidationError::new("task ID must be a valid UUID"))?,
            context_space_id: Uuid::parse_str(&context_space_id)
                .map_err(|_| ValidationError::new("context space ID must be a valid UUID"))?,
        })
    }
}

struct ApiJson<T>(T);
impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned,
{
    type Rejection = ApiError;
    async fn from_request(
        request: axum::extract::Request,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Json(value) = Json::<serde_json::Value>::from_request(request, state)
            .await
            .map_err(|rejection: JsonRejection| ApiError {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                detail: json!(rejection.body_text()),
            })?;
        crate::types::validate_authoring_scope(std::any::type_name::<T>(), &value)?;
        serde_json::from_value(value)
            .map(Self)
            .map_err(|error| ApiError {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                detail: json!(error.to_string()),
            })
    }
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    detail: serde_json::Value,
}

impl From<ValidationError> for ApiError {
    fn from(value: ValidationError) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: json!(value.to_string()),
        }
    }
}

impl From<StoreError> for ApiError {
    fn from(value: StoreError) -> Self {
        match value {
            StoreError::NotFound => Self {
                status: StatusCode::NOT_FOUND,
                detail: json!({"code": "task_not_found", "message": "Task not found"}),
            },
            StoreError::ProjectNotFound => Self {
                status: StatusCode::NOT_FOUND,
                detail: json!({"code": "project_not_found", "message": "Project not found"}),
            },
            StoreError::ManagedAgentNotFound => Self {
                status: StatusCode::NOT_FOUND,
                detail: json!({"code": "managed_agent_not_found", "message": "Managed agent not found"}),
            },
            StoreError::ManagedAgentConflict(message) => Self {
                status: StatusCode::CONFLICT,
                detail: json!({"code": "managed_agent_conflict", "message": message}),
            },
            StoreError::ProjectConflict(message) => Self {
                status: StatusCode::CONFLICT,
                detail: json!({"code": "project_conflict", "message": message}),
            },
            StoreError::ContextNotFound => Self {
                status: StatusCode::NOT_FOUND,
                detail: json!({"code": "context_space_not_found", "message": "Context space not found"}),
            },
            StoreError::ContextAssignmentNotFound => Self {
                status: StatusCode::NOT_FOUND,
                detail: json!({"code": "context_assignment_not_found", "message": "Context assignment not found"}),
            },
            StoreError::DoingConflict | StoreError::RunningConflict => Self {
                status: StatusCode::CONFLICT,
                detail: json!({"code": "task_conflict", "message": value.to_string()}),
            },
            StoreError::TaskContentConflict => Self {
                status: StatusCode::CONFLICT,
                detail: json!({"code": "task_content_conflict", "message": value.to_string()}),
            },
            StoreError::OrderingConflict => Self {
                status: StatusCode::CONFLICT,
                detail: json!({"code": "task_order_conflict", "message": value.to_string()}),
            },
            StoreError::Conflict(message) => Self {
                status: StatusCode::CONFLICT,
                detail: json!({"code": "context_conflict", "message": message}),
            },
            StoreError::ContextFile(message) => Self {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                detail: json!({"code": "context_file_error", "message": message}),
            },
            StoreError::Validation(error) => error.into(),
            StoreError::Routing(error) => error.into(),
            StoreError::Io(error) => {
                eprintln!("Task storage failure: {error}");
                Self {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    detail: json!("Internal server error"),
                }
            }
            StoreError::Sql(error) => {
                eprintln!("Task storage failure: {error}");
                Self {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    detail: json!("Internal server error"),
                }
            }
        }
    }
}

impl From<SaveError> for ApiError {
    fn from(value: SaveError) -> Self {
        let (status, code) = match &value {
            SaveError::NotFound(_) => (StatusCode::NOT_FOUND, "project_save_not_found"),
            SaveError::Invalid(_) => (StatusCode::UNPROCESSABLE_ENTITY, "project_save_invalid"),
            SaveError::Conflict(_) => (StatusCode::CONFLICT, "project_save_conflict"),
            SaveError::Io(_) | SaveError::Internal(_) => {
                eprintln!("Project save failure: {value}");
                return Self {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    detail: json!("Internal server error"),
                };
            }
        };
        Self {
            status,
            detail: json!({"code": code, "message": value.to_string()}),
        }
    }
}

impl From<tokio::task::JoinError> for ApiError {
    fn from(value: tokio::task::JoinError) -> Self {
        eprintln!("API worker failure: {value}");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            detail: json!("Internal server error"),
        }
    }
}

impl From<HerdrError> for ApiError {
    fn from(value: HerdrError) -> Self {
        Self {
            status: match &value {
                HerdrError::NativeAgentNotFound => StatusCode::NOT_FOUND,
                HerdrError::NativeAgentConflict(_) => StatusCode::CONFLICT,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            },
            detail: json!(value.to_string()),
        }
    }
}

impl From<crate::maintenance::MaintenanceError> for ApiError {
    fn from(value: crate::maintenance::MaintenanceError) -> Self {
        match value {
            crate::maintenance::MaintenanceError::Conflict(message) => Self {
                status: StatusCode::CONFLICT,
                detail: json!({"code": "maintenance_conflict", "message": message}),
            },
            crate::maintenance::MaintenanceError::Store(error) => error.into(),
        }
    }
}

impl From<QueueError> for ApiError {
    fn from(value: QueueError) -> Self {
        match value {
            QueueError::Store(error) => error.into(),
            QueueError::Herdr(error) => error.into(),
            QueueError::Execution(error) => error.into(),
            QueueError::Maintenance(error) => error.into(),
            QueueError::Unavailable(error) => Self {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: json!(error),
            },
        }
    }
}

impl From<ExecutionError> for ApiError {
    fn from(value: ExecutionError) -> Self {
        let (status, code) = match &value {
            ExecutionError::Validation(_) => (StatusCode::UNPROCESSABLE_ENTITY, "execution_validation"),
            ExecutionError::Conflict(_) => (StatusCode::CONFLICT, "execution_conflict"),
            ExecutionError::NotFound => (StatusCode::NOT_FOUND, "execution_not_found"),
            ExecutionError::Sql(_) | ExecutionError::Json(_) => {
                eprintln!("Execution storage failure: {value}");
                return Self {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    detail: json!("Internal server error"),
                };
            }
        };
        Self {
            status,
            detail: json!({"code":code,"message":value.to_string()}),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        error(self.status, self.detail)
    }
}

fn error(status: StatusCode, detail: serde_json::Value) -> Response {
    let mut response = (status, Json(json!({"detail": detail}))).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn decode_task_body<T: serde::de::DeserializeOwned>(
        value: serde_json::Value,
    ) -> Result<T, ApiError> {
        let request = axum::extract::Request::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from(value.to_string()))
            .unwrap();
        ApiJson::<T>::from_request(request, &())
            .await
            .map(|body| body.0)
    }

    #[tokio::test]
    async fn task_prerequisite_requests_distinguish_omission_clear_and_null() {
        let create = decode_task_body::<CreateTask>(json!({"title":"Ordinary"}))
            .await
            .unwrap_or_else(|error| panic!("{}", error.detail));
        assert!(create.prerequisite_ids.is_empty());
        let update = decode_task_body::<UpdateTask>(json!({"title":"Ordinary"}))
            .await
            .unwrap_or_else(|error| panic!("{}", error.detail));
        assert!(update.prerequisite_ids.is_missing());
        let clear =
            decode_task_body::<UpdateTask>(json!({"title":"Ordinary","prerequisite_ids":[]}))
                .await
                .unwrap_or_else(|error| panic!("{}", error.detail))
                .normalize()
                .unwrap();
        assert_eq!(
            clear.prerequisite_ids,
            crate::types::Patch::Value(Some(Vec::new()))
        );
        let create_null =
            decode_task_body::<CreateTask>(json!({"title":"Ordinary","prerequisite_ids":null}))
                .await
                .err()
                .expect("null must reject");
        assert_eq!(create_null.status, StatusCode::UNPROCESSABLE_ENTITY);
        let update_null =
            decode_task_body::<UpdateTask>(json!({"title":"Ordinary","prerequisite_ids":null}))
                .await
                .and_then(|value| value.normalize().map_err(ApiError::from))
                .err()
                .expect("null must reject");
        assert_eq!(update_null.status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn task_requests_reject_authored_blockers_and_scope_overrides() {
        for field in ["blocked_by", "project_id", "space_id", "space_name"] {
            let value = json!({"title":"Ordinary",field:null});
            let create = decode_task_body::<CreateTask>(value.clone())
                .await
                .err()
                .unwrap_or_else(|| panic!("create accepted {field}"));
            assert_eq!(create.status, StatusCode::UNPROCESSABLE_ENTITY);
            let update = decode_task_body::<UpdateTask>(value)
                .await
                .err()
                .unwrap_or_else(|| panic!("update accepted {field}"));
            assert_eq!(update.status, StatusCode::UNPROCESSABLE_ENTITY);
        }
    }

    #[derive(Default)]
    struct IdleExecutor {
        release_slot: Option<Box<dyn Fn(Uuid, String, Uuid) -> crate::queue::CloseFuture + Send + Sync>>,
    }

    impl crate::queue::TaskExecutor for IdleExecutor {
        fn provision_managed_agent(&self, _agent: ManagedAgent) -> crate::queue::CloseFuture {
            self.ready(_agent.project_id)
        }
        fn ready(&self, _: Uuid) -> crate::queue::CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn release_managed_agent(&self, _project: Uuid, _owner: Uuid) -> crate::queue::CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn force_release_slot(&self, project: Uuid, slot: String, runtime: Uuid) -> crate::queue::CloseFuture {
            match &self.release_slot {
                Some(release) => release(project, slot, runtime),
                None => Box::pin(async { Err("Unexpected owned runtime release".into()) }),
            }
        }
        fn select_managed_model(
            &self,
            _project: Uuid,
            _owner: Uuid,
            model: String,
        ) -> crate::queue::ModelChangeFuture {
            Box::pin(async move {
                if model == "provider/model" {
                    Ok(())
                } else {
                    Err(store::StoreError::from(ValidationError::new("Unavailable model")).into())
                }
            })
        }
        fn execute(
            &self,
            _task: Task,
            _cancellation: crate::queue::Cancellation,
        ) -> crate::queue::ExecutionFuture {
            panic!("Paused API persistence fixtures must not execute tasks")
        }
        fn cancel(&self, _task: Task) -> crate::queue::CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> crate::queue::CloseFuture {
            Box::pin(async { Ok(()) })
        }
    }

    fn test_state(source: &crate::project_binding::tests::Server) -> AppState {
        let database = source.database();
        crate::usage::save_policy(
            &database,
            &UsageGuardPolicy {
                enabled: false,
                ..UsageGuardPolicy::default()
            },
        )
        .unwrap();

        let usage = UsageMonitor::start(database.clone(), source.directory().to_owned());
        let (workspace_changes, _) = tokio::sync::watch::channel(ProjectChanges {
            revision: Uuid::new_v4(),
            listing: ProjectList {
                projects: Vec::new(),
                selected_project_id: None,
            },
            error: None,
        });
        AppState {
            queue: ProjectQueues::new(database.clone(), Arc::new(IdleExecutor::default()), usage.gate()),
            inspection_executor: Arc::new(VerifiedOmpExecutor::new(
                database.clone(), source.directory().to_owned(), usage.gate(),
                "http://127.0.0.1:0".to_owned(),
            )),
            database,
            save_directory: source.directory().join("saves"),
            herdr: source.herdr.clone(),
            usage,
            workspace_operations: Arc::new(tokio::sync::Mutex::new(())),
            workspace_errors: Default::default(),
            workspace_changes,
            screenshots: Arc::new(crate::screenshots::Screenshots::new(source.directory())),
        }
    }

    async fn server() -> (String, tokio::task::JoinHandle<()>) {
        let source = crate::project_binding::tests::Server::start(false);
        let state = test_state(&source);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        state
            .synchronize_workspaces(&source.herdr)
            .await
            .unwrap_or_else(|error| panic!("Workspace synchronization failed: {}", error.detail));
        let handle = tokio::spawn(async move {
            let _source = source;
            axum::serve(listener, router(state)).await.unwrap();
        });
        (format!("http://{address}"), handle)
    }

    #[tokio::test]
    async fn context_read_never_defaults_scope_or_echoes_request_credentials() {
        let (base, server) = server().await;
        let client = reqwest::Client::new();
        let id = Uuid::new_v4();
        let url = format!("{base}/api/tasks/{id}/context");
        let secret = "ab".repeat(32);
        let input = json!({"owner":{"kind":"managed","agent_id":id},"grant":secret});
        for (scope, body, status) in [
            (String::new(), input.clone(), StatusCode::BAD_REQUEST),
            (format!("?project_id={id}&project_id={id}"), input.clone(), StatusCode::BAD_REQUEST),
            (format!("?project_id={id}"), json!({"owner":{"kind":secret},"grant":secret}), StatusCode::UNPROCESSABLE_ENTITY),
            (format!("?project_id={id}"), input, StatusCode::FORBIDDEN),
        ] {
            let response = client.post(format!("{url}{scope}")).json(&body).send().await.unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert!(!response.text().await.unwrap().contains(&secret));
        }
        server.abort();
    }

    fn native_fixture_agent(
        pane: &str,
        tab: &str,
        name: &str,
        file: &std::path::Path,
    ) -> serde_json::Value {
        json!({
            "pane_id":pane,"workspace_id":"w1","tab_id":tab,
            "terminal_id":format!("terminal-{pane}"),"name":name,"agent":"omp",
            "occupancy_id":Uuid::new_v4(),
            "agent_session":{"source":"herdr:omp","agent":"omp","kind":"path","value":file},
            "launch_pending":false,
        })
    }

    #[tokio::test]
    async fn scoped_native_commands_never_use_the_other_sources_identical_pane() {
        use crate::project_binding::tests::Server;
        let legacy = Server::start(false);
        let private = Server::start(false);
        let legacy_endpoint = legacy.herdr.binding_connection().await.unwrap().endpoint;
        let private_endpoint = private.herdr.binding_connection().await.unwrap().endpoint;
        let agent = |server: &Server| native_fixture_agent("w1:p1", "t1", "Same", &server.directory().join("journal"));
        let a = agent(&legacy);
        let b = agent(&private);
        legacy.set_native_agents(vec![a.clone()]).await;
        private.set_native_agents(vec![b.clone()]).await;
        let mut state = test_state(&legacy);
        state.herdr = legacy.herdr.with_test_sources(&legacy_endpoint, &private_endpoint);
        let (base, state, server) = serve_fixture_state(state).await;
        state.synchronize_workspaces(&state.herdr.private_editor().unwrap()).await
            .unwrap_or_else(|e| panic!("{}", e.detail));
        let projects = store::projects(&state.database).unwrap().0;
        let project = |endpoint: &str| projects.iter()
            .find(|p| p.workspace_binding.endpoint.as_deref() == Some(endpoint)).unwrap().id;
        let client = reqwest::Client::new();
        let fetch = |id| client.get(format!("{base}/api/hierarchy?project_id={id}")).send();
        for (endpoint, native) in [(&legacy_endpoint, &a), (&private_endpoint, &b)] {
            let h: HerdrHierarchy = fetch(project(endpoint)).await.unwrap().error_for_status().unwrap().json().await.unwrap();
            assert_eq!(h.workspaces.len(), 1);
            assert_eq!(h.workspaces[0].endpoint, *endpoint);
            assert_eq!(h.agents.len(), 1);
            assert_eq!(h.agents[0].occupancy_id, native["occupancy_id"].as_str().unwrap().parse().ok());
            assert!(!h.agents[0].context_eligible, "source choice and verified occupancy are not enrollment");
        }
        let old = project(&legacy_endpoint);
        for (path, input) in [
            ("managed-agents", json!({"name":"New","model":"fixture/model","color":"#89b4fa"})),
            ("hierarchy/agents", json!({"name":"New","model":"fixture/model","pane_id":"w1:p1"})),
        ] {
            let refused = client.post(format!("{base}/api/{path}?project_id={old}"))
                .json(&input).send().await.unwrap();
            assert_eq!(refused.status(), StatusCode::CONFLICT);
            assert!(refused.text().await.unwrap().contains("Editable workspace"));
        }
        assert_eq!(private.native_mutations().await, 0);
        assert_eq!(legacy.native_mutations().await, 0);
        let mutate = |id, occupancy: &serde_json::Value| client.put(format!("{base}/api/hierarchy/agents/w1%3Ap1?project_id={id}"))
            .json(&json!({"workspace_id":"w1","tab_id":"t1","expected_name":"Same","name":"Changed","expected_occupancy_id":occupancy})).send();
        assert!(!mutate(project(&legacy_endpoint), &b["occupancy_id"]).await.unwrap().status().is_success());
        mutate(project(&private_endpoint), &b["occupancy_id"]).await.unwrap().error_for_status().unwrap();
        assert_eq!(private.native_mutations().await, 1);
        assert_eq!(legacy.native_mutations().await, 0);
        drop(private);
        assert!(!fetch(project(&private_endpoint)).await.unwrap().status().is_success());
        assert!(fetch(project(&legacy_endpoint)).await.unwrap().status().is_success());
        assert_eq!(legacy.native_mutations().await, 0);
        server.abort();
    }

    #[tokio::test]
    async fn a_pre_upgrade_primary_operation_is_never_retried_on_editable() {
        use crate::types::{CreateProjectQuery, NativeSourceChoice, WorkspaceBindingStatus};
        use crate::project_binding::tests::Server;
        let legacy = Server::start(true); // The native create happened but its reply was lost.
        let editor = Server::start(false);
        let mut state = test_state(&legacy);
        let input = CreateProject { name: None, operation_id: Uuid::new_v4() };
        let (_, Json(old)) = create_project(State(state.clone()), Query(CreateProjectQuery::default()), ApiJson(input.clone())).await.unwrap();
        assert_eq!(old.workspace_binding.status, WorkspaceBindingStatus::Uncertain);
        let legacy_assertion = CreateProjectQuery { native_source: Some(NativeSourceChoice::Legacy) };
        let (_, Json(single_replay)) = create_project(State(state.clone()), Query(legacy_assertion), ApiJson(input.clone())).await.unwrap();
        assert_eq!(single_replay, old);

        let projects = store::projects(&state.database).unwrap();
        let legacy_before = legacy.snapshot().await;
        let editor_before = editor.snapshot().await;
        state.herdr = legacy.paired_with(&editor);
        for assertion in [None, Some(NativeSourceChoice::PrivateEditor), Some(NativeSourceChoice::Legacy)] {
            let result = create_project(State(state.clone()), Query(CreateProjectQuery { native_source: assertion }), ApiJson(input.clone())).await;
            assert_eq!(result.unwrap_err().status, StatusCode::CONFLICT);
        }
        assert_eq!(editor.snapshot().await, editor_before);
        assert_eq!(legacy.snapshot().await, legacy_before);
        assert_eq!(store::projects(&state.database).unwrap(), projects);
        state.queue.shutdown().await.unwrap();
        state.usage.shutdown().await;
    }

    #[tokio::test]
    async fn project_routes_use_only_the_installation_creation_source() {
        use crate::project_binding::{self, tests::Server};
        use crate::types::{ProjectNativeSource, ProjectSourceKind, ProjectEditorCapability};
        let legacy = Server::start(false);
        let private = Server::start(false);
        let mut state = test_state(&legacy);
        let client = reqwest::Client::new();
        let create = CreateProject { name: Some("Same name".into()), operation_id: Uuid::new_v4() };
        let selector = crate::types::CreateProjectQuery { native_source: Some(crate::types::NativeSourceChoice::PrivateEditor) };
        let refusal = create_project(State(state.clone()), Query(selector), ApiJson(create.clone())).await.unwrap_err();
        assert_eq!(refusal.status, StatusCode::CONFLICT);
        assert_eq!(legacy.snapshot().await["workspaces"].as_array().unwrap().len(), 1);

        state.herdr = legacy.paired_with(&private);
        let editor = state.herdr.private_editor().unwrap();
        state.synchronize_workspaces(&editor).await.unwrap();
        let (base, state, server) = serve_fixture_state(state).await;
        let path = format!("{base}/api/projects");
        let post = |query: &str, input: &CreateProject| client.post(format!("{path}{query}")).json(input).send();
        let initial = current_projects(&state.database).unwrap();
        assert_eq!(initial.projects.len(), 2);
        for p in &initial.projects {
            let status: ProjectNativeSource = client.get(format!("{base}/api/project-native-source?project_id={}", p.id))
                .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
            assert!(status.private_creation_enabled);
            if p.workspace_binding.endpoint.as_deref() == editor.configured_endpoint() {
                assert_eq!((status.source, status.editor), (ProjectSourceKind::PrivateEditor, ProjectEditorCapability::RequiresLiveAttestation));
            } else {
                assert_eq!((status.source, status.editor), (ProjectSourceKind::Legacy, ProjectEditorCapability::NotInstrumented));
            }
        }
        for query in ["?native_source=unknown", "?native_source=legacy&native_source=private_editor", "?endpoint=/tmp/no"] {
            assert_eq!(post(query, &create).await.unwrap().status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(client.get(format!("{base}/api/project-native-source")).send().await.unwrap().status(), StatusCode::BAD_REQUEST);
        let before = store::projects(&state.database).unwrap();
        assert_eq!(post("?native_source=legacy", &create).await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(store::projects(&state.database).unwrap(), before);
        // No terminal viewer has advertised this exact pair. Reject before any
        // native or durable intent; reopening the viewer permits the same UUID.
        let invisible = post("", &create).await.unwrap();
        assert_eq!(invisible.status(), StatusCode::CONFLICT);
        assert!(invisible.text().await.unwrap().contains("normal Herdr workspace viewer"));
        assert_eq!(store::projects(&state.database).unwrap(), before);
        let _viewer = editor.serve_test_viewer();
        let created: Project = post("", &create).await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert_eq!(created.workspace_binding.endpoint.as_deref(), editor.configured_endpoint());
        let replay: Project = post("?native_source=private_editor", &create).await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert_eq!(replay, created);
        assert_eq!(private.snapshot().await["workspaces"].as_array().unwrap().len(), 2);
        assert_eq!(legacy.snapshot().await["workspaces"].as_array().unwrap().len(), 1);
        let saved: SavedProject = client.post(format!("{base}/api/project-saves?project_id={}", created.id))
            .json(&json!({})).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        let load = |query: &str| client.post(format!("{base}/api/project-load{query}"))
            .json(&json!({"filename":saved.filename})).send();
        assert_eq!(load("?native_source=private_editor").await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(client.delete(format!("{path}/{}?native_source=legacy", created.id)).send().await.unwrap().status(), StatusCode::BAD_REQUEST);

        // If the source fails after Load commits but before its native intent,
        // a legacy inventory refresh must not provision the unbound import.
        private.refuse_second_list().await;
        let loaded: LoadedProject = load("").await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert_ne!(loaded.project.id, created.id);
        assert!(loaded.project.workspace_binding.endpoint.is_none());
        state.synchronize_workspaces(&state.herdr).await.unwrap();
        assert_eq!(project_binding::project(&state.database, loaded.project.id).unwrap(), loaded.project);
        assert_eq!(client.get(format!("{base}/api/project-native-source?project_id={}", loaded.project.id))
            .send().await.unwrap().status(), StatusCode::CONFLICT);
        state.synchronize_workspaces(&editor).await.unwrap();
        let recovered = project_binding::project(&state.database, loaded.project.id).unwrap();
        assert_eq!(recovered.workspace_binding.endpoint.as_deref(), editor.configured_endpoint());
        assert_eq!(recovered.workspace_binding.status, crate::types::WorkspaceBindingStatus::Ready);

        // A missing row awaiting teardown is NOT cleanup authority for a
        // healthy neighbor. Nor is an error at the original source.
        private.override_snapshot(Some(json!({"identity_version":1,"workspaces":[]}))).await;
        project_binding::discover(&state.database, &editor).await.unwrap();
        state.synchronize_workspaces(&state.herdr).await.unwrap();
        store::require_project(&state.database, created.id).unwrap();
        private.override_snapshot(Some(json!({"identity_version":0,"workspaces":[]}))).await;
        assert!(state.synchronize_workspaces(&editor).await.is_err());
        store::require_project(&state.database, created.id).unwrap();
        private.override_snapshot(None).await;
        state.synchronize_workspaces(&editor).await.unwrap();

        let old = initial.projects.iter().find(|p| p.workspace_binding.endpoint.as_deref() == state.herdr.configured_endpoint()).unwrap();
        let before = project_binding::project(&state.database, old.id).unwrap();
        drop(private);
        assert!(state.synchronize_workspaces(&editor).await.is_err());
        let projects: ProjectList = client.get(&path).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert!(projects.projects.iter().any(|p| p.id == created.id));
        let fresh = CreateProject { name: None, operation_id: Uuid::new_v4() };
        let membership = store::projects(&state.database).unwrap();
        for query in ["", "?native_source=private_editor"] {
            assert_eq!(post(query, &fresh).await.unwrap().status(), StatusCode::CONFLICT);
        }
        assert_eq!(load("").await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(store::projects(&state.database).unwrap(), membership);
        assert_eq!(legacy.snapshot().await["workspaces"].as_array().unwrap().len(), 1);
        state.publish_workspaces(Some(("Editable", Some("Disconnected".into()))));
        state.publish_workspaces(None);
        assert!(state.workspace_changes.borrow().error.as_deref().unwrap().contains("Editable"));
        assert_eq!(project_binding::project(&state.database, old.id).unwrap(), before);
        server.abort();
        state.queue.shutdown().await.unwrap();
        state.usage.shutdown().await;
    }

    async fn serve_native_fixture(
        source: &crate::project_binding::tests::Server,
    ) -> (String, AppState, tokio::task::JoinHandle<()>) {
        serve_fixture_state(test_state(source)).await
    }

    async fn serve_fixture_state(
        state: AppState,
    ) -> (String, AppState, tokio::task::JoinHandle<()>) {
        state
            .synchronize_workspaces(&state.herdr)
            .await
            .unwrap_or_else(|error| panic!("{}", error.detail));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = router(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, state, server)
    }

    #[tokio::test]
    async fn focus_requires_exact_project_and_live_owner_and_never_replays() {
        let source = crate::project_binding::tests::Server::start(false);
        let journal = source.directory().join("focus.jsonl");
        source.set_native_agents(vec![native_fixture_agent("w1:p1", "t1", "Focus", &journal)]).await;
        let (base, state, server) = serve_native_fixture(&source).await;
        let project = current_projects(&state.database).unwrap().selected_project_id.unwrap();
        let binding = crate::project_binding::project(&state.database, project).unwrap().workspace_binding;
        let client = reqwest::Client::new();
        let selected: HerdrHierarchy = client.get(format!("{base}/api/hierarchy?project_id={project}"))
            .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        let occupancy = selected.agents[0].occupancy_id.unwrap();
        let target = json!({"workspace_id":"w1","tab_id":"t1","expected_name":"Focus","expected_occupancy_id":occupancy});
        let url = format!("{base}/api/hierarchy/agents/w1%3Ap1/focus");
        let request = || client.post(&url).query(&[("project_id", project)]).json(&target);
        assert!(!client.post(&url).json(&target).send().await.unwrap().status().is_success());
        for field in ["workspace_id", "tab_id", "expected_name"] {
            let mut stale = target.clone();
            stale[field] = json!("stale");
            assert!(!request().json(&stale).send().await.unwrap().status().is_success());
        }
        let mut legacy = target.clone();
        legacy.as_object_mut().unwrap().remove("expected_occupancy_id");
        assert_eq!(request().json(&legacy).send().await.unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY);
        for invalid in [serde_json::Value::Null, json!("not-a-uuid")] {
            legacy["expected_occupancy_id"] = invalid;
            assert_eq!(request().json(&legacy).send().await.unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY);
        }
        assert_eq!(source.native_mutations().await, 0);
        source.lose_next_native_reply().await;
        let focused = request().send().await.unwrap().error_for_status().unwrap().json::<HerdrHierarchy>().await.unwrap();
        assert_eq!(focused.focused_agent_id.as_deref(), Some("w1:p1"));
        assert_eq!(source.native_mutations().await, 1);
        // Even when focus already looks correct, an explicit receiver rejection
        // cannot be turned into success or retried via the legacy method.
        source.legacy_focus_only(true).await;
        assert_eq!(request().send().await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(source.native_mutations().await, 1);
        source.legacy_focus_only(false).await;
        let owner = store::create_managed_agent_in(&state.database, project, CreateManagedAgent {
            name:"Focus".into(), model:"provider/model".into(), color:"#123456".into(),
        }).unwrap();
        let runtime = Uuid::new_v4();
        let mut evidence = json!({"phase":"running","name":"Focus","workspace":"w1","tab":"t1","pane":"w1:p1",
            "session_file":journal,"identity":{"endpoint":binding.endpoint,"incarnation":binding.server_incarnation,
                "occupancy_id":occupancy}});
        let db = rusqlite::Connection::open(&state.database).unwrap();
        db.execute("INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes) VALUES(?1,'shared',?2,?3,'[]')",
            rusqlite::params![project.to_string(),runtime.to_string(),evidence.to_string()]).unwrap();
        let shared: HerdrHierarchy = request().send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert!(!shared.agents[0].context_eligible, "a ledger row is not an owner registration");
        let slot = format!("agent:{}", owner.id);
        db.execute("UPDATE project_managed_runtimes SET slot_key=?1", [&slot]).unwrap();
        assert_eq!(request().send().await.unwrap().status(), StatusCode::CONFLICT, "ledger alone is not a named registration");
        // Only disposable child processes serve as runtime evidence in this fixture.
        let mut root = tokio::process::Command::new("sleep").arg("60").kill_on_drop(true).spawn().unwrap();
        let root_id = crate::process::ProcessIdentity::read(root.id().unwrap()).unwrap();
        let mut shell = tokio::process::Command::new("sleep").arg("60").kill_on_drop(true).spawn().unwrap();
        evidence["root"] = json!(root_id);
        evidence["shell"] = json!(crate::process::ProcessIdentity::read(shell.id().unwrap()).unwrap());
        evidence["session"] = json!("focus-session");
        evidence["identity"]["id"] = json!(runtime);
        evidence["identity"]["project"] = json!(project);
        evidence["identity"]["slot"] = json!(slot);
        evidence["identity"]["workspace_durable_id"] = json!(binding.durable_id);
        evidence["identity"]["boot"] = json!(std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap().trim());
        db.execute("INSERT INTO project_managed_sessions(project_id,slot_key,evidence) VALUES(?1,?2,?3)",
            rusqlite::params![project.to_string(), slot, evidence.to_string()]).unwrap();
        db.execute("UPDATE project_managed_runtimes SET evidence=?1,processes=?2",
            rusqlite::params![evidence.to_string(), json!([root_id]).to_string()]).unwrap();
        let named = request().send().await.unwrap().error_for_status().unwrap().json::<HerdrHierarchy>().await.unwrap();
        assert_eq!(named.agents[0].managed_agent_id, Some(owner.id));
        db.execute("UPDATE project_managed_runtimes SET evidence=json_set(evidence,'$.phase','stopping')", []).unwrap();
        assert_eq!(request().send().await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(source.native_mutations().await, 3);
        source.set_native_agents(Vec::new()).await;
        let cleared = client.get(format!("{base}/api/hierarchy")).send().await.unwrap().json::<HerdrHierarchy>().await.unwrap();
        assert_eq!(cleared.focused_agent_id, None);
        assert!(!request().send().await.unwrap().status().is_success());
        assert_eq!(source.native_mutations().await, 3);
        root.kill().await.unwrap();
        shell.kill().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn native_focus_cannot_retarget_a_same_name_replacement() {
        let source = crate::project_binding::tests::Server::start(false);
        let original = native_fixture_agent("w1:p1", "t1", "Same", &source.directory().join("same.jsonl"));
        source.set_native_agents(vec![original.clone()]).await;
        let (base, state, server) = serve_native_fixture(&source).await;
        let project = current_projects(&state.database).unwrap().selected_project_id.unwrap();
        let url = format!("{base}/api/hierarchy/agents/w1%3Ap1/focus?project_id={project}");
        let client = reqwest::Client::new();
        let selection = json!({"workspace_id":"w1","tab_id":"t1","expected_name":"Same",
            "expected_occupancy_id":original["occupancy_id"]});
        // Replace after Trackr's final preflight but before Herdr commits the focus.
        source.replace_on_compare().await;
        assert_eq!(client.post(&url).json(&selection).send().await.unwrap().status(), StatusCode::CONFLICT);
        let snapshot = source.native_snapshot().await;
        let replacement = &snapshot["snapshot"]["agents"][0];
        assert_ne!(replacement["occupancy_id"], original["occupancy_id"]);
        for key in ["pane_id", "tab_id", "workspace_id", "name", "terminal_id", "agent_session"] {
            assert_eq!(replacement[key], original[key]);
        }
        assert!(snapshot["snapshot"]["focused_pane_id"].is_null());
        // The replacement now predates submission; a fresh server witness must not reauthorize it.
        assert_eq!(client.post(&url).json(&selection).send().await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(source.native_mutations().await, 0);
        server.abort();
    }

    #[tokio::test]
    async fn native_agent_mutations_preserve_physical_identity_peers_and_history_without_adoption()
    {
        let source = crate::project_binding::tests::Server::start(false);
        let history = source.directory().join("native.jsonl");
        let peer_history = source.directory().join("peer.jsonl");
        std::fs::write(&history, b"native saved conversation\n").unwrap();
        std::fs::write(&peer_history, b"peer saved conversation\n").unwrap();
        let native = native_fixture_agent("w1:p1", "t1", "Native 1", &history);
        let occupancy = native["occupancy_id"].as_str().unwrap().to_owned();
        let peer = native_fixture_agent("w1:p2", "t2", "Peer", &peer_history);
        source
            .set_native_agents(vec![native.clone(), peer.clone()])
            .await;
        let (base, state, server) = serve_native_fixture(&source).await;
        let project = current_projects(&state.database)
            .unwrap()
            .selected_project_id
            .unwrap();
        let url = format!("{base}/api/hierarchy/agents/w1%3Ap1?project_id={project}");
        let client = reqwest::Client::new();
        source.lose_next_native_reply().await;
        let renamed: HerdrHierarchy = client
            .put(&url)
            .json(&json!({
                "workspace_id":"w1","tab_id":"t1","expected_name":"Native 1","expected_occupancy_id":occupancy,"name":"作業場.GPT 2",
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let result = renamed
            .agents
            .iter()
            .find(|agent| agent.id == "w1:p1")
            .unwrap();
        assert_eq!(result.name, "作業場.GPT 2");
        assert!(result.native_mutable);
        assert_eq!(result.managed_agent_id, None);
        assert!(!result.context_eligible);
        let snapshot = source.native_snapshot().await;
        let agents = snapshot["snapshot"]["agents"].as_array().unwrap();
        assert_eq!(
            agents.iter().find(|agent| agent["pane_id"] == "w1:p2"),
            Some(&peer)
        );
        let mut expected = native;
        expected["name"] = json!("作業場.GPT 2");
        assert_eq!(
            agents.iter().find(|agent| agent["pane_id"] == "w1:p1"),
            Some(&expected)
        );
        assert_eq!(
            source.native_mutations().await,
            1,
            "unknown acknowledgement is read back, never replayed"
        );
        assert!(
            store::list_managed_agents_in(&state.database, project)
                .unwrap()
                .agents
                .is_empty()
        );
        source.lose_next_native_reply().await;
        let deleted: HerdrHierarchy = client
            .delete(&url)
            .query(&[
                ("workspace_id", "w1"),
                ("tab_id", "t1"),
                ("expected_name", "作業場.GPT 2"),
                ("expected_occupancy_id", &occupancy),
            ])
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!deleted.agents.iter().any(|agent| agent.id == "w1:p1"));
        assert!(!deleted.panes.iter().any(|pane| pane.id == "w1:p1"));
        assert_eq!(
            source.native_snapshot().await["snapshot"]["agents"],
            json!([peer])
        );
        assert_eq!(source.native_mutations().await, 2);
        assert_eq!(
            std::fs::read(&history).unwrap(),
            b"native saved conversation\n"
        );
        assert_eq!(
            std::fs::read(&peer_history).unwrap(),
            b"peer saved conversation\n"
        );
        assert!(
            store::list_managed_agents_in(&state.database, project)
                .unwrap()
                .agents
                .is_empty()
        );
        let repeated = client
            .delete(&url)
            .query(&[
                ("workspace_id", "w1"),
                ("tab_id", "t1"),
                ("expected_name", "作業場.GPT 2"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(
            repeated.status(),
            StatusCode::OK,
            "confirmed already-absent native owner is deletable"
        );
        assert_eq!(
            source.native_mutations().await,
            2,
            "absence must not close a different pane"
        );
        server.abort();
    }

    #[tokio::test]
    async fn owner_lane_native_aba_and_legacy_companion_refuse_without_mutation() {
        let source = crate::project_binding::tests::Server::start(false);
        let journal = source.directory().join("shared-label.jsonl");
        let agent = native_fixture_agent("w1:p1", "t1", "Same name", &journal);
        let peer = native_fixture_agent("w1:p2", "t2", "Peer", &journal);
        let (base, state, server) = serve_native_fixture(&source).await;
        let project = current_projects(&state.database).unwrap().selected_project_id.unwrap();
        let url = format!("{base}/api/hierarchy/agents/w1%3Ap1?project_id={project}");
        let client = reqwest::Client::new();
        let chosen = agent["occupancy_id"].as_str().unwrap().to_owned();
        for (legacy, replaced_before_submit) in [(false, true), (false, false), (true, false)] {
            for rename in [true, false] {
                let mut occupant = agent.clone();
                if legacy { occupant.as_object_mut().unwrap().remove("occupancy_id"); }
                if replaced_before_submit { occupant["occupancy_id"] = json!(Uuid::new_v4()); }
                source.set_native_agents(vec![occupant, peer.clone()]).await;
                if !legacy && !replaced_before_submit { source.replace_on_compare().await; }
                let reply = if rename {
                    client.put(&url).json(&json!({
                        "workspace_id":"w1","tab_id":"t1","expected_name":"Same name","expected_occupancy_id":chosen,"name":"Do not rename",
                    }))
                } else {
                    client.delete(&url).query(&[("workspace_id","w1"),("tab_id","t1"),("expected_name","Same name"),("expected_occupancy_id",&chosen)])
                }.send().await.unwrap();
                assert_eq!(reply.status(), StatusCode::CONFLICT);
                let visible = source.native_snapshot().await;
                assert_eq!(visible["snapshot"]["agents"][0]["name"], "Same name");
                assert_eq!(visible["snapshot"]["agents"][1], peer);
                assert_eq!(source.native_mutations().await, 0);
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn native_delete_preserves_final_workspace_with_one_confirmed_empty_tab() {
        let source = crate::project_binding::tests::Server::start(false);
        let history = source.directory().join("native.jsonl");
        std::fs::write(&history, b"saved native history\n").unwrap();
        let occupant = native_fixture_agent("w1:p1", "t1", "Native", &history);
        let occupancy = occupant["occupancy_id"].as_str().unwrap().to_owned();
        source.set_native_agents(vec![occupant]).await;
        let (base, state, server) = serve_native_fixture(&source).await;
        let before = current_projects(&state.database).unwrap();
        let project = before.selected_project_id.unwrap();
        source.lose_next_tab_reply().await;
        let deleted: HerdrHierarchy = reqwest::Client::new()
            .delete(format!(
                "{base}/api/hierarchy/agents/w1%3Ap1?project_id={project}"
            ))
            .query(&[
                ("workspace_id", "w1"),
                ("tab_id", "t1"),
                ("expected_name", "Native"),
                ("expected_occupancy_id", &occupancy),
            ])
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(deleted.agents.is_empty());
        assert_eq!(
            deleted
                .workspaces
                .iter()
                .map(|workspace| workspace.id.as_str())
                .collect::<Vec<_>>(),
            vec!["w1"]
        );
        assert_eq!(deleted.tabs.len(), 1);
        assert_eq!(deleted.tabs[0].name, "Terminal");
        assert_eq!(deleted.panes.len(), 1);
        assert_ne!(deleted.panes[0].id, "w1:p1");
        assert_eq!(
            source.native_tab_creations().await,
            1,
            "lost acknowledgement must not duplicate the safety tab"
        );
        assert_eq!(source.native_mutations().await, 1);
        assert_eq!(
            source.native_snapshot().await["snapshot"]["panes"][0]["cwd"],
            json!(source.directory())
        );
        assert_eq!(std::fs::read(&history).unwrap(), b"saved native history\n");
        state
            .synchronize_workspaces(&source.herdr)
            .await
            .unwrap_or_else(|error| panic!("{}", error.detail));
        assert_eq!(current_projects(&state.database).unwrap(), before);
        server.abort();
    }

    #[tokio::test]
    async fn native_delete_never_closes_final_pane_without_confirmed_workspace_preservation() {
        let source = crate::project_binding::tests::Server::start(false);
        let native = native_fixture_agent(
            "w1:p1",
            "t1",
            "Native",
            &source.directory().join("native.jsonl"),
        );
        source.set_native_agents(vec![native.clone()]).await;
        let (base, state, server) = serve_native_fixture(&source).await;
        let project = current_projects(&state.database)
            .unwrap()
            .selected_project_id
            .unwrap();
        source.reject_tab_creation().await;
        let response = reqwest::Client::new()
            .delete(format!(
                "{base}/api/hierarchy/agents/w1%3Ap1?project_id={project}"
            ))
            .query(&[
                ("workspace_id", "w1"),
                ("tab_id", "t1"),
                ("expected_name", "Native"),
                ("expected_occupancy_id", native["occupancy_id"].as_str().unwrap()),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            source.native_snapshot().await["snapshot"]["agents"],
            json!([native])
        );
        assert_eq!(source.native_mutations().await, 0);
        assert_eq!(source.native_tab_creations().await, 0);
        assert!(
            current_projects(&state.database)
                .unwrap()
                .projects
                .iter()
                .any(|item| item.id == project)
        );
        server.abort();
    }

    #[tokio::test]
    async fn stale_media_guard_keeps_peer_png_and_marker_until_an_explicit_clear() {
        let source = crate::project_binding::tests::Server::start(false);
        let (base, state, server) = serve_native_fixture(&source).await;
        let project = current_projects(&state.database).unwrap().selected_project_id.unwrap();
        let original = store::create_in(&state.database, project, serde_json::from_value(json!({
            "title":"Initial title","description":"Initial text","task_kind":"prompt_user_to_complete_task"
        })).unwrap()).unwrap();
        let url = format!("{base}/api/tasks/{}?project_id={project}", original.id);
        let client = reqwest::Client::new();
        let stamp = |task: &crate::types::Task| crate::types::task_content_sha256(
            task.description.as_deref(), &crate::types::task_images_sha256(&task.images));
        let png = json!({"type":"image","mimeType":"image/png",
            "data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aYhkAAAAASUVORK5CYII="});
        let marker = "Peer added a PNG\n[Image #1, 1x1]";
        let current: crate::types::Task = client.patch(&url)
            .json(&json!({"title":"Peer title","description":marker,"images":[png]}))
            .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        let stale = client.patch(&url).json(&json!({
            "title":"Stale title", "description":original.description, "expected_content_sha256":stamp(&original)
        })).send().await.unwrap();
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let retained = store::get_in(&state.database, project, original.id).unwrap();
        assert_eq!(retained.title, current.title);
        assert_eq!(retained.description.as_deref(), Some(marker));
        assert_eq!(retained.images, current.images);
        assert_eq!(client.patch(&url).json(&json!({"title":"Rejected", "expected_content_sha256":null}))
            .send().await.unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY);
        let cleared: crate::types::Task = client.patch(&url).json(&json!({
            "title":"Explicit clear","description":null,"images":[],"expected_content_sha256":stamp(&current)
        })).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert!(cleared.images.is_empty() && cleared.description.is_none());
        server.abort();
        state.queue.shutdown().await.unwrap();
        state.usage.shutdown().await;
    }

    #[tokio::test]
    async fn committed_load_receipt_survives_discovery_failure_and_lost_create_ack() {
        use crate::types::WorkspaceBindingStatus;

        for (lost_create, expected) in [(false, WorkspaceBindingStatus::Unbound), (true, WorkspaceBindingStatus::Uncertain)] {
            let source = crate::project_binding::tests::Server::start(lost_create);
            let (base, state, server) = serve_native_fixture(&source).await;
            let peer = current_projects(&state.database).unwrap().selected_project_id.unwrap();
            let original = store::create_in(&state.database, peer, serde_json::from_value(json!({
                "title":"Synthetic retained task","task_kind":"prompt_user_to_complete_task"
            })).unwrap()).unwrap();
            let peer_before = json!(store::list_in(&state.database, peer).unwrap());
            let save = project_saves::save(&state.database, &state.save_directory, peer).unwrap();
            let save_path = state.save_directory.join(&save.filename);
            let original_file = std::fs::read(&save_path).unwrap();
            if !lost_create { source.refuse_second_list().await; }
            let client = reqwest::Client::new();
            let response = client.post(format!("{base}/api/project-load"))
                .json(&json!({"filename":save.filename})).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::CREATED);
            let receipt: LoadedProject = response.json().await.unwrap();
            let id = receipt.project.id;
            assert_ne!(id, peer);
            assert_eq!(receipt.project.workspace_binding.status, expected);
            assert_eq!(receipt.project.workspace_binding.operation.is_some(), lost_create);
            assert_eq!(source.snapshot().await["workspaces"].as_array().unwrap().len(), 1 + usize::from(lost_create));
            let read_projects = || async {
                client.get(format!("{base}/api/projects")).send().await.unwrap()
                    .error_for_status().unwrap().json::<ProjectList>().await.unwrap()
            };
            let projects = read_projects().await;
            assert_eq!(projects.selected_project_id, Some(id));
            assert_eq!(projects.projects.len(), 2);
            assert!(projects.projects.contains(&receipt.project));
            let imported = store::list_in(&state.database, id).unwrap();
            assert_eq!(imported.len(), 1);
            assert_ne!(imported[0].id, original.id);
            assert_eq!(imported[0].execution_state, crate::types::ExecutionState::Idle);

            state.synchronize_workspaces(&source.herdr).await.unwrap();
            let recovered = read_projects().await;
            assert_eq!(recovered.selected_project_id, Some(id));
            assert_eq!(recovered.projects.len(), 2);
            assert!(recovered.projects.iter().any(|p| p.id == id && p.workspace_binding.status == WorkspaceBindingStatus::Ready));
            assert_eq!(source.snapshot().await["workspaces"].as_array().unwrap().len(), 2);
            assert_eq!(json!(store::list_in(&state.database, id).unwrap()), json!(imported));
            assert_eq!(json!(store::list_in(&state.database, peer).unwrap()), peer_before);
            assert_eq!(std::fs::read(save_path).unwrap(), original_file);
            let db = rusqlite::Connection::open(&state.database).unwrap();
            let counts = db.query_row("SELECT
                (SELECT count(*) FROM project_import_archives WHERE project_id=?1),
                (SELECT count(*) FROM connection_task_attempts WHERE task_id IN (SELECT id FROM tasks WHERE project_id=?1)),
                (SELECT count(*) FROM project_workspace_operations WHERE project_id=?1)",
                [id.to_string()], |row| Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?)))
                .unwrap();
            assert_eq!(counts, (1, 0, 1));
            server.abort();
            state.queue.shutdown().await.unwrap();
            state.usage.shutdown().await;
        }
    }

    #[tokio::test]
    async fn native_agent_routes_reject_stale_foreign_and_owned_targets_before_mutation() {
        let source = crate::project_binding::tests::Server::start(false);
        let native = native_fixture_agent(
            "w1:p1",
            "t1",
            "Native",
            &source.directory().join("native.jsonl"),
        );
        let occupancy = native["occupancy_id"].as_str().unwrap().to_owned();
        source.set_native_agents(vec![native.clone()]).await;
        let (base, state, server) = serve_native_fixture(&source).await;
        let project = current_projects(&state.database)
            .unwrap()
            .selected_project_id
            .unwrap();
        let url = format!("{base}/api/hierarchy/agents/w1%3Ap1?project_id={project}");
        let client = reqwest::Client::new();
        for target in [
            NativeAgentTarget {
                workspace_id: "w1".into(),
                tab_id: "t1".into(),
                expected_name: "stale".into(),
            },
            NativeAgentTarget {
                workspace_id: "foreign".into(),
                tab_id: "t1".into(),
                expected_name: "Native".into(),
            },
            NativeAgentTarget {
                workspace_id: "w1".into(),
                tab_id: "foreign".into(),
                expected_name: "Native".into(),
            },
        ] {
            let body = UpdateNativeAgent {
                workspace_id: target.workspace_id.clone(),
                tab_id: target.tab_id.clone(),
                expected_name: target.expected_name.clone(),
                expected_occupancy_id: Uuid::nil(),
                name: "Changed".into(),
            };
            let update = client.put(&url).json(&body).send().await.unwrap();
            assert!(matches!(
                update.status(),
                StatusCode::CONFLICT | StatusCode::NOT_FOUND
            ));
            let delete = client.delete(&url).query(&target).send().await.unwrap();
            assert!(matches!(
                delete.status(),
                StatusCode::CONFLICT | StatusCode::NOT_FOUND
            ));
        }
        let foreign = crate::project_binding::create(
            &state.database,
            &source.herdr,
            CreateProject {
                name: Some("Foreign".into()),
                operation_id: Uuid::new_v4(),
            },
        )
        .await
        .unwrap();
        let mut foreign_agent = native_fixture_agent(
            "w2:p1",
            "t2",
            "Foreign",
            &source.directory().join("foreign.jsonl"),
        );
        foreign_agent["workspace_id"] = json!(foreign.workspace_binding.workspace_id);
        source
            .set_native_agents(vec![native.clone(), foreign_agent])
            .await;
        let foreign_url = format!("{base}/api/hierarchy/agents/w2%3Ap1?project_id={project}");
        assert_eq!(
            client
                .put(&foreign_url)
                .json(&json!({
                    "workspace_id":"w2","tab_id":"t2","expected_name":"Foreign","expected_occupancy_id":Uuid::new_v4(),"name":"Changed",
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            client
                .delete(&foreign_url)
                .query(&[
                    ("workspace_id", "w2"),
                    ("tab_id", "t2"),
                    ("expected_name", "Foreign"),
                ])
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        // The snapshot was valid, but an external rename wins before the final
        // native agent.get. Neither native mutation may use the stale guard.
        source.rename_on_agent_get("External").await;
        assert_eq!(
            client
                .put(&url)
                .json(&json!({
                    "workspace_id":"w1","tab_id":"t1","expected_name":"Native","expected_occupancy_id":occupancy,"name":"Changed",
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        source.set_native_agents(vec![native.clone()]).await;
        source.rename_on_agent_get("External").await;
        assert_eq!(
            client
                .delete(&url)
                .query(&[
                    ("workspace_id", "w1"),
                    ("tab_id", "t1"),
                    ("expected_name", "Native"),
                    ("expected_occupancy_id", &occupancy),
                ])
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        source.set_native_agents(vec![native]).await;
        let binding = crate::project_binding::project(&state.database, project)
            .unwrap()
            .workspace_binding;
        let db = rusqlite::Connection::open(&state.database).unwrap();
        let runtime = Uuid::new_v4();
        // Shared runtime, no managed roster UUID, and stale stored name. The
        // physical source, not managed_agent_id or a label, protects ownership.
        let evidence = json!({
            "phase":"running","workspace":"w1","pane":"w1:p1","tab":"t1","name":"Old managed name",
            "identity":{"endpoint":binding.endpoint,"incarnation":binding.server_incarnation},
        });
        db.execute(
            "INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes)
             VALUES(?1,'shared',?2,?3,'[]')",
            rusqlite::params![project.to_string(),runtime.to_string(),evidence.to_string()],
        ).unwrap();
        let hierarchy: HerdrHierarchy = client
            .get(format!("{base}/api/hierarchy"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!hierarchy.agents[0].native_mutable);
        assert_eq!(hierarchy.agents[0].managed_agent_id, None);
        assert_eq!(
            client
                .put(&url)
                .json(&json!({
                    "workspace_id":"w1","tab_id":"t1","expected_name":"Native","expected_occupancy_id":occupancy,"name":"Changed",
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            client
                .delete(&url)
                .query(&[
                    ("workspace_id", "w1"),
                    ("tab_id", "t1"),
                    ("expected_name", "Native"),
                    ("expected_occupancy_id", &occupancy),
                ])
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        let owner = store::create_managed_agent_in(
            &state.database,
            project,
            CreateManagedAgent {
                name: "Native".into(),
                model: "provider/model".into(),
                color: "#123456".into(),
            },
        )
        .unwrap();
        db.execute(
            "UPDATE project_managed_runtimes SET slot_key=?2,evidence=json_set(evidence,'$.name','Native')
             WHERE runtime_id=?1",
            rusqlite::params![runtime.to_string(),format!("agent:{}", owner.id)],
        ).unwrap();
        let hierarchy: HerdrHierarchy = client
            .get(format!("{base}/api/hierarchy"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        // A slot and matching label protect the pane from mutation, but without a
        // registered live process and journal they cannot attribute its occupant.
        assert_eq!(hierarchy.agents[0].managed_agent_id, None);
        assert!(!hierarchy.agents[0].native_mutable);
        assert_eq!(
            client
                .put(&url)
                .json(&json!({
                    "workspace_id":"w1","tab_id":"t1","expected_name":"Native","expected_occupancy_id":occupancy,"name":"Changed",
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            client
                .delete(&url)
                .query(&[
                    ("workspace_id", "w1"),
                    ("tab_id", "t1"),
                    ("expected_name", "Native"),
                    ("expected_occupancy_id", &occupancy),
                ])
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(source.native_mutations().await, 0);
        server.abort();
    }

    #[tokio::test]
    async fn native_agent_query_and_body_contracts_are_strict_without_side_effects() {
        let source = crate::project_binding::tests::Server::start(false);
        source
            .set_native_agents(vec![native_fixture_agent(
                "w1:p1",
                "t1",
                "Native",
                &source.directory().join("native.jsonl"),
            )])
            .await;
        let (base, state, server) = serve_native_fixture(&source).await;
        let project = current_projects(&state.database)
            .unwrap()
            .selected_project_id
            .unwrap();
        let url = format!("{base}/api/hierarchy/agents/w1%3Ap1?project_id={project}");
        let client = reqwest::Client::new();
        let body =
            json!({"workspace_id":"w1","tab_id":"t1","expected_name":"Native","expected_occupancy_id":Uuid::new_v4(),"name":"Changed"});
        assert_eq!(
            client
                .put(format!("{url}&workspace_id=w1"))
                .json(&body)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        for suffix in [
            "",
            "&workspace_id=w1&tab_id=t1&expected_name=Native&unknown=1",
            "&workspace_id=w1&tab_id=t1&expected_name=Native&tab_id=t1",
        ] {
            assert_eq!(
                client
                    .delete(format!("{url}{suffix}"))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::BAD_REQUEST
            );
        }
        let historical_only = client.delete(format!("{url}&workspace_id=w1&tab_id=t1&expected_name=Native"))
            .send().await.unwrap();
        assert_eq!(historical_only.status(), StatusCode::CONFLICT);
        for name in ["", " leading", "control\n"] {
            let mut invalid = body.clone();
            invalid["name"] = json!(name);
            assert_eq!(
                client
                    .put(&url)
                    .json(&invalid)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
        let mut forged = body;
        forged["model"] = json!("provider/model");
        assert_eq!(
            client
                .put(&url)
                .json(&forged)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(source.native_mutations().await, 0);
        server.abort();
    }

    #[tokio::test]
    async fn project_parallelism_rejects_invalid_controls_and_query_scope_without_mutation() {
        let (base, server) = server().await;
        let client = reqwest::Client::new();
        let projects: ProjectList = client
            .get(format!("{base}/api/projects"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = projects.projects[0].id;
        let path = format!("{base}/api/projects/{id}/parallelism");
        for body in [
            json!({}),
            json!({"max_parallel_tasks":null}),
            json!({"max_parallel_tasks":"2"}),
            json!({"max_parallel_tasks":2.0}),
            json!({"max_parallel_tasks":true}),
            json!({"max_parallel_tasks":0}),
            json!({"max_parallel_tasks":17}),
            json!({"max_parallel_tasks":-1}),
            json!({"max_parallel_tasks":65536}),
            json!({"max_parallel_tasks":2,"playing":true}),
            json!({"max_parallel_tasks":2,"project_id":id}),
        ] {
            let response = client.put(&path).json(&body).send().await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{body}"
            );
        }
        let response = client
            .put(format!("{path}?project_id={id}"))
            .json(&json!({"max_parallel_tasks":2}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let after: ProjectList = client
            .get(format!("{base}/api/projects"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            after.projects[0].max_parallel_tasks,
            projects.projects[0].max_parallel_tasks
        );
        let queue: QueueState = client
            .get(format!("{base}/api/queue?project_id={id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!queue.playing);
        assert!(queue.active_task_ids.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn project_agent_limit_requires_strict_explicit_limit_without_query_scope() {
        let (base, server) = server().await;
        let client = reqwest::Client::new();
        let projects: ProjectList = client
            .get(format!("{base}/api/projects"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = projects.projects[0].id;
        let path = format!("{base}/api/projects/{id}/agent-limit");
        for body in [
            json!({}),
            json!({"max_agents":null}),
            json!({"max_agents":"2"}),
            json!({"max_agents":2.0}),
            json!({"max_agents":true}),
            json!({"max_agents":0}),
            json!({"max_agents":-1}),
            json!({"max_agents":65536}),
            json!({"max_agents":2,"playing":true}),
        ] {
            assert_eq!(
                client.put(&path).json(&body).send().await.unwrap().status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{body}"
            );
        }
        assert_eq!(
            client
                .put(format!("{path}?project_id={id}"))
                .json(&json!({"max_agents":2}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let before: ProjectList = client
            .get(format!("{base}/api/projects"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(before, projects);
        let changed: Project = client
            .put(&path)
            .json(&json!({"max_agents":65535}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(changed.max_agents, 65535);
        assert_eq!(
            changed.max_parallel_tasks,
            projects.projects[0].max_parallel_tasks
        );
        server.abort();
    }

    #[tokio::test]
    async fn managed_agent_routes_preserve_pause_and_reject_invalid_scope_or_control() {
        let source = crate::project_binding::tests::Server::start(false);
        let state = test_state(&source);
        state
            .synchronize_workspaces(&source.herdr)
            .await
            .unwrap_or_else(|error| panic!("{}", error.detail));
        let owner = store::projects(&state.database).unwrap().0.remove(0);
        let other = crate::project_binding::create(
            &state.database,
            &source.herdr,
            CreateProject {
                name: Some("Other roster".into()),
                operation_id: Uuid::new_v4(),
            },
        )
        .await
        .unwrap();
        let agent = store::create_managed_agent_in(
            &state.database,
            owner.id,
            CreateManagedAgent {
                name: "Owner".into(),
                model: "provider/model".into(),
                color: "#123abc".into(),
            },
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = router(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        store::control_agent_limit_in(
            &state.database, owner.id, crate::types::ProjectAgentLimit { max_agents: 1 },
        ).unwrap();
        let full = client.post(format!("{base}/api/managed-agents?project_id={}", owner.id))
            .json(&json!({"name":"Excess","color":"#abcdef","model":"unavailable/model"}))
            .send().await.unwrap();
        assert_eq!(full.status(), StatusCode::CONFLICT);
        assert_eq!(full.json::<serde_json::Value>().await.unwrap()["detail"]["code"], "managed_agent_conflict");
        assert_eq!(store::list_managed_agents_in(&state.database, owner.id).unwrap().agents, vec![agent.clone()]);
        let owned = format!(
            "{base}/api/managed-agents/{}?project_id={}",
            agent.id, owner.id
        );
        let foreign = format!(
            "{base}/api/managed-agents/{}?project_id={}",
            agent.id, other.id
        );
        for request in [
            client.get(&foreign),
            client
                .put(&foreign)
                .json(&json!({"name":"Stolen","color":"#000000","model":"provider/model"})),
            client.delete(&foreign),
            client
                .post(format!(
                    "{base}/api/managed-agents/{}/playback?project_id={}",
                    agent.id, other.id
                ))
                .json(&json!({"playing":false})),
        ] {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(
                response.json::<serde_json::Value>().await.unwrap()["detail"]["code"],
                "managed_agent_not_found"
            );
        }
        let response = client
            .put(&owned)
            .json(&json!({"name":"Changed","color":"#abcdef","model":"provider/other"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let unchanged: ManagedAgent = client
            .get(&owned)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(unchanged, agent);
        let playback = format!(
            "{base}/api/managed-agents/{}/playback?project_id={}",
            agent.id, owner.id
        );
        let paused: ManagedAgent = client
            .post(&playback)
            .json(&json!({"playing":false}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(paused.paused);
        for control in [
            json!({}),
            json!(null),
            json!({"playing":null}),
            json!({"playing":"true"}),
            json!({"playing":1}),
            json!({"playing":true,"paused":false}),
        ] {
            assert_eq!(
                client
                    .post(&playback)
                    .json(&control)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{control}"
            );
        }
        let updated: ManagedAgent = client
            .put(&owned)
            .json(&json!({"name":" Renamed ","color":"#abcdef","model":"provider/model"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(updated.name, "Renamed");
        assert_eq!(updated.model, agent.model);
        assert!(updated.paused, "Metadata edits must not clear agent Pause");
        let resumed: ManagedAgent = client
            .post(&playback)
            .json(&json!({"playing":true}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!resumed.paused);
        assert!(
            !state
                .queue
                .for_project(owner.id)
                .unwrap()
                .state()
                .await
                .playing,
            "Agent Play must not invent project Play"
        );
        let list: ManagedAgentList = client
            .get(format!("{base}/api/managed-agents?project_id={}", other.id))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(list.agents.is_empty());
        assert_eq!(
            client.delete(&owned).send().await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            client.get(&owned).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        server.abort();
        state.queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn enrolled_project_rejects_delete_before_close_and_survives_missing_workspace() {
        let source = crate::project_binding::tests::Server::start(false);
        let state = test_state(&source);
        state.synchronize_workspaces(&source.herdr).await.unwrap();
        let id = store::projects(&state.database).unwrap().0.remove(0).id;
        let goals = store::set_project_goals(&state.database, id, crate::types::UpdateProjectGoals {
            goals: "Check the candidate against the published requirements.".into(), expected_revision: 0,
        }).unwrap();
        store::completion_checks::enroll(&state.database, &[store::completion_checks::Enrollment {
            project_id: id, goals_revision: goals.revision, checker_id: "review".into(),
            criteria: "Artifact meets the requirements.".into(), authority_sha256: "af".repeat(32),
        }]).unwrap();
        state.queue.for_project(id).unwrap();
        let rejection = delete_project(ApiProjectId(id), State(state.clone()), Query(Empty {})).await.unwrap_err();
        assert_eq!(rejection.status, StatusCode::CONFLICT);
        assert_eq!(source.close_attempts().await, 0);
        state.queue.for_project(id).unwrap();

        let workspace = crate::project_binding::project(&state.database, id).unwrap().workspace_binding.workspace_id;
        source.herdr.binding_connection().await.unwrap()
            .request("workspace.close", json!({"workspace_id": workspace})).await.unwrap();
        state.synchronize_workspaces(&source.herdr).await.unwrap();
        assert_eq!(crate::project_binding::project(&state.database, id).unwrap().workspace_binding.status,
            crate::types::WorkspaceBindingStatus::Missing);
        state.queue.for_project(id).unwrap();
        assert_eq!(store::completion_checks::state(&state.database, id).unwrap().status,
            crate::types::CompletionCheckStatus::AwaitingCandidate);
        state.queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn failed_delete_before_close_recovers_only_by_explicit_reconciliation() {
        let source = crate::project_binding::tests::Server::start(false);
        let state = test_state(&source);
        state
            .synchronize_workspaces(&source.herdr)
            .await
            .unwrap_or_else(|error| panic!("{}", error.detail));
        let project = store::projects(&state.database).unwrap().0.remove(0);
        let task = store::create_in(
            &state.database,
            project.id,
            serde_json::from_value(json!({"title":"Do not replay","model":"provider/model"}))
                .unwrap(),
        )
        .unwrap();
        let old = state.queue.for_project(project.id).unwrap();
        old.set_playing(false).await.unwrap();
        source
            .override_snapshot(Some(json!({"identity_version":2,"workspaces":[]})))
            .await;
        assert!(
            delete_project(ApiProjectId(project.id), State(state.clone()), Query(Empty {}))
                .await
                .is_err()
        );
        assert!(matches!(
            state.queue.for_project(project.id),
            Err(QueueError::Unavailable(_))
        ));
        source.override_snapshot(None).await;
        state
            .synchronize_workspaces(&source.herdr)
            .await
            .unwrap_or_else(|error| panic!("{}", error.detail));
        assert!(matches!(
            state.queue.for_project(project.id),
            Err(QueueError::Unavailable(_))
        ));
        let Json(reconciled) = reconcile_project(
            ApiProjectId(project.id),
            State(state.clone()),
            Query(Empty {}),
            ApiJson(Empty {}),
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.detail));
        assert_eq!(reconciled.id, project.id);
        assert_eq!(
            reconciled.workspace_binding.status,
            crate::types::WorkspaceBindingStatus::Ready
        );
        let recovered = state.queue.for_project(project.id).unwrap();
        assert!(!recovered.set_playing(false).await.unwrap().playing);
        assert!(matches!(
            old.set_playing(true).await,
            Err(QueueError::Unavailable(_))
        ));
        assert_eq!(
            store::get_in(&state.database, project.id, task.id).unwrap(),
            task
        );
        assert_eq!(source.close_attempts().await, 0);
        assert_eq!(*state.queue.subscribe_playback().borrow(), 0);
        state.queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn ambiguous_close_cannot_reopen_or_repeat_the_native_mutation() {
        let source = crate::project_binding::tests::Server::start(false);
        let state = test_state(&source);
        state
            .synchronize_workspaces(&source.herdr)
            .await
            .unwrap_or_else(|error| panic!("{}", error.detail));
        let project = store::projects(&state.database).unwrap().0.remove(0);
        let task = store::create_in(
            &state.database,
            project.id,
            serde_json::from_value(json!({"title":"Keep uncertain-close evidence"})).unwrap(),
        )
        .unwrap();
        state
            .queue
            .for_project(project.id)
            .unwrap()
            .set_playing(false)
            .await
            .unwrap();
        source.reject_next_close().await;
        assert!(
            delete_project(ApiProjectId(project.id), State(state.clone()), Query(Empty {}))
                .await
                .is_err()
        );
        let Json(reconciled) = reconcile_project(
            ApiProjectId(project.id),
            State(state.clone()),
            Query(Empty {}),
            ApiJson(Empty {}),
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.detail));
        assert_eq!(
            reconciled.workspace_binding.status,
            crate::types::WorkspaceBindingStatus::Uncertain
        );
        let operation = reconciled.workspace_binding.operation.unwrap();
        assert_eq!(operation.kind, "delete");
        assert_eq!(operation.state, "uncertain");
        assert!(matches!(
            state.queue.for_project(project.id),
            Err(QueueError::Unavailable(_))
        ));
        assert!(
            delete_project(ApiProjectId(project.id), State(state.clone()), Query(Empty {}))
                .await
                .is_err()
        );
        assert_eq!(source.close_attempts().await, 1);
        assert_eq!(
            store::get_in(&state.database, project.id, task.id).unwrap(),
            task
        );
        state.queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn failed_archive_preserves_history_without_blocking_peer_cleanup() {
        let source = crate::project_binding::tests::Server::start(false);
        let state = test_state(&source);
        state
            .synchronize_workspaces(&source.herdr)
            .await
            .unwrap_or_else(|error| panic!("{}", error.detail));
        let first = store::projects(&state.database).unwrap().0.remove(0);
        let second = crate::project_binding::create(
            &state.database,
            &source.herdr,
            CreateProject {
                name: Some("Independent".into()),
                operation_id: Uuid::new_v4(),
            },
        )
        .await
        .unwrap();
        let task = store::create_in(
            &state.database,
            first.id,
            serde_json::from_value(json!({"title":"Retain unique history"})).unwrap(),
        )
        .unwrap();
        let db = rusqlite::Connection::open(&state.database).unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER block_archive BEFORE INSERT ON retired_project_history
             WHEN NEW.project_id='{}' BEGIN SELECT RAISE(FAIL,'archive unavailable'); END;",
            first.id,
        ))
        .unwrap();
        assert!(
            delete_project(ApiProjectId(first.id), State(state.clone()), Query(Empty {}))
                .await
                .is_err()
        );
        let Json(reconciled) = reconcile_project(
            ApiProjectId(first.id),
            State(state.clone()),
            Query(Empty {}),
            ApiJson(Empty {}),
        )
        .await
        .unwrap_or_else(|error| panic!("{}", error.detail));
        assert_eq!(
            reconciled.workspace_binding.status,
            crate::types::WorkspaceBindingStatus::Missing
        );
        assert!(matches!(
            state.queue.for_project(first.id),
            Err(QueueError::Unavailable(_))
        ));
        source
            .herdr
            .binding_connection()
            .await
            .unwrap()
            .request(
                "workspace.close",
                json!({"workspace_id":second.workspace_binding.workspace_id}),
            )
            .await
            .unwrap();
        assert!(state.synchronize_workspaces(&source.herdr).await.is_err());
        assert_eq!(
            store::get_in(&state.database, first.id, task.id).unwrap(),
            task
        );
        assert!(matches!(
            store::require_project(&state.database, second.id),
            Err(StoreError::ProjectNotFound)
        ));
        let archived: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM retired_project_history WHERE project_id=?1)",
                [second.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(archived);
        db.execute_batch("DROP TRIGGER block_archive").unwrap();
        state
            .synchronize_workspaces(&source.herdr)
            .await
            .unwrap_or_else(|error| panic!("{}", error.detail));
        assert!(matches!(
            store::require_project(&state.database, first.id),
            Err(StoreError::ProjectNotFound)
        ));
        let history = project_saves::history(&state.database, first.id).unwrap();
        assert!(
            history.archives[0]["data"]["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|saved| saved["task"]["id"] == json!(task.id))
        );
        state.queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn project_save_routes_preserve_source_and_load_fresh_selected_projects() {
        let (base, server) = server().await;
        let client = reqwest::Client::new();
        let projects: ProjectList = client
            .get(format!("{base}/api/projects"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let source = projects.selected_project_id.unwrap();
        let task: Task = client
            .post(format!("{base}/api/tasks?project_id={source}"))
            .json(&json!({"title":"Saved task","model":"provider/model"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let task: Task = client
            .patch(format!(
                "{base}/api/tasks/{}/status?project_id={source}",
                task.id
            ))
            .json(&json!({"status":"done"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let other: Project = client
            .post(format!("{base}/api/projects"))
            .json(&json!({"name":"Other project","operation_id":Uuid::new_v4()}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        client
            .put(format!("{base}/api/projects/selected"))
            .json(&json!({"project_id":other.id}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();

        let saved = client
            .post(format!("{base}/api/project-saves?project_id={source}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(saved.status(), StatusCode::CREATED);
        let saved: SavedProject = saved.json().await.unwrap();
        assert_eq!(saved.task_count, 1);
        let listed: ProjectSaveList = client
            .get(format!(
                "{base}/api/project-saves?project_id={}",
                Uuid::new_v4()
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            listed
                .saves
                .iter()
                .map(|save| &save.filename)
                .collect::<Vec<_>>(),
            vec![&saved.filename]
        );
        let projects: ProjectList = client
            .get(format!("{base}/api/projects"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(projects.selected_project_id, Some(other.id));

        let mut imported_ids = Vec::new();
        for _ in 0..2 {
            let loaded = client
                .post(format!("{base}/api/project-load"))
                .json(&json!({"filename":saved.filename}))
                .send()
                .await
                .unwrap();
            assert_eq!(loaded.status(), StatusCode::CREATED);
            let loaded: LoadedProject = loaded.json().await.unwrap();
            assert_ne!(loaded.project.id, source);
            assert_ne!(loaded.project.id, other.id);
            assert!(!imported_ids.contains(&loaded.project.id));
            imported_ids.push(loaded.project.id);
            let projects: ProjectList = client
                .get(format!("{base}/api/projects"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(projects.selected_project_id, Some(loaded.project.id));
            let tasks: TaskList = client
                .get(format!("{base}/api/tasks"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(tasks.tasks.len(), 1);
            assert_ne!(tasks.tasks[0].id, task.id);
            assert_eq!(tasks.tasks[0].project_id, loaded.project.id);
            assert_eq!(tasks.tasks[0].title, task.title);
            assert_eq!(tasks.tasks[0].status, crate::types::Status::Done);
            let queue: QueueState = client
                .get(format!("{base}/api/queue"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(!queue.playing);
        }
        let original: TaskList = client
            .get(format!("{base}/api/tasks?project_id={source}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(original.tasks, vec![task]);
        let history: ArchivedProjectHistory = client
            .get(format!("{base}/api/project-history?project_id={source}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(history.archives.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn project_save_routes_reject_invalid_inputs_without_creating_projects() {
        let source = crate::project_binding::tests::Server::start(false);
        let (base, state, server) = serve_native_fixture(&source).await;
        let client = reqwest::Client::new();
        let before: ProjectList = client
            .get(format!("{base}/api/projects"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut moved = source.snapshot().await;
        let scope = before.selected_project_id.unwrap();
        let previous = crate::project_binding::project(&state.database, scope).unwrap();
        moved["workspaces"][0]["workspace_id"] = json!("moved-after-save");
        source.override_snapshot(Some(moved)).await;
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(&state.save_directory).unwrap();
        std::fs::write(state.save_directory.join("malformed.json"),
            br#"{"format":"herdr-trackr-project","version":6,"data":false,"archives":[]}"#).unwrap();
        for input in [
            json!({"filename":"../outside.json"}),
            json!({"filename":"project.json","project_id":before.selected_project_id}),
            json!({"filename":null}),
            json!({"filename":"malformed.json"}),
        ] {
            let response = client
                .post(format!("{base}/api/project-load"))
                .json(&input)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
        let missing = client
            .post(format!("{base}/api/project-load"))
            .json(&json!({"filename":"missing.json"}))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let invalid = client
            .post(format!("{base}/api/project-saves"))
            .json(&json!({"filename":"chosen.json"}))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let missing_scope = client
            .post(format!(
                "{base}/api/project-saves?project_id={}",
                Uuid::new_v4()
            ))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_scope.status(), StatusCode::NOT_FOUND);
        let after = current_projects(&state.database).unwrap();
        assert_eq!(after.selected_project_id, before.selected_project_id);
        assert_eq!(after.projects, before.projects);
        assert_eq!(crate::project_binding::project(&state.database, scope).unwrap(), previous);
        crate::project_binding::discover(&state.database, &state.herdr).await.unwrap();
        assert_eq!(crate::project_binding::project(&state.database, scope).unwrap()
            .workspace_binding.workspace_id.as_deref(), Some("moved-after-save"),
            "the available discovery receipt would have changed this peer");
        state.queue.shutdown().await.unwrap();
        server.abort();
    }

    fn cleanup_task(db: &std::path::Path, project: Uuid, title: &str, prerequisites: &[Uuid]) -> Task {
        store::create_in(db, project, serde_json::from_value(json!({
            "title":title, "model":"provider/model", "prerequisite_ids":prerequisites,
        })).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn goal_attempt_history_is_read_only_and_scoped() {
        let source = crate::project_binding::tests::Server::start(false);
        let (base, state, server) = serve_native_fixture(&source).await;
        let db = &state.database;
        let project = current_projects(db).unwrap().selected_project_id.unwrap();
        let foreign = store::test_create_project(db, "Other owner".into()).unwrap().id;
        let task = cleanup_task(db, project, "Manual completion is not a report", &[]);
        store::set_status_in(db, project, task.id, crate::types::Status::Done).unwrap();
        let before = store::snapshot_in(db, project).unwrap();
        let client = reqwest::Client::new();
        let url = format!("{base}/api/tasks/{}/goal-attempts", task.id);
        let response = client.get(&url).query(&[("project_id", project)]).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<serde_json::Value>().await.unwrap(), json!({"attempts":[]}));
        assert_eq!(client.get(&url).query(&[("project_id", foreign)]).send().await.unwrap().status(), StatusCode::NOT_FOUND);
        assert_eq!(client.post(&url).json(&json!({})).send().await.unwrap().status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(store::snapshot_in(db, project).unwrap(), before);
        server.abort();
    }

    #[tokio::test]
    async fn single_delete_repairs_only_done_prerequisites_in_selected_project() {
        use crate::types::Status;
        let source = crate::project_binding::tests::Server::start(false);
        let (base, state, server) = serve_native_fixture(&source).await;
        let db = &state.database;
        let project = current_projects(db).unwrap().selected_project_id.unwrap();
        let unfinished = cleanup_task(db, project, "Unfinished prerequisite", &[]);
        let done = cleanup_task(db, project, "Delete only this Done task", &[]);
        let other = cleanup_task(db, project, "Retain this Done prerequisite", &[]);
        let todo = cleanup_task(db, project, "Todo dependent", &[other.id, done.id, unfinished.id]);
        let completed = cleanup_task(db, project, "Done dependent", &[done.id]);
        for id in [done.id, other.id, completed.id] {
            store::set_status_in(db, project, id, Status::Done).unwrap();
        }
        let client = reqwest::Client::new();
        let delete = |id| client.delete(format!("{base}/api/tasks/{id}")).send();
        let mut expected = store::snapshot_in(db, project).unwrap();
        assert_eq!(delete(unfinished.id).await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(store::snapshot_in(db, project).unwrap(), expected);
        assert_eq!(delete(done.id).await.unwrap().status(), StatusCode::NO_CONTENT);
        expected.ordering_version += 1;
        expected.tasks.retain(|task| task.id != done.id);
        for task in &mut expected.tasks {
            if task.id == todo.id {
                task.prerequisite_ids = vec![other.id, unfinished.id];
                assert_eq!(task.blocked_by, [unfinished.id]);
            } else if task.id == completed.id {
                task.prerequisite_ids.clear();
            }
        }
        assert_eq!(store::snapshot_in(db, project).unwrap(), expected);
        server.abort();
    }

    #[tokio::test]
    async fn cleanup_completed_is_project_scoped_atomic_and_suppresses_only_done_prompts() {
        use crate::types::{ExecutionState, NativeTaskActivity, Status};
        let source = crate::project_binding::tests::Server::start(false);
        let (base, state, server) = serve_native_fixture(&source).await;
        let db = &state.database;
        let project = current_projects(db).unwrap().selected_project_id.unwrap();
        let foreign = store::test_create_project(db, "Foreign".into()).unwrap().id;
        let foreign_done = cleanup_task(db, foreign, "Other project Done", &[]);
        store::set_status_in(db, foreign, foreign_done.id, Status::Done).unwrap();
        store::select_project(db, foreign).unwrap();
        let done = cleanup_task(db, project, "Done", &[]);
        let done_dependent = cleanup_task(db, project, "Done with internal prerequisite", &[done.id]);
        let todo = cleanup_task(db, project, "Todo", &[]);
        let doing = cleanup_task(db, project, "Doing", &[]);
        let outstanding = cleanup_task(db, project, "Outstanding dependent",
            &[doing.id, done.id, todo.id, done_dependent.id]);
        let ready = cleanup_task(db, project, "All prerequisites completed", &[done_dependent.id, done.id]);
        store::set_status_in(db, project, doing.id, Status::Doing).unwrap();
        for id in [done.id, done_dependent.id] {
            store::set_status_in(db, project, id, Status::Done).unwrap();
        }
        let mut native = store::test_native_observation(db, project, "one", "done", true);
        native.status = Status::Done;
        native.execution_state = ExecutionState::Succeeded;
        native.source.activity = NativeTaskActivity::Idle;
        let journal = source.directory().join("cleanup-history.jsonl");
        std::fs::write(&journal, b"native conversation history\n").unwrap();
        native.source.session_file = journal.to_string_lossy().into_owned();
        let running = store::test_native_observation(db, project, "two", "active", true);
        let observations = [native, running];
        store::upsert_native_observations(db, project, &observations).unwrap();

        let client = reqwest::Client::new();
        let url = format!("{base}/api/tasks/completed");
        let cleanup = || client.delete(&url).query(&[("project_id", project)]).send();
        assert_eq!(client.delete(&url).send().await.unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(client.delete(&url).query(&[("project_id", Uuid::new_v4())]).send().await.unwrap().status(), StatusCode::NOT_FOUND);
        assert_eq!(client.delete(&url).query(&[("project_id", project)]).json(&json!({"task_ids":[]})).send().await.unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY);
        let mut survivors = store::snapshot_in(db, project).unwrap();
        let expected: Vec<_> = survivors.tasks.iter().filter(|task| task.status == Status::Done).map(|task| task.id).collect();
        assert_eq!(expected.len(), 3);
        let result = cleanup().await.unwrap().error_for_status().unwrap().json::<CleanupCompletedResponse>().await.unwrap();
        assert_eq!(result.deleted_ids, expected);
        store::upsert_native_observations(db, project, &observations).unwrap();
        survivors.ordering_version += 1;
        survivors.tasks.retain(|task| task.status != Status::Done);
        for task in &mut survivors.tasks {
            if task.id == outstanding.id {
                task.prerequisite_ids = vec![doing.id, todo.id];
                assert_eq!(task.blocked_by, [doing.id, todo.id]);
            } else if task.id == ready.id {
                task.prerequisite_ids.clear();
                assert!(task.blocked_by.is_empty());
            }
        }
        assert_eq!(store::snapshot_in(db, project).unwrap(), survivors);
        assert_eq!(store::get_in(db, foreign, foreign_done.id).unwrap().status, Status::Done);
        assert_eq!(std::fs::read(journal).unwrap(), b"native conversation history\n");
        let version = store::snapshot_in(db, project).unwrap().ordering_version;
        assert!(cleanup().await.unwrap().error_for_status().unwrap().json::<CleanupCompletedResponse>().await.unwrap().deleted_ids.is_empty());
        assert_eq!(store::snapshot_in(db, project).unwrap().ordering_version, version);
        server.abort();
    }

    #[tokio::test]
    async fn cleanup_completed_retains_rows_on_unknown_release_and_never_retires_a_named_owner() {
        use crate::types::Status;
        let source = crate::project_binding::tests::Server::start(false);
        let (base, state, server) = serve_native_fixture(&source).await;
        let db = &state.database;
        let project = current_projects(db).unwrap().selected_project_id.unwrap();
        let owner = store::create_managed_agent_in(db, project, CreateManagedAgent {
            name: "Independent".into(), color: "#112233".into(), model: "provider/model".into(),
        }).unwrap();
        let named = store::create_in(db, project, serde_json::from_value(json!({"title":"Named","agent_id":owner.id})).unwrap()).unwrap();
        let shared = cleanup_task(db, project, "Shared", &[]);
        let survivor = store::create_in(db, project, serde_json::from_value(json!({
            "title":"Survivor on named slot", "agent_id":owner.id, "prerequisite_ids":[shared.id, named.id]
        })).unwrap()).unwrap();
        let ledger = rusqlite::Connection::open(db).unwrap();
        for task in [&named, &shared] {
            store::set_status_in(db, project, task.id, Status::Done).unwrap();
            ledger.execute(
                "INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes) VALUES(?1,?2,?3,?4,'[]')",
                rusqlite::params![project.to_string(), task.agent_slot(), Uuid::new_v4().to_string(), json!({"workspace":task.space_id}).to_string()],
            ).unwrap();
        }
        let client = reqwest::Client::new();
        let url = format!("{base}/api/tasks/completed?project_id={project}");
        let before = store::snapshot_in(db, project).unwrap();
        assert_eq!(client.delete(&url).send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(store::snapshot_in(db, project).unwrap(), before);
        ledger.execute("DELETE FROM project_managed_runtimes WHERE project_id=?1 AND slot_key=?2",
            rusqlite::params![project.to_string(), shared.agent_slot()]).unwrap();
        let cleaned = client.delete(url).send().await.unwrap().error_for_status().unwrap().json::<CleanupCompletedResponse>().await.unwrap();
        assert_eq!(cleaned.deleted_ids, [named.id, shared.id]);
        assert!(store::get_in(db, project, survivor.id).unwrap().prerequisite_ids.is_empty());
        assert_eq!(store::get_managed_agent_in(db, project, owner.id).unwrap().id, owner.id);
        assert_eq!(ledger.query_row("SELECT slot_key FROM project_managed_runtimes WHERE project_id=?1",
            [project.to_string()], |r| r.get::<_, String>(0)).unwrap(), named.agent_slot());
        server.abort();
    }

    #[tokio::test]
    async fn cleanup_completed_rechecks_native_status_after_owned_runtime_release() {
        use crate::types::{ExecutionState, NativeTaskActivity, Status};
        let source = crate::project_binding::tests::Server::start(false);
        let mut state = test_state(&source);
        let db = state.database.clone();
        let runtime_id = Uuid::new_v4();
        let executor = IdleExecutor { release_slot: Some(Box::new(move |project, slot, runtime| {
            let db = db.clone();
            Box::pin(async move {
                assert_eq!(runtime, runtime_id);
                let resumed = store::test_native_observation(&db, project, "one", "resumed", true);
                let mut finished = store::test_native_observation(&db, project, "two", "finished", true);
                finished.status = Status::Done;
                finished.execution_state = ExecutionState::Succeeded;
                finished.source.activity = NativeTaskActivity::Idle;
                store::upsert_native_observations(&db, project, &[resumed, finished]).unwrap();
                assert_eq!(rusqlite::Connection::open(&db).unwrap().execute(
                    "DELETE FROM project_managed_runtimes WHERE project_id=?1 AND slot_key=?2 AND runtime_id=?3",
                    rusqlite::params![project.to_string(), slot, runtime.to_string()],
                ).unwrap(), 1);
                Ok(())
            })
        })) };
        state.queue = ProjectQueues::new(state.database.clone(), Arc::new(executor), state.usage.gate());
        let (base, state, server) = serve_fixture_state(state).await;
        let db = &state.database;
        let project = current_projects(db).unwrap().selected_project_id.unwrap();
        let first = cleanup_task(db, project, "Shared slot", &[]);
        let second = cleanup_task(db, project, "Last two references leave together", &[]);
        for id in [first.id, second.id] {
            store::set_status_in(db, project, id, Status::Done).unwrap();
        }
        let mut was_done = store::test_native_observation(db, project, "one", "resumed", true);
        was_done.status = Status::Done;
        was_done.execution_state = ExecutionState::Succeeded;
        was_done.source.activity = NativeTaskActivity::Idle;
        let was_running = store::test_native_observation(db, project, "two", "finished", true);
        store::upsert_native_observations(db, project, &[was_done, was_running]).unwrap();
        let before = store::list_in(db, project).unwrap();
        let resumed = before.iter().find(|t| t.native_source.as_ref().is_some_and(|s| s.prompt_id == "resumed")).unwrap().id;
        let finished = before.iter().find(|t| t.native_source.as_ref().is_some_and(|s| s.prompt_id == "finished")).unwrap().id;
        rusqlite::Connection::open(db).unwrap().execute(
            "INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes) VALUES(?1,?2,?3,?4,'[]')",
            rusqlite::params![project.to_string(), first.agent_slot(), runtime_id.to_string(), json!({"workspace":first.space_id}).to_string()],
        ).unwrap();
        let result = reqwest::Client::new().delete(format!("{base}/api/tasks/completed?project_id={project}"))
            .send().await.unwrap().error_for_status().unwrap().json::<CleanupCompletedResponse>().await.unwrap();
        assert_eq!(result.deleted_ids, vec![first.id, second.id, finished]);
        assert_eq!(store::get_in(db, project, resumed).unwrap().status, Status::Doing);
        let observed = store::test_native_observation(db, project, "one", "resumed", true);
        store::upsert_native_observations(db, project, &[observed]).unwrap();
        assert_eq!(store::list_in(db, project).unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn task_routes_validate_persist_and_guard_the_boundary() {
        let (base, server) = server().await;
        let client = reqwest::Client::new();
        let created = client
            .post(format!("{base}/api/tasks"))
            .header("content-type", "application/json")
            .json(&json!({"title": "  persisted  ", "description": "  notes  ", "model":"provider/model"}))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let task: Task = created.json().await.unwrap();
        assert_eq!(task.title, "persisted");
        assert_eq!(task.description.as_deref(), Some("notes"));
        let listed = client
            .get(format!("{base}/api/tasks"))
            .send()
            .await
            .unwrap();
        assert_eq!(listed.headers()["cache-control"], "no-store");
        assert_eq!(
            listed.json::<TaskList>().await.unwrap().tasks,
            vec![task.clone()]
        );
        let changed = client
            .patch(format!("{base}/api/tasks/{}/status", task.id))
            .header("content-type", "application/json")
            .json(&json!({"status": "done"}))
            .send()
            .await
            .unwrap();
        assert_eq!(changed.status(), StatusCode::OK);
        assert_eq!(
            changed.json::<Task>().await.unwrap().status,
            crate::types::Status::Done
        );
        let forbidden = client
            .post(format!("{base}/api/tasks"))
            .header("content-type", "application/json")
            .header("origin", "https://evil.example")
            .json(&json!({"title": "blocked"}))
            .send()
            .await
            .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        let malformed = client
            .post(format!("{base}/api/tasks"))
            .header("content-type", "application/json")
            .body("{")
            .send()
            .await
            .unwrap();
        assert_eq!(malformed.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(malformed.headers()["cache-control"], "no-store");
        assert!(
            malformed
                .json::<serde_json::Value>()
                .await
                .unwrap()
                .get("detail")
                .is_some()
        );
        let malformed_id = client
            .delete(format!("{base}/api/tasks/not-a-uuid"))
            .send()
            .await
            .unwrap();
        assert_eq!(malformed_id.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            malformed_id
                .json::<serde_json::Value>()
                .await
                .unwrap()
                .get("detail")
                .is_some()
        );
        server.abort();
    }
}
